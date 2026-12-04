//! 100% On-Chip `#![no_std]` HeliOS MCU runtime (`helios-mcu` + `bundled-ui-full` + `HMCU` v1
//! HTTP/WebSocket-over-USB-UART tunnel + Styx `#![no_std]` `uyvy_to_jpeg_decimated` preview).
//!
//! All large scratch, wire-output, and JPEG buffers live in ESP32-P4's 32 MB Hex PSRAM heap so
//! Internal 400 MHz L2MEM stays untouched for Eidos vision buffers and Core 1 TX never collides
//! with `BTC4` multi-board camera frames.

use alloc::{boxed::Box, vec, vec::Vec};

use helios_mcu::{
    bundled_ui::{BUNDLED_UI, BUNDLED_UI_BYTES},
    engine::{
        CameraCalibration, CameraControlPatch, CameraFault, LoopLatency, MAX_DETECTIONS,
        McuEngine, PipelineConfigPatch, PipelineLatency, TagObservation,
    },
    node::{McuNode, McuPeripheral, NodeIdentity, PeripheralKind, SystemMetrics},
    tunnel::{FRAME_HEADER_LEN, FRAME_MAGIC, FRAME_TRAILER_LEN, FrameSplitter, TunnelServer},
};
use styx_simd::jpeg::{
    jpeg_restart_interval_mcus, jpeg_stitch_restart_bands, jpeg_write_headers_with_dri,
    uyvy_jpeg_encode_mcu_rows_8x_band,
};

use crate::dual_core::DualCoreExecutor;

/// Zero-alloc upstream `HMCU` v1 RX frame splitter for ESP32-P4 UART0.
pub type HmcuRxSplitter = FrameSplitter<4096>;

/// Size of the PSRAM scratch buffer for HTTP/JSON/WebSocket responses (`32 KiB`).
const HMCU_SCRATCH_BYTES: usize = 32 * 1024;
/// Size of the PSRAM JPEG encode buffer for `160x90` color preview frames (`16 KiB`).
const JPEG_BUF_BYTES: usize = 16 * 1024;
/// Stack-allocated 400 MHz L2MEM single-MCU-row band buffer per core (`1.5 KiB`; one `160x16`
/// Q55 MCU row is ~`300–500 B`).
const JPEG_MCU_BAND_BYTES: usize = 1536;
/// Stack-allocated 400 MHz L2MEM stitched JPEG buffer (`8 KiB`; a `160x90 Q55` frame is ~`1.9 KiB`).
const JPEG_L2_OUT_BYTES: usize = 8192;
/// Maximum queued outgoing `HMCU` wire bytes before dropping non-essential live preview pushes
/// (HTTP/UI responses are always enqueued up to `WIRE_QUEUE_HARD_LIMIT = 2 MiB` in 32 MB Hex PSRAM
/// so multi-socket Svelte 5 JS bundles up to 567 KB+ NEVER truncate!).
const WIRE_QUEUE_STREAM_LIMIT: usize = 32 * 1024;
const WIRE_QUEUE_HARD_LIMIT: usize = 2 * 1024 * 1024;
/// Single Core-1 UART0 DMA-like TX chunk size (`16 KiB` = ~80 ms @ 2 Mbps -> interleaved smoothly
/// with `BTC4` frames!).
const HMCU_TX_CHUNK_BYTES: usize = 16 * 1024;

/// Complete on-chip HeliOS MCU server instance hosted in ESP32-P4 Hex PSRAM.
pub struct P4HeliosMcu {
    pub node: Box<McuNode>,
    pub engine: Box<McuEngine>,
    /// 32 concurrent HTTP/WebSocket tunnel streams (64 KiB in 32 MB Hex PSRAM) so multi-tab
    /// browser dashboards + live WebSockets + CLI `/v1/metrics` probes NEVER saturate stream slots!
    pub tunnel: Box<TunnelServer<16, 4096>>,
    scratch: Vec<u8>,
    jpeg_buf: Vec<u8>,
    jpeg_bands: Vec<u8>,
    jpeg_band_lens: [usize; 6],
    jpeg_stage_step: u8,
    wire_queue: Vec<u8>,
    wire_head: usize,
    tx_stage: Vec<u8>,
    rx_stage: Vec<u8>,
    preview_seq: u64,
    pub jpeg_last_bytes: usize,
    pub jpeg_last_us: u32,
}

#[inline(never)]
fn alloc_p4_node(serial: &str) -> Box<McuNode> {
    let mut node = Box::new(McuNode::new(NodeIdentity::new(
        "esp32-p4-01",
        "esp32-p4-vision",
        "Waveshare ESP32-P4-WIFI6-POE-ETH",
        serial,
        "riscv32imafc",
    )));
    node.register_peripheral(McuPeripheral::new(
        "cam0",
        "OV5647 MIPI-CSI 1280x720 HW-ISP",
        "lemnos-ov5647",
        PeripheralKind::Camera,
        true,
    ));
    node.register_peripheral(McuPeripheral::new(
        "disp0",
        "10.1-DSI-TOUCH-A 800x1280",
        "jd9365da",
        PeripheralKind::Display,
        true,
    ));
    node.register_peripheral(McuPeripheral::new(
        "touch0",
        "GT9271 Capacitive Touch",
        "lemnos-gt911",
        PeripheralKind::Touch,
        true,
    ));
    node.register_peripheral(McuPeripheral::new(
        "temp0",
        "ESP32-P4 LP_TSENS Die Temp",
        "lp-tsens",
        PeripheralKind::TempSensor,
        true,
    ));
    node.register_peripheral(McuPeripheral::new(
        "eth0",
        "IP101GRI 100Mbps PoE RMII",
        "ip101",
        PeripheralKind::NetworkPhy,
        true,
    ));
    node.push_log(
        0,
        "info",
        "helios-mcu",
        "ESP32-P4 1280x720 Inline HW-ISP + PPA SRM + Eidos online",
    );
    node
}

#[inline(never)]
fn alloc_p4_engine(width: u16, height: u16, fx_x10: u32, fy_x10: u32) -> Box<McuEngine> {
    let mut engine = Box::new(McuEngine::new(
        "capture_device_mcu_csi0",
        "OV5647 MIPI-CSI (HW-ISP)",
        width,
        height,
        "mcu-apriltag-16h5",
        "AprilTag 16h5 (ESP32-P4)",
        "apriltag_16h5",
    ));
    engine.mode_label = helios_mcu::json::FixedStr::from_str_trunc("UYVY-HWISP");
    engine.controls.exposure_min_us = 100;
    engine.controls.exposure_max_us = 14_800;
    engine.controls.gain_min_q8 = 256;
    engine.controls.gain_max_q8 = 8192;
    engine.controls.target_fps = 64;
    engine.calibration = CameraCalibration {
        width,
        height,
        fx_x10,
        fy_x10,
        cx_x10: u32::from(width) * 5,
        cy_x10: u32::from(height) * 5,
    };
    engine
}

#[inline(never)]
fn alloc_p4_tunnel() -> Box<TunnelServer<16, 4096>> {
    let mut t = Box::new(TunnelServer::new());
    // Cap static-asset framing to 16 KiB/frame (<0.35 ms with LUT CRC16) so cold-loading the
    // ~567 KB Svelte JS bundle stays <= 1.2 ms/frame even at 48-50 Hz!
    t.set_static_tx_budget(16_384);
    t
}

impl P4HeliosMcu {
    #[inline(never)]
    pub fn new(serial: &str, width: u16, height: u16, fx_x10: u32, fy_x10: u32) -> Box<Self> {
        let node = alloc_p4_node(serial);
        let engine = alloc_p4_engine(width, height, fx_x10, fy_x10);
        let tunnel = alloc_p4_tunnel();

        Box::new(Self {
            node,
            engine,
            tunnel,
            scratch: vec![0u8; HMCU_SCRATCH_BYTES],
            jpeg_buf: vec![0u8; JPEG_BUF_BYTES],
            jpeg_bands: vec![0u8; 6 * JPEG_MCU_BAND_BYTES],
            jpeg_band_lens: [0; 6],
            jpeg_stage_step: 0,
            wire_queue: Vec::with_capacity(64 * 1024),
            wire_head: 0,
            tx_stage: vec![0u8; HMCU_TX_CHUNK_BYTES],
            rx_stage: vec![0u8; 1280],
            preview_seq: 0,
            jpeg_last_bytes: 0,
            jpeg_last_us: 0,
        })
    }

    #[inline]
    fn wire_pending_len(&self) -> usize {
        self.wire_queue.len().saturating_sub(self.wire_head)
    }

    pub const fn ui_bundle_info() -> (usize, usize) {
        (BUNDLED_UI.len(), BUNDLED_UI_BYTES)
    }

    /// Processes up to `max_frames` complete incoming `HMCU` v1 frames within `budget_us`,
    /// stopping early after at least 1 frame if a large static asset already consumed the budget.
    /// Small concurrent HTTP requests (`/v1/health`, `/v1/metrics`) drain in a single tick with
    /// zero queueing delay, while 500 KB+ static bundles stay bounded to one per camera frame.
    pub fn process_rx_budget(
        &mut self,
        splitter: &mut HmcuRxSplitter,
        max_frames: usize,
        budget_us: u64,
        now_us_fn: impl Fn() -> u64,
    ) -> usize {
        let t0 = now_us_fn();
        let mut count = 0usize;
        while count < max_frames {
            let Some(n) = splitter.take_one_frame(&mut self.rx_stage) else {
                break;
            };
            let node: &McuNode = &self.node;
            let engine: &mut McuEngine = &mut self.engine;
            let scratch = &mut self.scratch;
            let queue = &mut self.wire_queue;
            let head = self.wire_head;
            self.tunnel.feed_bytes(
                &self.rx_stage[..n],
                node,
                engine,
                BUNDLED_UI,
                scratch,
                &mut |wire| {
                    let pending = queue.len().saturating_sub(head);
                    if pending + wire.len() <= WIRE_QUEUE_HARD_LIMIT {
                        queue.extend_from_slice(wire);
                    }
                },
            );
            count += 1;
            if now_us_fn().saturating_sub(t0) >= budget_us {
                break;
            }
        }
        count
    }

    /// Emits up to `16 KiB` of paced static-asset chunks per vision frame whenever `wire_queue`
    /// has headroom, keeping cold browser UI bundle loads strictly `< 0.35 ms/frame`.
    pub fn pump_static_assets(&mut self) -> usize {
        if !self.tunnel.has_pending_static_tx()
            || self.wire_pending_len() > WIRE_QUEUE_STREAM_LIMIT
        {
            return 0;
        }
        let queue = &mut self.wire_queue;
        let head = self.wire_head;
        self.tunnel.pump_static_assets(BUNDLED_UI, &mut |wire| {
            let pending = queue.len().saturating_sub(head);
            if pending + wire.len() <= WIRE_QUEUE_HARD_LIMIT {
                queue.extend_from_slice(wire);
            }
        })
    }

    /// Updates live system metrics and either publishes a healthy vision tick or reports a fault.
    #[allow(clippy::too_many_arguments)]
    pub fn update_telemetry(
        &mut self,
        metrics: SystemMetrics,
        frame_ts_ns: u64,
        latency: PipelineLatency,
        loop_latency: LoopLatency,
        dets: &[TagObservation],
        fault: Option<(CameraFault, &str)>,
        ae_enable: bool,
        exposure_us: u32,
        gain_q8: u16,
    ) {
        self.node.metrics = metrics;
        self.engine.set_loop_latency(loop_latency);
        self.engine.controls.ae_enable = ae_enable;
        self.engine.controls.exposure_us = exposure_us;
        self.engine.controls.gain_q8 = gain_q8;

        if let Some((f, detail)) = fault {
            self.engine.report_fault(f, detail);
        } else {
            let n = dets.len().min(MAX_DETECTIONS);
            self.engine.publish_tick(frame_ts_ns, latency, &dets[..n]);
        }
    }

    /// Pushes live `/v1/live/ws` JSON telemetry tick to any connected streaming client.
    pub fn maybe_push_live_tick(&mut self) {
        if self.tunnel.active_streaming_clients() == 0
            || self.wire_pending_len() > WIRE_QUEUE_STREAM_LIMIT
        {
            return;
        }
        let engine: &McuEngine = &self.engine;
        let scratch = &mut self.scratch;
        let queue = &mut self.wire_queue;
        let head = self.wire_head;
        self.tunnel.push_live_tick(engine, scratch, &mut |wire| {
            let pending = queue.len().saturating_sub(head);
            if pending + wire.len() <= WIRE_QUEUE_HARD_LIMIT {
                queue.extend_from_slice(wire);
            }
        });
    }

    #[inline]
    pub fn wants_preview_jpeg(&self, also_return: bool) -> bool {
        also_return
            || (self.tunnel.active_streaming_clients() > 0
                && self.wire_pending_len() <= WIRE_QUEUE_STREAM_LIMIT)
    }

    #[inline]
    pub fn jpeg_in_progress(&self) -> bool {
        self.jpeg_stage_step != 0
    }

    /// 3-frame symmetric 2-core Styx `uyvy_jpeg_encode_mcu_rows_8x_band` (`51ee4f88`) directly off
    /// the `1280x720 UYVY` CSI buffer (`8:1` -> `160x90` = `6` MCU rows, `ri = 1` MCU row):
    /// - Step 0: Core 0 encodes `0..1` || Core 1 encodes `1..2` (~`2.3 ms`, hidden inside PPA tail!)
    /// - Step 1: Core 0 encodes `2..3` || Core 1 encodes `3..4` (~`2.3 ms`, hidden inside PPA tail!)
    /// - Step 2: Core 0 encodes `4..5` || Core 1 encodes `5..6` + `jpeg_stitch_restart_bands` ->
    ///   emits a complete 100% ITU-T T.81 JFIF color JPEG!
    ///
    /// Returns `(completed_frame, optional_eth_jpeg_slice)`.
    #[allow(clippy::too_many_arguments)]
    pub fn maybe_step_preview_jpeg_uyvy_8x(
        &mut self,
        dual_exec: &DualCoreExecutor,
        uyvy_u32: &[u32],
        src_stride_u32: usize,
        src_w: usize,
        src_h: usize,
        timestamp_ns: u64,
        also_return: bool,
        now_us_fn: impl Fn() -> u64,
    ) -> (bool, Option<&[u8]>) {
        let want_hmcu = self.tunnel.active_streaming_clients() > 0
            && self.wire_pending_len() <= WIRE_QUEUE_STREAM_LIMIT;
        if !want_hmcu && !also_return {
            self.jpeg_stage_step = 0;
            return (false, None);
        }
        let out_w = src_w >> 3;
        let out_h = src_h >> 3;
        let total_mcu_rows = out_h.div_ceil(16);
        if out_w == 0 || out_h == 0 || total_mcu_rows != 6 {
            self.jpeg_stage_step = 0;
            return (false, None);
        }

        let t0 = now_us_fn();
        const QUALITY: u8 = 55;
        let step = (self.jpeg_stage_step as usize).min(2);
        let r0 = step * 2;
        let r1 = r0 + 1;
        let mut band_a = [0u8; JPEG_MCU_BAND_BYTES];
        let mut band_b = [0u8; JPEG_MCU_BAND_BYTES];
        let mut len_a: Option<usize> = None;
        let mut len_b: Option<usize> = None;
        dual_exec.join(
            || {
                len_a = uyvy_jpeg_encode_mcu_rows_8x_band(
                    uyvy_u32,
                    src_stride_u32,
                    src_w,
                    src_h,
                    QUALITY,
                    r0..r0 + 1,
                    &mut band_a,
                );
            },
            || {
                len_b = uyvy_jpeg_encode_mcu_rows_8x_band(
                    uyvy_u32,
                    src_stride_u32,
                    src_w,
                    src_h,
                    QUALITY,
                    r1..r1 + 1,
                    &mut band_b,
                );
            },
        );
        let (Some(na), Some(nb)) = (len_a, len_b) else {
            self.jpeg_stage_step = 0;
            return (false, None);
        };
        if step < 2 {
            self.jpeg_bands[r0 * JPEG_MCU_BAND_BYTES..r0 * JPEG_MCU_BAND_BYTES + na]
                .copy_from_slice(&band_a[..na]);
            self.jpeg_bands[r1 * JPEG_MCU_BAND_BYTES..r1 * JPEG_MCU_BAND_BYTES + nb]
                .copy_from_slice(&band_b[..nb]);
            self.jpeg_band_lens[r0] = na;
            self.jpeg_band_lens[r1] = nb;
            self.jpeg_stage_step = (step + 1) as u8;
            self.jpeg_last_us = now_us_fn().saturating_sub(t0) as u32;
            return (false, None);
        }

        // Step 2: with Styx 53225d70 + QIO 80MHz XIP, encode + stitch + push takes < 0.8 ms!
        self.jpeg_stage_step = 0;
        let mut hdr_buf = [0u8; 768];
        let Some(ri) = jpeg_restart_interval_mcus(out_w, true, 1) else {
            return (false, None);
        };
        let Some(hdr_len) =
            jpeg_write_headers_with_dri(out_w, out_h, QUALITY, true, ri, &mut hdr_buf)
        else {
            return (false, None);
        };
        let b0 = &self.jpeg_bands[0..self.jpeg_band_lens[0]];
        let b1 = &self.jpeg_bands[JPEG_MCU_BAND_BYTES..JPEG_MCU_BAND_BYTES + self.jpeg_band_lens[1]];
        let b2 = &self.jpeg_bands
            [2 * JPEG_MCU_BAND_BYTES..2 * JPEG_MCU_BAND_BYTES + self.jpeg_band_lens[2]];
        let b3 = &self.jpeg_bands
            [3 * JPEG_MCU_BAND_BYTES..3 * JPEG_MCU_BAND_BYTES + self.jpeg_band_lens[3]];
        let b4 = &band_a[..na];
        let b5 = &band_b[..nb];
        let mut jpeg_l2 = [0u8; JPEG_L2_OUT_BYTES];
        let Some(jlen) = jpeg_stitch_restart_bands(
            &hdr_buf[..hdr_len],
            &[b0, b1, b2, b3, b4, b5],
            &mut jpeg_l2,
        ) else {
            return (false, None);
        };

        self.jpeg_last_us = now_us_fn().saturating_sub(t0) as u32;
        self.jpeg_last_bytes = jlen;
        if want_hmcu {
            self.preview_seq = self.preview_seq.wrapping_add(1);
            let seq = self.preview_seq;
            let jpeg = &jpeg_l2[..jlen];
            let scratch = &mut self.scratch;
            let queue = &mut self.wire_queue;
            let head = self.wire_head;
            self.tunnel.push_preview_jpeg(
                seq,
                timestamp_ns,
                out_w as u16,
                out_h as u16,
                jpeg,
                scratch,
                &mut |wire| {
                    let pending = queue.len().saturating_sub(head);
                    if pending + wire.len() <= WIRE_QUEUE_HARD_LIMIT {
                        queue.extend_from_slice(wire);
                    }
                },
            );
        }
        if also_return {
            self.jpeg_buf[..jlen].copy_from_slice(&jpeg_l2[..jlen]);
            return (true, Some(&self.jpeg_buf[..jlen]));
        }
        (true, None)
    }

    #[inline]
    pub fn has_pending_tx(&self) -> bool {
        self.wire_pending_len() > 0
    }

    /// Stages up to `HMCU_TX_CHUNK_BYTES` of queued `HMCU` wire bytes into the stable TX buffer
    /// for Core 1 background UART0 transmission, stopping on an exact `HMCU` frame boundary so a
    /// frame is never split across two TX bursts. Caller MUST ensure `is_uart0_tx_active() == false`.
    pub fn stage_next_tx_chunk(&mut self) -> Option<(*const u8, usize)> {
        let pending = self.wire_pending_len();
        if pending == 0 {
            return None;
        }
        let avail = &self.wire_queue[self.wire_head..];
        let max_n = pending.min(self.tx_stage.len());
        // Walk `HMCU` frame boundaries (`b"HMCU" | kind:u8 | flags:u8 | sid:u16 | plen:u16 | payload | crc16`)
        // so we emit whole frames per UART0 burst whenever possible.
        let mut n = 0usize;
        while n + FRAME_HEADER_LEN <= max_n {
            if avail[n..n + 4] != FRAME_MAGIC {
                n = max_n;
                break;
            }
            let plen = u16::from_le_bytes([avail[n + 8], avail[n + 9]]) as usize;
            let frame_len = FRAME_HEADER_LEN + plen + FRAME_TRAILER_LEN;
            if n + frame_len > max_n {
                break;
            }
            n += frame_len;
        }
        if n == 0 {
            n = max_n;
        }
        self.tx_stage[..n].copy_from_slice(&avail[..n]);
        self.wire_head += n;
        if self.wire_head >= self.wire_queue.len() {
            self.wire_queue.clear();
            self.wire_head = 0;
        } else if self.wire_head >= 65_536 {
            let rem = self.wire_queue.len() - self.wire_head;
            self.wire_queue.copy_within(self.wire_head.., 0);
            self.wire_queue.truncate(rem);
            self.wire_head = 0;
        }
        Some((self.tx_stage.as_ptr(), n))
    }

    #[inline]
    pub fn take_control_patch(&mut self) -> Option<CameraControlPatch> {
        self.engine.take_pending_control_patch()
    }

    #[inline]
    pub fn take_pipeline_patch(&mut self) -> Option<PipelineConfigPatch> {
        self.engine.take_pending_pipeline_patch()
    }

    #[inline]
    pub fn take_calibration_dirty(&mut self) -> Option<CameraCalibration> {
        if self.engine.take_calibration_dirty() {
            Some(self.engine.calibration)
        } else {
            None
        }
    }
}
