//! The Waveshare ESP32-P4-WIFI6-POE-ETH with the 10.1-DSI-TOUCH-A panel as the HeliOS core sees it: its facts and
//! the drivers `main` brought up. Its camera is the core's camera module (`Vision::source`), not part of the board.

use embedded_hal::delay::DelayNs;
use esp_alloc::MemoryCapability;
use esp_hal::delay::Delay;
use esp32p4::UART0;
use helios_mcu::serial::{UartFifos, UartRings, UartStats};
use helios_mcu::{
    Board, Clock, HardwareSpec, HeapUse, OrionLink, SerialPort, dashboard::BoardCaps, esp::EspClock,
};

use crate::dsi_screen::DsiScreen;
use crate::{BOARD_CAPS, L2_HEAP_BYTES, PSRAM_HEAP_BYTES, PSRAM_STATIC_BYTES, read_p4_temp_c_x10};

/// The drivers `main` brought up.
pub struct P4Board<'d> {
    pub screen: DsiScreen<'d>,
    pub delay: Delay,
}

impl<'d> Board for P4Board<'d> {
    const ID: &'static str = "esp32-p4";
    const CHIP: &'static str = "esp32p4";
    // The viewport's label is the rendered 640x480 scene's; with the camera the dashboard takes the camera's own.
    const CAPS: BoardCaps = BOARD_CAPS;
    // The dashboard's SRAM is the internal L2MEM heap: the static buffers are in PSRAM.
    const STATIC_SRAM_KB: u32 = 0;
    const STATIC_PSRAM_KB: u32 = (PSRAM_STATIC_BYTES / 1024) as u32;
    const CAN_RESTART: bool = true;
    const HARDWARE: &'static [HardwareSpec] = &[
        HardwareSpec {
            name: "camera",
            shown: "OV5647 MIPI-CSI Camera",
            kind: "camera",
        },
        HardwareSpec {
            name: "thermal",
            shown: "ESP32-P4 Die Thermal",
            kind: "thermal",
        },
        HardwareSpec {
            name: "display",
            shown: "JD9365DA 10.1\" MIPI-DSI",
            kind: "display",
        },
        HardwareSpec {
            name: "soc",
            shown: "ESP32-P4 SoC",
            kind: "system",
        },
    ];

    type Clock = EspClock;
    type Screen = DsiScreen<'d>;

    fn clock(&self) -> EspClock {
        EspClock
    }

    fn screen(&mut self) -> &mut DsiScreen<'d> {
        &mut self.screen
    }

    fn delay_us(&mut self, us: u32) {
        self.delay.delay_us(us);
    }

    fn heap() -> HeapUse {
        let free = esp_alloc::HEAP.free_caps(MemoryCapability::Internal.into());
        HeapUse {
            used: L2_HEAP_BYTES.saturating_sub(free),
            free,
        }
    }

    fn psram_heap() -> Option<HeapUse> {
        let free = esp_alloc::HEAP.free_caps(MemoryCapability::External.into());
        Some(HeapUse {
            used: PSRAM_HEAP_BYTES.saturating_sub(free),
            free,
        })
    }

    fn chip_id(&mut self) -> u64 {
        helios_mcu::esp::system::chip_id()
    }

    fn serial_read(&mut self, buf: &mut [u8]) -> usize {
        Uart0.read(buf)
    }

    fn serial_write(&mut self, bytes: &[u8]) -> usize {
        Uart0.write(bytes)
    }

    fn serial_sent(&self) -> bool {
        Uart0.sent()
    }

    fn serial_stats(&self) -> Option<UartStats> {
        Uart0.stats()
    }

    fn restart(&mut self) {
        helios_mcu::esp::system::restart()
    }

    fn soc_temp_c_x10(&mut self) -> i16 {
        read_p4_temp_c_x10()
    }
}

/// UART0, the board's link to the computer through the CH343P on the Type-C port. Its interrupt moves the bytes
/// between the 128-byte hardware FIFOs and two rings at the line's pace, so a long camera frame loses nothing and
/// holds nothing back; the loop reads and writes the rings, and pumps too, so a byte that raised no interrupt
/// still comes within a pass. Never waits. Bring it up with [`Uart0::start`] before the link first speaks.
pub struct Uart0;

/// The rings between UART0's FIFOs and the loop: room for the longest frame each way, and more.
static UART0_RINGS: UartRings<8192, 8192> = UartRings::new();

/// The transmit FIFO's size, in bytes.
const UART0_TX_FIFO: usize = 128;
/// The receive FIFO's interrupt: at this many bytes, or once the line has been quiet this many bit times.
const UART0_RX_FULL_AT: u8 = 64;
const UART0_RX_IDLE_BITS: u16 = 20;
/// The transmit FIFO's interrupt: under this many bytes.
const UART0_TX_EMPTY_AT: u8 = 32;
/// The line's speed as the boot leaves it (115200 8N1), and the link's: the first speed an Orion host opens a
/// USB-to-UART bridge at (`orion-serial-ports`, 921600, then 460800, then 115200). At the boot's 115200 the host
/// found the board only on its last try, and the link carried 11 KB/s (a slot install's 3 KB chunk took 0.42 s).
const UART0_BOOT_BAUD: u32 = 115_200;
const UART0_BAUD: u32 = 921_600;

/// UART0's FIFOs through its registers.
struct Uart0Fifos;

fn uart0() -> &'static esp32p4::uart0::RegisterBlock {
    // SAFETY: UART0 is the link's alone; its interrupt and the loop touch it only inside `UartRings::pump_locked`
    // (and `Uart0::start`, before the interrupt is on).
    unsafe { &*UART0::ptr() }
}

impl UartFifos for Uart0Fifos {
    fn rx_count(&self) -> usize {
        usize::from(uart0().status().read().rxfifo_cnt().bits())
    }

    /// The P4's receive path ends in an async FIFO the count leaves out (`boards/P4-UART.md`): a byte waits there
    /// while it is not empty.
    fn rx_uncounted(&self) -> bool {
        uart0()
            .afifo_status()
            .read()
            .rx_afifo_empty()
            .bit_is_clear()
    }

    fn rx_take(&mut self) -> u8 {
        uart0().fifo().read().rxfifo_rd_byte().bits()
    }

    /// The transmit FIFO's count, and one more while a byte is still on its way out past it: in the transmit
    /// async FIFO (which the count leaves out, as on the receive side: `boards/P4-UART.md`) or in the transmitter
    /// itself. A restart waits for all of it ([`helios_mcu::SerialPort::sent`]): by the count alone it cut off the
    /// last bytes of its answer.
    fn tx_queued(&self) -> usize {
        let uart = uart0();
        let counted = usize::from(uart.status().read().txfifo_cnt().bits());
        let on_the_way = uart.afifo_status().read().tx_afifo_empty().bit_is_clear()
            || uart.fsm_status().read().st_utx_out().bits() != 0;
        counted + usize::from(on_the_way)
    }

    fn tx_capacity(&self) -> usize {
        UART0_TX_FIFO
    }

    fn tx_put(&mut self, byte: u8) {
        // SAFETY: any byte is a valid value of the FIFO's data field.
        uart0()
            .fifo()
            .write(|w| unsafe { w.rxfifo_rd_byte().bits(byte) });
    }
}

/// Pumps, and asks for the transmit FIFO's interrupt while bytes wait to go.
fn uart0_pump() {
    critical_section::with(|_| {
        let waiting = UART0_RINGS.pump(&mut Uart0Fifos);
        uart0()
            .int_ena()
            .modify(|_, w| w.txfifo_empty().bit(waiting));
    });
}

extern "C" fn uart0_interrupt() {
    uart0_pump();
    uart0().int_clr().write(|w| {
        w.rxfifo_full().clear_bit_by_one();
        w.rxfifo_tout().clear_bit_by_one();
        w.rxfifo_ovf().clear_bit_by_one();
        w.txfifo_empty().clear_bit_by_one()
    });
}

impl Uart0 {
    /// Sets the line to [`UART0_BAUD`] (8N1 as the ROM left it) and the FIFOs' interrupts, and binds UART0's
    /// interrupt on this core.
    pub fn start() {
        let uart = uart0();
        // What the boot wrote goes out at its speed first.
        while Uart0Fifos.tx_queued() > 0 {}
        // The divider, in sixteenths, scaled from the boot's: whatever clock the boot gave the UART stays.
        let div = uart.clkdiv().read();
        let sixteenths = u32::from(div.clkdiv().bits()) * 16 + u32::from(div.clkdiv_frag().bits());
        let scaled = (sixteenths * (UART0_BOOT_BAUD / 100) + UART0_BAUD / 200) / (UART0_BAUD / 100);
        uart.clkdiv().write(|w| unsafe {
            w.clkdiv().bits((scaled / 16) as u16);
            w.clkdiv_frag().bits((scaled % 16) as u8)
        });
        uart.conf1().modify(|_, w| unsafe {
            w.rxfifo_full_thrhd().bits(UART0_RX_FULL_AT);
            w.txfifo_empty_thrhd().bits(UART0_TX_EMPTY_AT)
        });
        uart.tout_conf().modify(|_, w| unsafe {
            w.rx_tout_en().set_bit();
            w.rx_tout_thrhd().bits(UART0_RX_IDLE_BITS)
        });
        // The UART's own clock takes register changes on an update.
        uart.reg_update().write(|w| w.reg_update().set_bit());
        while uart.reg_update().read().reg_update().bit_is_set() {}
        uart.int_clr().write(|w| unsafe { w.bits(u32::MAX) });
        uart.int_ena().modify(|_, w| {
            w.rxfifo_full().set_bit();
            w.rxfifo_tout().set_bit();
            w.rxfifo_ovf().set_bit()
        });
        esp_hal::interrupt::bind_handler(
            esp_hal::peripherals::Interrupt::UART0,
            esp_hal::interrupt::InterruptHandler::new(
                uart0_interrupt,
                esp_hal::interrupt::Priority::Priority1,
            ),
        );
    }

    /// Stops UART0's interrupt, for a panic's text: it is written to the FIFO directly from then on.
    pub fn stop() {
        uart0().int_ena().write(|w| unsafe { w.bits(0) });
    }
}

impl SerialPort for Uart0 {
    fn read(&mut self, buf: &mut [u8]) -> usize {
        uart0_pump();
        UART0_RINGS.read(buf)
    }

    fn write(&mut self, bytes: &[u8]) -> usize {
        let n = UART0_RINGS.write(bytes);
        uart0_pump();
        n
    }

    fn sent(&self) -> bool {
        UART0_RINGS.sent(&Uart0Fifos)
    }

    fn stats(&self) -> Option<UartStats> {
        Some(UART0_RINGS.stats())
    }
}

/// One pass of the board's Orion link while boot runs: calls answered, the hello said. A restart asked
/// meanwhile waits for the loop; a locate is dropped.
pub fn serve_link(link: &mut OrionLink) {
    let now_us = EspClock.now_us();
    helios_mcu::log::set_now_ms(now_us / 1000);
    let _ = link.service(&mut Uart0, (now_us / 1000) as u32);
}

/// A delay that serves the Orion link while it waits, so a fixed wait of boot (a panel's sleep-out, a sensor
/// settling) never holds the link: a pass at least every [`LinkDelay::STEP_NS`]. It waits at least as long as asked.
pub struct LinkDelay<'a> {
    link: &'a mut OrionLink,
    delay: Delay,
}

impl<'a> LinkDelay<'a> {
    /// The longest wait between two passes.
    pub const STEP_NS: u32 = 5_000_000;

    pub fn new(link: &'a mut OrionLink) -> Self {
        Self {
            link,
            delay: Delay::new(),
        }
    }
}

impl DelayNs for LinkDelay<'_> {
    fn delay_ns(&mut self, ns: u32) {
        let mut left = ns;
        while left > 0 {
            serve_link(self.link);
            let step = left.min(Self::STEP_NS);
            self.delay.delay_ns(step);
            left -= step;
        }
    }
}
