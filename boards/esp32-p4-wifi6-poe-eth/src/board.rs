//! The Waveshare ESP32-P4-WIFI6-POE-ETH with the 10.1-DSI-TOUCH-A panel as the HeliOS core sees it, when it
//! runs without its camera: its facts and the drivers `main` brought up.

use embedded_hal::delay::DelayNs;
use esp_alloc::MemoryCapability;
use esp_hal::delay::Delay;
use esp32p4::UART0;
use helios_mcu::{
    Board, Clock, HeapUse, OrionLink, SerialPort, dashboard::BoardCaps, esp::EspClock,
};

use crate::dsi_screen::DsiScreen;
use crate::{BOARD_CAPS, L2_HEAP_BYTES, PSRAM_HEAP_BYTES, PSRAM_STATIC_BYTES, read_p4_temp_c_x10};

/// The drivers `main` brought up.
pub struct P4Board<'d> {
    /// The settings a user chose, kept in the `nvs` partition (`None`: the image has none).
    pub settings: Option<helios_mcu::stored::Stored<helios_mcu::esp::EspFlash>>,
    pub screen: DsiScreen<'d>,
    pub delay: Delay,
}

impl<'d> Board for P4Board<'d> {
    const ID: &'static str = "esp32-p4";
    const CHIP: &'static str = "esp32p4";
    // Without the camera the live frame is the rendered 640x480 scene.
    const CAPS: BoardCaps = BoardCaps {
        stream_label: "SYN 640X480 16H5",
        ..BOARD_CAPS
    };
    // The dashboard's SRAM is the internal L2MEM heap: the static buffers are in PSRAM.
    const STATIC_SRAM_KB: u32 = 0;
    const STATIC_PSRAM_KB: u32 = (PSRAM_STATIC_BYTES / 1024) as u32;
    const CAN_RESTART: bool = true;

    type Clock = EspClock;
    type Screen = DsiScreen<'d>;

    fn clock(&self) -> EspClock {
        EspClock
    }

    fn screen(&mut self) -> &mut DsiScreen<'d> {
        &mut self.screen
    }

    fn load_settings(&mut self, buf: &mut [u8]) -> usize {
        self.settings.as_mut().map_or(0, |store| store.load(buf))
    }

    fn store_settings(&mut self, bytes: &[u8]) -> bool {
        self.settings.as_mut().is_some_and(|store| store.store(bytes))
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

    fn restart(&mut self) {
        helios_mcu::esp::system::restart()
    }

    fn soc_temp_c_x10(&mut self) -> i16 {
        read_p4_temp_c_x10()
    }
}

/// UART0, the board's link to the computer through the CH343P on the Type-C port, polled through its FIFOs:
/// reads what came, writes what the transmit FIFO has room for, never waiting. The camera loop serves the
/// board's Orion link on it as the core loop does.
pub struct Uart0;

/// The transmit FIFO's size, in bytes.
const UART0_TX_FIFO: usize = 128;

impl SerialPort for Uart0 {
    fn read(&mut self, buf: &mut [u8]) -> usize {
        // SAFETY: only the loop reads UART0's receive FIFO.
        let uart = unsafe { &*UART0::ptr() };
        let mut n = 0;
        while n < buf.len() && uart.status().read().rxfifo_cnt().bits() != 0 {
            buf[n] = uart.fifo().read().rxfifo_rd_byte().bits();
            n += 1;
        }
        n
    }

    fn write(&mut self, bytes: &[u8]) -> usize {
        // SAFETY: only the loop writes UART0's transmit FIFO.
        let uart = unsafe { &*UART0::ptr() };
        let queued = usize::from(uart.status().read().txfifo_cnt().bits());
        let n = bytes.len().min(UART0_TX_FIFO.saturating_sub(queued));
        for &b in &bytes[..n] {
            // SAFETY: any byte is a valid value of the FIFO's data field.
            uart.fifo().write(|w| unsafe { w.rxfifo_rd_byte().bits(b) });
        }
        n
    }
}

/// One pass of the board's Orion link while boot runs: calls answered, the hello said. A restart asked
/// meanwhile waits for the loop; a locate is dropped.
pub fn serve_link(link: &mut OrionLink) {
    let now_us = EspClock.now_us();
    helios_mcu::log::set_now_ms(now_us / 1000);
    let _ = link.service(&mut Uart0, (now_us / 1000) as u32);
}
