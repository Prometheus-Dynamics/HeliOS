//! On-chip `#![no_std]` HeliOS MCU server (`helios-mcu` + `bundled-ui-full` + `HMCU` v1
//! HTTP/WebSocket-over-USB-Serial-JTAG + Styx `#![no_std]` `r8_to_jpeg`) for ESP32-S3-LCD-3.16.
//!
//! Coexists cleanly on the hardware USB-Serial-JTAG (`303a:1001`) stream alongside live P4 `BTC4`
//! camera fan-out frames, while streaming full Svelte 5 UI + `/v1/*` API + MJPEG preview.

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

/// Zero-alloc upstream `HMCU` v1 RX frame splitter for ESP32-S3-LCD-3.16.
pub type HmcuRxSplitter = FrameSplitter<4096>;

const HMCU_SCRATCH_BYTES: usize = 16 * 1024;
const JPEG_BUF_BYTES: usize = 16 * 1024;
const PREVIEW_MAX_W: usize = 320;
const PREVIEW_MAX_H: usize = 180;
const USB_TX_PKT_TIMEOUT_US: u64 = 25_000;

fn usb_jtag_write_bounded<C: Clock>(clock: &C, data: &[u8]) {
    let usb = USB_DEVICE::regs();
    for chunk in data.chunks(64) {
        let t0 = clock.now_us();
        while !usb.ep1_conf().read().serial_in_ep_data_free().bit_is_set() {
            if clock.now_us().saturating_sub(t0) >= USB_TX_PKT_TIMEOUT_US {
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
                return;
            }
        }
    }
}

pub struct S3316HeliosMcu {
    pub node: Box<McuNode>,
    pub engine: Box<McuEngine>,
    pub tunnel: Box<TunnelServer<8, 4096>>,
    scratch: Vec<u8>,
    jpeg_buf: Vec<u8>,
    preview_r8: Vec<u8>,
    rx_stage: Vec<u8>,
    preview_seq: u64,
    pub last_rx_us: u64,
}

#[inline(never)]
fn alloc_s3316_node(serial: &str, imu_present: bool, rtc_present: bool) -> Box<McuNode> {
    let mut node = Box::new(McuNode::new(NodeIdentity::new(
        "esp32-s3-316",
        "esp32-s3-316-vision",
        "Waveshare ESP32-S3-LCD-3.16",
        serial,
        "xtensa-esp32s3",
    )));
    node.register_peripheral(McuPeripheral::new(
        "disp0",
        "3.16 ST7701S 320x820 RGB565",
        "st7701s-dpi",
        PeripheralKind::Display,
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
    if rtc_present {
        node.register_peripheral(McuPeripheral::new(
            "rtc0",
            "PCF85063 Real-Time Clock",
            "lemnos-pcf85063",
            PeripheralKind::IoExpander,
            true,
        ));
    }
    node.push_log(
        0,
        "info",
        "helios-mcu",
        "ESP32-S3-LCD-3.16 Dual-Core 240 MHz + 8 MB OPI PSRAM + bundled-ui-full online",
    );
    node
}

#[inline(never)]
fn alloc_s3316_engine(width: u16, height: u16) -> Box<McuEngine> {
    let mut engine = Box::new(McuEngine::new(
        "capture_device_s3_316_0",
        "ESP32-S3 3.16 R8 Vision",
        width,
        height,
        "mcu-apriltag-16h5",
        "AprilTag 16h5 (ESP32-S3-3.16)",
        "apriltag_16h5",
    ));
    engine.mode_label = helios_mcu::json::FixedStr::from_str_trunc("R8-16H5");
    engine.controls.target_fps = 23;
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
fn alloc_s3316_tunnel() -> Box<TunnelServer<8, 4096>> {
    Box::new(TunnelServer::new())
}

impl S3316HeliosMcu {
    #[inline(never)]
    pub fn new(serial: &str, width: u16, height: u16, imu_present: bool, rtc_present: bool) -> Box<Self> {
        let node = alloc_s3316_node(serial, imu_present, rtc_present);
        let engine = alloc_s3316_engine(width, height);
        let tunnel = alloc_s3316_tunnel();
        Box::new(Self {
            node,
            engine,
            tunnel,
            scratch: vec![0u8; HMCU_SCRATCH_BYTES],
            jpeg_buf: vec![0u8; JPEG_BUF_BYTES],
            preview_r8: vec![0u8; PREVIEW_MAX_W * PREVIEW_MAX_H],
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
        let (pw, ph, jlen_opt) = if w <= PREVIEW_MAX_W && h <= PREVIEW_MAX_H {
            (w, h, r8_to_jpeg(r8, w, h, w, 55, &mut self.jpeg_buf))
        } else {
            // Downsample high-res (`1280x720` 720p) by integer step into `<= 320x180` preview
            // so Web UI / `ui-doctor` MJPEG preview stays <1 ms and fits inside `16 KiB`.
            let step = (w.div_ceil(PREVIEW_MAX_W)).max(h.div_ceil(PREVIEW_MAX_H)).max(1);
            let pw = (w / step).min(PREVIEW_MAX_W);
            let ph = (h / step).min(PREVIEW_MAX_H);
            for py in 0..ph {
                let sy = py * step;
                let src_row = &r8[sy * w..(sy + 1) * w];
                let dst_row = &mut self.preview_r8[py * pw..(py + 1) * pw];
                for px in 0..pw {
                    dst_row[px] = src_row[px * step];
                }
            }
            (
                pw,
                ph,
                r8_to_jpeg(&self.preview_r8[..pw * ph], pw, ph, pw, 55, &mut self.jpeg_buf),
            )
        };
        if let Some(jlen) = jlen_opt {
            self.preview_seq = self.preview_seq.wrapping_add(1);
            let seq = self.preview_seq;
            let jpeg = &self.jpeg_buf[..jlen];
            let scratch = &mut self.scratch;
            self.tunnel.push_preview_jpeg(
                seq,
                timestamp_ns,
                pw as u16,
                ph as u16,
                jpeg,
                scratch,
                &mut |wire| {
                    usb_jtag_write_bounded(clock, wire);
                },
            );
        }
    }
}
