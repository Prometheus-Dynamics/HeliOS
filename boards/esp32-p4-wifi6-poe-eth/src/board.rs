//! The Waveshare ESP32-P4-WIFI6-POE-ETH with the 10.1-DSI-TOUCH-A panel as the HeliOS core sees it, when it
//! runs without its camera: its facts and the drivers `main` brought up.

use core::fmt;

use embedded_hal::delay::DelayNs;
use esp_alloc::MemoryCapability;
use esp_hal::delay::Delay;
use esp_println::{print, println};
use esp32p4::UART0;
use helios_mcu::{Board, HeapUse, dashboard::BoardCaps, esp::EspClock};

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
    // Without the camera the live frame is the rendered 640x480 scene.
    const CAPS: BoardCaps = BoardCaps {
        stream_label: "SYN 640X480 16H5",
        ..BOARD_CAPS
    };
    // The dashboard's SRAM is the internal L2MEM heap: the static buffers are in PSRAM.
    const STATIC_SRAM_KB: u32 = 0;
    const STATIC_PSRAM_KB: u32 = (PSRAM_STATIC_BYTES / 1024) as u32;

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

    fn log(&mut self, line: fmt::Arguments<'_>) {
        println!("{line}");
    }

    /// The host's bytes from UART0's receive FIFO (the CH343P on the Type-C port).
    fn serial_read(&mut self, buf: &mut [u8]) -> usize {
        // SAFETY: only this board reads UART0's receive FIFO; `esp-println` only writes its transmit FIFO.
        let uart = unsafe { &*UART0::ptr() };
        let mut n = 0;
        while n < buf.len() && uart.status().read().rxfifo_cnt().bits() != 0 {
            buf[n] = uart.fifo().read().rxfifo_rd_byte().bits();
            n += 1;
        }
        n
    }

    fn serial_write(&mut self, text: &str) {
        print!("{text}");
    }

    fn soc_temp_c_x10(&mut self) -> i16 {
        read_p4_temp_c_x10()
    }
}
