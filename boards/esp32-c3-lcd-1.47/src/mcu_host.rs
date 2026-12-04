//! Zero-PSRAM `#![no_std]` HeliOS MCU server (`helios-mcu` + `bundled-ui-core` + `HMCU` v1
//! HTTP/WebSocket-over-USB-Serial-JTAG + Styx `#![no_std]` `r8_to_jpeg`) for ESP32-C3-LCD-1.47.
//!
//! Designed strictly for 400 KiB internal SRAM (no PSRAM, 160 MHz RV32IMC):
//! - `TunnelServer<4, 1024>` (~4.5 KiB) + `8 KiB` scratch + `4 KiB` JPEG buffer.
//! - Outgoing `HMCU` frames stream straight to `USB_DEVICE::regs().ep1()` in bounded 64 B packets
//!   (0 B TX queue RAM; never blocks if the host port is closed).
//! - Coexists cleanly on the same USB-Serial-JTAG wire as `BTC4` live P4 camera frames.

use alloc::{boxed::Box, vec, vec::Vec};

use esp_hal::peripherals::USB_DEVICE;
use helios_mcu::{
    bundled_ui::{BUNDLED_UI, BUNDLED_UI_BYTES},
    engine::{
        CameraCalibration, CameraFault, LoopLatency, MAX_DETECTIONS, McuEngine, PipelineLatency,
        TagObservation,
    },
    node::{McuNode, McuPeripheral, NodeIdentity, PeripheralKind, SystemMetrics},
    tunnel::{FrameSplitter, TunnelServer},
};
use lab_demo_common::Clock;
use styx_simd::jpeg::r8_to_jpeg;

/// Zero-alloc upstream `HMCU` v1 RX frame splitter sized for ESP32-C3 internal SRAM.
pub type HmcuRxSplitter = FrameSplitter<1280>;

const HMCU_SCRATCH_BYTES: usize = 8 * 1024;
const JPEG_BUF_BYTES: usize = 6 * 1024;
const USB_TX_PKT_TIMEOUT_US: u64 = 25_000;

fn usb_jtag_write_bounded<C: Clock>(clock: &C, data: &[u8]) {
    let usb = USB_DEVICE::regs();
    for chunk in data.chunks(64) {
        let t0 = clock.now_us();
        while !usb.ep1_conf().read().serial_in_ep_data_free().bit_is_set() {
            if clock.now_us().saturating_sub(t0) >= USB_TX_PKT_TIMEOUT_US {
                core::hint::cold_path();
                return;
            }
        }
        for &byte in chunk {
            usb.ep1().write(|w| unsafe { w.rdwr_byte().bits(byte) });
        }
        usb.ep1_conf().modify(|_, w| w.wr_done().set_bit());
        let t1 = clock.now_us();
        while (usb.ep1_conf().read().bits() & 0b011) == 0b000 {
            if clock.now_us().saturating_sub(t1) >= USB_TX_PKT_TIMEOUT_US {
                core::hint::cold_path();
                return;
            }
        }
    }
}

pub struct C3HeliosMcu {
    pub node: Box<McuNode>,
    pub engine: Box<McuEngine>,
    pub tunnel: Box<TunnelServer<6, 2048>>,
    scratch: Vec<u8>,
    jpeg_buf: Vec<u8>,
    rx_stage: Vec<u8>,
    preview_seq: u64,
    pub last_rx_us: u64,
}

#[inline(never)]
fn alloc_c3_node(serial: &str, imu_present: bool) -> Box<McuNode> {
    let mut node = Box::new(McuNode::new(NodeIdentity::new(
        "esp32-c3-01",
        "esp32-c3-vision",
        "Waveshare ESP32-C3-LCD-1.47",
        serial,
        "riscv32imc",
    )));
    node.register_peripheral(McuPeripheral::new(
        "disp0",
        "1.47 ST7789T 172x320 IPS",
        "lemnos-st7789",
        PeripheralKind::Display,
        true,
    ));
    node.register_peripheral(McuPeripheral::new(
        "exio0",
        "CH32V003F4U6 I2C IO Expander",
        "ch32v003",
        PeripheralKind::IoExpander,
        true,
    ));
    if imu_present {
        node.register_peripheral(McuPeripheral::new(
            "imu0",
            "QMI8658 6-Axis IMU",
            "lemnos-qmi8658",
            PeripheralKind::Imu,
            true,
        ));
    }
    node.register_peripheral(McuPeripheral::new(
        "temp0",
        "ESP32-C3 TSENS Die Temp",
        "c3-tsens",
        PeripheralKind::TempSensor,
        true,
    ));
    node.push_log(
        0,
        "info",
        "helios-mcu",
        "ESP32-C3 160 MHz RV32IMC (0 PSRAM) + Eidos 16h5 + QMI8658 + HMCU v1 online",
    );
    node
}

#[inline(never)]
fn alloc_c3_engine(width: u16, height: u16) -> Box<McuEngine> {
    let mut engine = Box::new(McuEngine::new(
        "capture_device_c3_147_0",
        "ESP32-C3 1.47 R8 Vision",
        width,
        height,
        "mcu-apriltag-16h5",
        "AprilTag 16h5 (ESP32-C3)",
        "apriltag_16h5",
    ));
    engine.mode_label = helios_mcu::json::FixedStr::from_str_trunc("R8-16H5");
    engine.controls.target_fps = 20;
    engine.calibration = CameraCalibration {
        width,
        height,
        fx_x10: u32::from(width) * 10,
        fy_x10: u32::from(width) * 10,
        cx_x10: u32::from(width) * 5,
        cy_x10: u32::from(height) * 5,
    };
    engine
}

#[inline(never)]
fn alloc_c3_tunnel() -> Box<TunnelServer<6, 2048>> {
    Box::new(TunnelServer::new())
}

impl C3HeliosMcu {
    #[inline(never)]
    pub fn new(serial: &str, width: u16, height: u16, imu_present: bool) -> Box<Self> {
        let node = alloc_c3_node(serial, imu_present);
        let engine = alloc_c3_engine(width, height);
        let tunnel = alloc_c3_tunnel();
        Box::new(Self {
            node,
            engine,
            tunnel,
            scratch: vec![0u8; HMCU_SCRATCH_BYTES],
            jpeg_buf: vec![0u8; JPEG_BUF_BYTES],
            rx_stage: vec![0u8; 1280],
            preview_seq: 0,
            last_rx_us: 0,
        })
    }

    pub const fn ui_bundle_info() -> (usize, usize) {
        (BUNDLED_UI.len(), BUNDLED_UI_BYTES)
    }

    pub fn process_rx<C: Clock>(&mut self, clock: &C, splitter: &mut HmcuRxSplitter) {
        while let Some(n) = splitter.take_one_frame(&mut self.rx_stage) {
            self.last_rx_us = clock.now_us();
            let node: &McuNode = &self.node;
            let engine: &mut McuEngine = &mut self.engine;
            let scratch = &mut self.scratch;
            self.tunnel.feed_bytes(
                &self.rx_stage[..n],
                node,
                engine,
                BUNDLED_UI,
                scratch,
                &mut |wire| {
                    usb_jtag_write_bounded(clock, wire);
                },
            );
        }
    }

    #[inline]
    pub fn is_tunnel_active(&self, now_us: u64) -> bool {
        self.last_rx_us != 0 && now_us.saturating_sub(self.last_rx_us) < 10_000_000
    }

    #[allow(clippy::too_many_arguments)]
    pub fn update_telemetry(
        &mut self,
        metrics: SystemMetrics,
        frame_ts_ns: u64,
        latency: PipelineLatency,
        loop_latency: LoopLatency,
        dets: &[TagObservation],
        mode_label: &str,
        width: u16,
        height: u16,
    ) {
        self.node.metrics = metrics;
        self.engine.set_loop_latency(loop_latency);
        self.engine.mode_label = helios_mcu::json::FixedStr::from_str_trunc(mode_label);
        self.engine.width = width;
        self.engine.height = height;
        let n = dets.len().min(MAX_DETECTIONS);
        let _ = CameraFault::None;
        self.engine.publish_tick(frame_ts_ns, latency, &dets[..n]);
    }

    pub fn maybe_push_live_tick<C: Clock>(&mut self, clock: &C) {
        if self.tunnel.active_streaming_clients() == 0 {
            return;
        }
        let engine: &McuEngine = &self.engine;
        let scratch = &mut self.scratch;
        self.tunnel.push_live_tick(engine, scratch, &mut |wire| {
            usb_jtag_write_bounded(clock, wire);
        });
    }

    pub fn maybe_push_preview_jpeg<C: Clock>(
        &mut self,
        clock: &C,
        r8: &[u8],
        w: usize,
        h: usize,
        timestamp_ns: u64,
    ) {
        if self.tunnel.active_streaming_clients() == 0 {
            return;
        }
        let q = if w > 240 { 45 } else { 55 };
        let jlen_opt = r8_to_jpeg(r8, w, h, w, q, &mut self.jpeg_buf)
            .or_else(|| r8_to_jpeg(r8, w, h, w, 30, &mut self.jpeg_buf));
        if let Some(jlen) = jlen_opt {
            self.preview_seq = self.preview_seq.wrapping_add(1);
            let seq = self.preview_seq;
            let jpeg = &self.jpeg_buf[..jlen];
            let scratch = &mut self.scratch;
            self.tunnel.push_preview_jpeg(
                seq,
                timestamp_ns,
                w as u16,
                h as u16,
                jpeg,
                scratch,
                &mut |wire| {
                    usb_jtag_write_bounded(clock, wire);
                },
            );
        }
    }
}
