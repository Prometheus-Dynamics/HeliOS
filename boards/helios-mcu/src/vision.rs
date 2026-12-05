//! Shared `#![no_std]` Eidos fiducial Stretch-Ladder benchmark runner and live moving-tag
//! scene engine for all 5 Waveshare ESP32 boards.
//!
//! Takes `&'static ArucoDictionary` directly (e.g. `&eidos_aruco::dictionaries::DICT_APRILTAG_16H5`)
//! so small-flash boards (`ESP32-C3`, `ESP32-C5`) dead-strip all unused dictionary tables.

use eidos_aruco::{
    ArucoDictionary, DictionaryLookupTable, lookup_marker_bytes, marker_bit,
};
use eidos_core::BandExecutor;
use eidos_detectors::aruco::{TrackedTagDetector, TrackedTagOutput};
use eidos_frame::{StaticMutMemory, frame_in_memory};
use styx_format::FourCc;

use crate::Clock;

/// Placement of one synthetic fiducial marker in an `R8` image.
#[derive(Clone, Copy, Debug)]
pub struct MarkerPlacement {
    pub id: u32,
    pub x0: usize,
    pub y0: usize,
    pub cell_px: usize,
}

impl MarkerPlacement {
    /// Expected black-border outer corners `[TL, TR, BR, BL]` in Eidos pixel-center coordinates.
    pub const fn expected_corners(&self, marker_size: usize) -> [(f32, f32); 4] {
        let side = ((marker_size + 2) * self.cell_px) as f32;
        let x0 = (self.x0 as f32) - 0.5;
        let y0 = (self.y0 as f32) - 0.5;
        [
            (x0, y0),
            (x0 + side, y0),
            (x0 + side, y0 + side),
            (x0, y0 + side),
        ]
    }
}

/// Specification for one Eidos Stretch-Ladder benchmark suite.
#[derive(Clone, Copy)]
pub struct BenchSuiteSpec {
    pub label: &'static str,
    pub dict: &'static ArucoDictionary,
    pub ids: [u32; 2],
    pub width: usize,
    pub height: usize,
    pub cell_px: usize,
    /// Searches with `TrackedTagDetector::new_fast_coarse` (quarter-resolution acquisition, full-resolution
    /// decode), the search for `720p` and up.
    pub coarse: bool,
}

/// Verified Stretch-Ladder benchmark result reporting `AVG / P50 / P90 / P99 / MAX` (no `min`).
#[derive(Clone, Copy, Debug)]
pub struct BenchRow {
    pub label: &'static str,
    pub width: u16,
    pub height: u16,
    pub full_us: u32,
    pub trk_avg_us: u32,
    pub trk_p50_us: u32,
    pub trk_p90_us: u32,
    pub trk_p99_us: u32,
    pub trk_max_us: u32,
    pub full_fps_x10: u32,
    pub trk_fps_x10: u32,
    pub err_x100: u16,
    pub heap_bytes: u32,
    pub ok: bool,
}

impl BenchRow {
    pub const EMPTY: Self = Self {
        label: "",
        width: 0,
        height: 0,
        full_us: 0,
        trk_avg_us: 0,
        trk_p50_us: 0,
        trk_p90_us: 0,
        trk_p99_us: 0,
        trk_max_us: 0,
        full_fps_x10: 0,
        trk_fps_x10: 0,
        err_x100: 0,
        heap_bytes: 0,
        ok: false,
    };
}

impl core::fmt::Display for BenchRow {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(
            f,
            "BENCH {} ({}x{}): {} FULL={}.{}ms ({}.{} FPS) TRK AVG={}.{}ms ({}.{} FPS) P50={}.{}ms P90={}.{}ms P99={}.{}ms MAX={}.{}ms err={}.{:02}px heap={}B",
            self.label,
            self.width,
            self.height,
            if self.ok { "PASS" } else { "FAIL" },
            self.full_us / 1_000,
            (self.full_us % 1_000) / 100,
            self.full_fps_x10 / 10,
            self.full_fps_x10 % 10,
            self.trk_avg_us / 1_000,
            (self.trk_avg_us % 1_000) / 100,
            self.trk_fps_x10 / 10,
            self.trk_fps_x10 % 10,
            self.trk_p50_us / 1_000,
            (self.trk_p50_us % 1_000) / 100,
            self.trk_p90_us / 1_000,
            (self.trk_p90_us % 1_000) / 100,
            self.trk_p99_us / 1_000,
            (self.trk_p99_us % 1_000) / 100,
            self.trk_max_us / 1_000,
            (self.trk_max_us % 1_000) / 100,
            self.err_x100 / 100,
            self.err_x100 % 100,
            self.heap_bytes,
        )
    }
}

/// Fast `u32`-word-aligned fill for `R8` buffers (4x fewer bus writes to external PSRAM).
#[inline]
fn fill_u8_fast(dst: &mut [u8], val: u8) {
    let (prefix, middle, suffix) = unsafe { dst.align_to_mut::<u32>() };
    for b in prefix {
        *b = val;
    }
    let word = u32::from_ne_bytes([val, val, val, val]);
    for w in middle {
        *w = word;
    }
    for b in suffix {
        *b = val;
    }
}

/// Paints only the markers (with 1-cell white quiet zone, 1-cell dark border, and payload bits)
/// onto an existing background buffer, leaving untouched pixels intact and never double-writing
/// interior marker pixels.
pub fn render_tag_markers_only(
    buf: &mut [u8],
    w: usize,
    h: usize,
    lookup: &DictionaryLookupTable,
    marker_size: usize,
    markers: &[MarkerPlacement],
) {
    let total_cells = marker_size + 2;
    for m in markers {
        let Some(bytes) = lookup_marker_bytes(lookup, m.id, 0) else {
            continue;
        };
        let side = total_cells * m.cell_px;
        let qz = m.cell_px;
        let qx0 = m.x0.saturating_sub(qz);
        let qy0 = m.y0.saturating_sub(qz);
        let mx1 = (m.x0 + side).min(w);
        let my1 = (m.y0 + side).min(h);
        let qx1 = (m.x0 + side + qz).min(w);
        let qy1 = (m.y0 + side + qz).min(h);

        // Paint ONLY the 4 quiet-zone border strips around the marker (avoids double-writing interior).
        for y in qy0..m.y0.min(h) {
            fill_u8_fast(&mut buf[y * w + qx0..y * w + qx1], 244);
        }
        for y in my1..qy1 {
            fill_u8_fast(&mut buf[y * w + qx0..y * w + qx1], 244);
        }
        for y in m.y0.min(h)..my1 {
            if qx0 < m.x0.min(w) {
                fill_u8_fast(&mut buf[y * w + qx0..y * w + m.x0.min(w)], 244);
            }
            if mx1 < qx1 {
                fill_u8_fast(&mut buf[y * w + mx1..y * w + qx1], 244);
            }
        }

        for cy in 0..total_cells {
            let py0 = m.y0 + cy * m.cell_px;
            let py1 = (py0 + m.cell_px).min(h);
            for cx in 0..total_cells {
                let is_border =
                    cx == 0 || cy == 0 || cx + 1 == total_cells || cy + 1 == total_cells;
                let is_white = if is_border {
                    false
                } else {
                    let bit_idx = (cy - 1) * marker_size + (cx - 1);
                    marker_bit(bytes, bit_idx)
                };
                let val = if is_white { 244u8 } else { 14u8 };
                let px0 = m.x0 + cx * m.cell_px;
                let px1 = (px0 + m.cell_px).min(w);
                for y in py0..py1 {
                    fill_u8_fast(&mut buf[y * w + px0..y * w + px1], val);
                }
            }
        }
    }
}

/// Restores the clean mid-light background gradient (`200..224`) inside a dirty rectangle
/// `(x0, y0, x1, y1)` so high-res (`720p` / `QVGA`) live scenes avoid full-frame memsets.
#[inline]
pub fn restore_tag_bg_rect(
    buf: &mut [u8],
    w: usize,
    h: usize,
    x0: usize,
    y0: usize,
    x1: usize,
    y1: usize,
) {
    let rx0 = x0.min(w);
    let rx1 = x1.min(w);
    let ry0 = y0.min(h);
    let ry1 = y1.min(h);
    if rx0 >= rx1 || ry0 >= ry1 {
        return;
    }
    let h_denom = h.max(1);
    for y in ry0..ry1 {
        let base_val = 200u8.saturating_add(((y * 24) / h_denom) as u8);
        fill_u8_fast(&mut buf[y * w + rx0..y * w + rx1], base_val);
    }
}

/// Fills a clean high-contrast mid-light background (`200..224`) and paints each marker with
/// a 1-cell white quiet zone, 1-cell dark border (`14`), and exact payload bits (`244` / `14`).
pub fn render_tag_scene(
    buf: &mut [u8],
    w: usize,
    h: usize,
    lookup: &DictionaryLookupTable,
    marker_size: usize,
    markers: &[MarkerPlacement],
) {
    restore_tag_bg_rect(buf, w, h, 0, 0, w, h);
    render_tag_markers_only(buf, w, h, lookup, marker_size, markers);
}

/// Computes maximum Euclidean corner error (in pixels) across all matched detections vs
/// ground-truth placements.
pub fn max_corner_error_px(
    out: &TrackedTagOutput,
    markers: &[MarkerPlacement],
    marker_size: usize,
) -> f32 {
    let mut max_err2 = 0.0f32;
    for (det, refined) in out.validated.kept.items.iter().zip(out.refined.items.iter()) {
        if let Some(gt) = markers.iter().find(|m| m.id == det.id) {
            let exp = gt.expected_corners(marker_size);
            for (c, &(ex, ey)) in refined.corners.iter().zip(exp.iter()) {
                let dx = c.x - ex;
                let dy = c.y - ey;
                let e2 = dx * dx + dy * dy;
                if e2 > max_err2 {
                    max_err2 = e2;
                }
            }
        }
    }
    crate::fast_sqrt_f32(max_err2)
}

/// Runs one Stretch-Ladder suite (one full-search frame, then five tracked frames of the tags moving smoothly),
/// with the coarse search when the spec asks for it; gives the buffer back with the verified [`BenchRow`].
pub fn run_bench_suite<C: Clock, E: BandExecutor>(
    clock: &C,
    exec: &E,
    spec: BenchSuiteSpec,
    buf: &'static mut [u8],
    heap_used_fn: fn() -> usize,
) -> (&'static mut [u8], BenchRow) {
    run_bench_suite_inner(clock, exec, spec, buf, heap_used_fn)
}

#[inline(never)]
fn box_bench_tracked(
    dict: &'static ArucoDictionary,
    coarse: bool,
) -> alloc::boxed::Box<TrackedTagDetector> {
    if coarse {
        alloc::boxed::Box::new(TrackedTagDetector::new_fast_coarse(dict))
    } else {
        alloc::boxed::Box::new(TrackedTagDetector::new_fast(dict))
    }
}

#[inline(never)]
fn box_bench_out() -> alloc::boxed::Box<TrackedTagOutput> {
    alloc::boxed::Box::new(TrackedTagOutput::default())
}

#[inline(never)]
fn run_bench_suite_inner<C: Clock, E: BandExecutor>(
    clock: &C,
    exec: &E,
    spec: BenchSuiteSpec,
    buf: &'static mut [u8],
    heap_used_fn: fn() -> usize,
) -> (&'static mut [u8], BenchRow) {
    let BenchSuiteSpec {
        label,
        dict,
        ids,
        width: w,
        height: h,
        cell_px,
        coarse,
    } = spec;
    let lookup = dict.compact_lookup_table();
    let marker_size = dict.marker_size as usize;
    let frame_bytes = w * h;
    assert!(buf.len() >= frame_bytes, "bench buffer too small");

    let side = (marker_size + 2) * cell_px;
    let margin_x = (w / 10).max(cell_px + 2);
    let margin_y = (h / 10).max(cell_px + 2);
    let step_dx = (w / 160).clamp(1, 4);
    let step_dy = (h / 160).clamp(1, 3);
    let pad_x = step_dx * 6;
    let pad_y = step_dy * 6;
    let x1_base = w.saturating_sub(margin_x + side + pad_x).max(margin_x + side + 4);
    let y1_base = h.saturating_sub(margin_y + side + pad_y).max(margin_y);

    // If two markers don't fit comfortably without overlapping, benchmark a single centered tag.
    let two_fit = x1_base + side + cell_px <= w && y1_base + side + cell_px <= h;
    let placements_f0 = [
        MarkerPlacement {
            id: ids[0],
            x0: margin_x,
            y0: margin_y,
            cell_px,
        },
        MarkerPlacement {
            id: ids[1],
            x0: x1_base,
            y0: y1_base,
            cell_px,
        },
    ];
    let expected_n = if two_fit { 2usize } else { 1usize };

    let buf_ptr = buf.as_mut_ptr();
    let buf_len = buf.len();

    let mut tracked = box_bench_tracked(dict, coarse);
    let mut out = box_bench_out();

    let mut full_us = 0u64;
    let mut full_count = 0usize;
    let mut max_err = 0.0f32;
    let mut trk_samples = [0u64; 5];
    let mut trk_sum_us = 0u64;
    let mut trk_frames = 0usize;
    let mut last_n = 0usize;

    for step in 0..6usize {
        let dx = step * step_dx;
        let dy = step * step_dy;
        let placements = [
            MarkerPlacement {
                id: placements_f0[0].id,
                x0: placements_f0[0].x0 + dx,
                y0: placements_f0[0].y0 + dy,
                cell_px,
            },
            MarkerPlacement {
                id: placements_f0[1].id,
                x0: placements_f0[1].x0 + dx,
                y0: placements_f0[1].y0 + dy,
                cell_px,
            },
        ];
        let active = &placements[..expected_n];
        // SAFETY: exclusive access to `buf_ptr..buf_ptr+frame_bytes` while `frame` is live.
        let slice = unsafe { core::slice::from_raw_parts_mut(buf_ptr, frame_bytes) };
        render_tag_scene(slice, w, h, &lookup, marker_size, active);
        let frame = frame_in_memory(FourCc::R8, w as u32, h as u32, StaticMutMemory::new(slice))
            .expect("R8 bench frame");

        let t0 = clock.now_us();
        let report = tracked
            .apply_frame_into_with_executor(&frame, &mut out, exec)
            .expect("TrackedTagDetector bench");
        let us = clock.now_us().saturating_sub(t0);
        let err = max_corner_error_px(&out, active, marker_size);
        if err > max_err {
            max_err = err;
        }
        last_n = out.validated.kept.items.len();

        if step == 0 {
            full_us = us;
            full_count = last_n;
        } else if report.tracked_pass && report.plan.full_search.is_none() {
            if trk_frames < trk_samples.len() {
                trk_samples[trk_frames] = us;
            }
            trk_sum_us += us;
            trk_frames += 1;
        }
    }

    let trk_n = trk_frames.min(trk_samples.len());
    trk_samples[..trk_n].sort_unstable();
    let trk_avg_us = trk_sum_us.checked_div(trk_frames as u64).unwrap_or(0);
    let trk_p50_us = if trk_n > 0 { trk_samples[trk_n / 2] } else { 0 };
    let trk_p90_us = if trk_n > 0 {
        trk_samples[((trk_n - 1) * 90) / 100]
    } else {
        0
    };
    let trk_p99_us = if trk_n > 0 {
        trk_samples[((trk_n - 1) * 99) / 100]
    } else {
        0
    };
    let trk_max_us = if trk_n > 0 { trk_samples[trk_n - 1] } else { 0 };
    let full_fps_x10 = 10_000_000u64.checked_div(full_us).unwrap_or(0);
    let trk_fps_x10 = 10_000_000u64.checked_div(trk_avg_us).unwrap_or(0);
    let heap_bytes = heap_used_fn() as u32;
    let ok = full_count == expected_n && last_n == expected_n && trk_frames >= 3 && max_err < 0.75;

    let row = BenchRow {
        label,
        width: w as u16,
        height: h as u16,
        full_us: full_us.min(u64::from(u32::MAX)) as u32,
        trk_avg_us: trk_avg_us.min(u64::from(u32::MAX)) as u32,
        trk_p50_us: trk_p50_us.min(u64::from(u32::MAX)) as u32,
        trk_p90_us: trk_p90_us.min(u64::from(u32::MAX)) as u32,
        trk_p99_us: trk_p99_us.min(u64::from(u32::MAX)) as u32,
        trk_max_us: trk_max_us.min(u64::from(u32::MAX)) as u32,
        full_fps_x10: full_fps_x10.min(u64::from(u32::MAX)) as u32,
        trk_fps_x10: trk_fps_x10.min(u64::from(u32::MAX)) as u32,
        err_x100: ((max_err * 100.0 + 0.5) as u32).min(u32::from(u16::MAX)) as u16,
        heap_bytes,
        ok,
    };

    // SAFETY: all `FrameLease`s referencing `buf_ptr` have been dropped.
    (unsafe { core::slice::from_raw_parts_mut(buf_ptr, buf_len) }, row)
}

#[inline]
const fn tri_wave(step: u32, span: usize) -> usize {
    if span == 0 {
        return 0;
    }
    let period = (span * 2) as u32;
    let m = (step % period) as usize;
    if m <= span { m } else { (span * 2) - m }
}

/// Result of stepping [`LiveTagRunner`] by one frame.
#[derive(Clone, Copy, Debug)]
pub struct LiveStepReport {
    pub render_us: u32,
    pub detect_us: u32,
    pub is_full_search: bool,
    pub detected_count: usize,
    pub detected_ids: [u32; 4],
}

/// Shared moving-fiducial scene generator + `TrackedTagDetector` runner for all
/// camera-less boards (`S3-3.16`, `S3-1.47B`, `C5-1.47`, `C3-1.47`, and P4 fallback).
///
/// Uses dirty-rect background restore so high-resolution live scenes (`1280x720` 720p on S3,
/// `320x240` QVGA on C5/C3) only rewrite previous tag bounding boxes (~6-12x less memory traffic
/// than a full-frame clear).
pub struct LiveTagRunner {
    lookup: Option<DictionaryLookupTable>,
    marker_size: usize,
    width: usize,
    height: usize,
    cell_px: usize,
    ids: [u32; 2],
    two_tags: bool,
    tracker: Option<alloc::boxed::Box<TrackedTagDetector>>,
    /// The tracker's search, kept for a change of dictionary: coarse, and its discovery slices (0 or 1 for none).
    coarse: bool,
    discovery_slices: u8,
    step: u32,
    bg_initialized: bool,
    prev_boxes: [(usize, usize, usize, usize); 2],
    prev_count: usize,
}

impl LiveTagRunner {
    pub fn new(
        dict: &'static ArucoDictionary,
        width: usize,
        height: usize,
        cell_px: usize,
        ids: [u32; 2],
        two_tags: bool,
    ) -> Self {
        Self {
            lookup: Some(dict.compact_lookup_table()),
            marker_size: dict.marker_size as usize,
            width,
            height,
            cell_px,
            ids,
            two_tags,
            tracker: Some(alloc::boxed::Box::new(TrackedTagDetector::new_fast(dict))),
            coarse: false,
            discovery_slices: 0,
            step: 0,
            bg_initialized: false,
            prev_boxes: [(0, 0, 0, 0); 2],
            prev_count: 0,
        }
    }

    /// High-resolution (`720p` / `1080p`) constructor using `TrackedTagDetector::new_fast_coarse`
    /// (4x quarter-res acquisition + full-res decode & subpixel corner refinement) with optional
    /// horizontal band-sliced discovery (`discovery_slices >= 2` eliminates periodic full-search spikes).
    pub fn new_coarse(
        dict: &'static ArucoDictionary,
        width: usize,
        height: usize,
        cell_px: usize,
        ids: [u32; 2],
        two_tags: bool,
        discovery_slices: u8,
    ) -> Self {
        let mut tracker = TrackedTagDetector::new_fast_coarse(dict);
        if discovery_slices >= 2 {
            tracker = tracker.with_discovery_slices(discovery_slices);
        }
        Self {
            lookup: Some(dict.compact_lookup_table()),
            marker_size: dict.marker_size as usize,
            width,
            height,
            cell_px,
            ids,
            two_tags,
            tracker: Some(alloc::boxed::Box::new(tracker)),
            coarse: true,
            discovery_slices,
            step: 0,
            bg_initialized: false,
            prev_boxes: [(0, 0, 0, 0); 2],
            prev_count: 0,
        }
    }

    /// Enables incremental band-sliced discovery (`slices >= 2`) to eliminate monolithic
    /// full-search latency spikes (`P50 ~= MAX`).
    pub fn with_discovery_slices(mut self, slices: u8) -> Self {
        self.discovery_slices = slices;
        if slices >= 2
            && let Some(t) = self.tracker.take()
        {
            self.tracker = Some(alloc::boxed::Box::new((*t).with_discovery_slices(slices)));
        }
        self
    }

    /// Forces a clean full-frame background gradient repaint on the next [`Self::step`]
    /// (call after another mode overwrites `scene_buf`, e.g., returning from live P4 BTC4 RX).
    pub fn invalidate_bg(&mut self) {
        self.bg_initialized = false;
        self.prev_count = 0;
    }

    /// Hot-swaps the active fiducial dictionary at runtime (`SET family=16h5|25h9|36h11|aruco4x4`),
    /// explicitly freeing the old tracker & lookup table BEFORE allocating the new ones so
    /// zero-PSRAM boards (`ESP32-C3`/`ESP32-C5`) never spike heap during a `36h11` swap. The new
    /// tracker searches as the old one did (coarse or not, the same discovery slices).
    pub fn set_dictionary(&mut self, dict: &'static ArucoDictionary) {
        let (coarse, discovery_slices) = (self.coarse, self.discovery_slices);
        // Free old tracker & lookup table BEFORE allocating the new dictionary tables!
        self.tracker = None;
        self.lookup = None;

        let old_side = (self.marker_size + 2) * self.cell_px;
        let new_ms = dict.marker_size as usize;
        let new_cells = new_ms + 2;
        self.lookup = Some(dict.compact_lookup_table());
        self.marker_size = new_ms;
        self.cell_px = (old_side / new_cells).max(3);
        let n_codes = (dict.marker_count as u32).max(2);
        self.ids[0] %= n_codes;
        self.ids[1] %= n_codes;
        if self.ids[0] == self.ids[1] {
            self.ids[1] = (self.ids[0] + 1) % n_codes;
        }
        let mut tracker = if coarse {
            TrackedTagDetector::new_fast_coarse(dict)
        } else {
            TrackedTagDetector::new_fast(dict)
        };
        if discovery_slices >= 2 {
            tracker = tracker.with_discovery_slices(discovery_slices);
        }
        self.tracker = Some(alloc::boxed::Box::new(tracker));
        self.invalidate_bg();
    }

    pub const fn width(&self) -> usize {
        self.width
    }

    pub const fn height(&self) -> usize {
        self.height
    }

    /// Updates only the moving-tag `R8` scene into `scene_buf` (via dirty-rect) without running
    /// Eidos tag detection — used by Dynamic Vision Graph workloads (`Passthrough`, `ColorBlobs`,
    /// `SobelEdges`) so the moving scene keeps animating cleanly at full speed!
    pub fn step_scene_only<C: Clock>(
        &mut self,
        clock: &C,
        scene_buf: &mut [u8],
    ) -> u32 {
        let step_px = (self.width / 640).max(1) as u32;
        self.step = self.step.wrapping_add(step_px);
        let side = (self.marker_size + 2) * self.cell_px;
        let qz = self.cell_px + 2;
        let max_x = self.width.saturating_sub(side + 2 * qz);
        let max_y = self.height.saturating_sub(side + 2 * qz);

        let placements = if self.two_tags && self.width >= side * 2 + qz * 4 {
            let max_span_x = (self.width / 4).max(48);
            let max_span_y = (self.height / 3).max(36);
            let span_x = (self.width / 2).saturating_sub(side + qz * 2).min(max_span_x);
            let span_y = max_y.min(max_span_y);
            let dx = tri_wave(self.step, span_x);
            let dy = tri_wave(self.step, span_y);
            [
                MarkerPlacement {
                    id: self.ids[0],
                    x0: qz + dx,
                    y0: qz + dy,
                    cell_px: self.cell_px,
                },
                MarkerPlacement {
                    id: self.ids[1],
                    x0: (self.width / 2) + qz + span_x.saturating_sub(dx),
                    y0: qz + span_y.saturating_sub(dy),
                    cell_px: self.cell_px,
                },
            ]
        } else {
            let dx = tri_wave(self.step, max_x);
            let dy = tri_wave(self.step, max_y);
            [
                MarkerPlacement {
                    id: self.ids[0],
                    x0: qz + dx,
                    y0: qz + dy,
                    cell_px: self.cell_px,
                },
                MarkerPlacement {
                    id: self.ids[1],
                    x0: qz,
                    y0: qz,
                    cell_px: self.cell_px,
                },
            ]
        };
        let active = if self.two_tags && self.width >= side * 2 + qz * 4 {
            &placements[..2]
        } else {
            &placements[..1]
        };
        let frame_bytes = self.width * self.height;
        let slice = &mut scene_buf[..frame_bytes];
        let t0 = clock.now_us();
        if !self.bg_initialized {
            restore_tag_bg_rect(slice, self.width, self.height, 0, 0, self.width, self.height);
            self.bg_initialized = true;
        } else {
            for &(rx0, ry0, rx1, ry1) in &self.prev_boxes[..self.prev_count] {
                restore_tag_bg_rect(slice, self.width, self.height, rx0, ry0, rx1, ry1);
            }
        }
        render_tag_markers_only(
            slice,
            self.width,
            self.height,
            self.lookup.as_ref().expect("lookup initialized"),
            self.marker_size,
            active,
        );
        self.prev_count = active.len().min(2);
        for (i, m) in active.iter().take(2).enumerate() {
            let mqz = m.cell_px;
            let qx0 = m.x0.saturating_sub(mqz);
            let qy0 = m.y0.saturating_sub(mqz);
            let qx1 = (m.x0 + side + mqz).min(self.width);
            let qy1 = (m.y0 + side + mqz).min(self.height);
            self.prev_boxes[i] = (qx0, qy0, qx1, qy1);
        }
        clock.now_us().saturating_sub(t0) as u32
    }

    /// Renders the next moving-tag frame into `scene_buf` (`width * height` bytes) via dirty-rect
    /// update and runs `TrackedTagDetector` via `exec`, populating `out`.
    pub fn step<C: Clock, E: BandExecutor>(
        &mut self,
        clock: &C,
        exec: &E,
        scene_buf: &'static mut [u8],
        out: &mut TrackedTagOutput,
    ) -> (&'static mut [u8], LiveStepReport) {
        let render_us = self.step_scene_only(clock, scene_buf);
        let ptr = scene_buf.as_mut_ptr();
        let len = scene_buf.len();
        let frame_bytes = self.width * self.height;

        let (detect_us, is_full_search) = {
            // SAFETY: exclusive access to `ptr..ptr + frame_bytes` while `frame` is live.
            let slice = unsafe { core::slice::from_raw_parts_mut(ptr, frame_bytes) };
            let t1 = clock.now_us();
            let frame = frame_in_memory(
                FourCc::R8,
                self.width as u32,
                self.height as u32,
                StaticMutMemory::new(slice),
            )
            .expect("live R8 frame");
            let rep = self
                .tracker
                .as_mut()
                .expect("tracker initialized")
                .apply_frame_into_with_executor(&frame, out, exec)
                .expect("live TrackedTagDetector");
            let t2 = clock.now_us();
            (t2.saturating_sub(t1) as u32, rep.plan.full_search.is_some())
        };

        let mut detected_ids = [0u32; 4];
        let detected_count = out.validated.kept.items.len();
        for (i, d) in out.validated.kept.items.iter().take(4).enumerate() {
            detected_ids[i] = d.id;
        }

        // SAFETY: `frame` has been dropped; exclusive access restored.
        let recovered = unsafe { core::slice::from_raw_parts_mut(ptr, len) };
        (
            recovered,
            LiveStepReport {
                render_us,
                detect_us,
                is_full_search,
                detected_count,
                detected_ids,
            },
        )
    }
}

/// Summary of an unthrottled real-camera `BTC4X4` clip replay (Proof 2 — zero synthetic pixels).
/// Reports `AVG / P50 / P90 / P99 / MAX` (no `min`) plus decoded real-world tag counts and IDs.
#[derive(Clone, Copy, Debug)]
pub struct ClipReplayReport {
    pub width: usize,
    pub height: usize,
    pub clip_frames: usize,
    pub total_frames: u32,
    pub hit_frames: u32,
    pub full_us: u32,
    pub decode_avg_us: u32,
    pub det_avg_us: u32,
    pub det_p50_us: u32,
    pub det_p90_us: u32,
    pub det_p99_us: u32,
    pub det_max_us: u32,
    pub det_fps_x10: u32,
    pub relock_hits_total: u32,
    pub last_tag_count: usize,
    pub last_tag_ids: [u32; 6],
}

/// Replays a real captured multi-frame `BTC4X4` camera clip (`frames.bin`) unthrottled at max
/// MCU speed through Styx `decode_r8_btc4x4_band` + Eidos `TrackedTagDetector` (zero synthetic
/// pixels!). Runs `loops` full ping-pong/cyclic passes over `clip_frames` so every tracked step
/// exercises real optical sensor noise, lighting gradients, and motion across consecutive frames.
#[allow(clippy::too_many_arguments)]
pub fn run_btc4_clip_replay<C: Clock, E: BandExecutor>(
    clock: &C,
    exec: &E,
    dict: &'static ArucoDictionary,
    clip_bytes: &[u8],
    width: usize,
    height: usize,
    clip_frames: usize,
    loops: usize,
    coarse: bool,
    scratch_r8: &'static mut [u8],
) -> (&'static mut [u8], ClipReplayReport) {
    use daedalus_cpu::chip::LatencyHist;
    use styx_simd::mcu::{Btc4x4, decode_r8_btc4x4_band};

    let frame_r8_bytes = width * height;
    let btc_frame_bytes = (width / 4) * (height / 4) * 4;
    assert!(scratch_r8.len() >= frame_r8_bytes, "scratch_r8 too small");
    assert!(
        clip_bytes.len() >= btc_frame_bytes * clip_frames && clip_frames >= 1,
        "clip_bytes too small"
    );

    let mut tracker = if coarse {
        TrackedTagDetector::new_fast_coarse(dict)
    } else {
        TrackedTagDetector::new_fast(dict)
    };
    let mut out = TrackedTagOutput::default();
    let mut det_hist = LatencyHist::<64>::new();
    let mut dec_sum = 0u64;
    let mut full_us = 0u32;
    let mut total_frames = 0u32;
    let mut hit_frames = 0u32;
    let mut relock_hits_total = 0u32;
    let mut last_tag_count = 0usize;
    let mut last_tag_ids = [0u32; 6];

    let ptr = scratch_r8.as_mut_ptr();
    let len = scratch_r8.len();
    let total_steps = clip_frames * loops.max(1);

    for step in 0..total_steps {
        // Ping-pong across real frames (`0,1,2,3,2,1,0,...`) so wraparound is optically continuous.
        let fidx = if clip_frames <= 1 {
            0
        } else {
            let period = (clip_frames - 1) * 2;
            let m = step % period;
            if m < clip_frames { m } else { period - m }
        };
        let src_btc = &clip_bytes[fidx * btc_frame_bytes..(fidx + 1) * btc_frame_bytes];

        // SAFETY: `frame` below is dropped before next iteration and before returning `scratch_r8`.
        let r8 = unsafe { core::slice::from_raw_parts_mut(ptr, frame_r8_bytes) };
        let td0 = clock.now_us();
        decode_r8_btc4x4_band(
            src_btc,
            Btc4x4::row_bytes(width),
            width,
            height,
            r8,
            width,
            0..Btc4x4::blocks_y(height),
        );
        dec_sum += clock.now_us().saturating_sub(td0);

        let frame = frame_in_memory(FourCc::R8, width as u32, height as u32, StaticMutMemory::new(r8))
            .expect("R8 clip frame");
        let t0 = clock.now_us();
        let rep = tracker
            .apply_frame_into_with_executor(&frame, &mut out, exec)
            .expect("clip replay Eidos");
        let dt = clock.now_us().saturating_sub(t0) as u32;

        if step == 0 {
            full_us = dt;
        } else {
            det_hist.record(dt);
        }
        total_frames += 1;
        relock_hits_total = relock_hits_total.saturating_add(rep.direct_relock_hits as u32);
        last_tag_count = out.validated.kept.items.len();
        if last_tag_count > 0 {
            hit_frames += 1;
        }
        for (i, d) in out.validated.kept.items.iter().take(6).enumerate() {
            last_tag_ids[i] = d.id;
        }
    }

    let det_avg = det_hist.avg_us();
    let det_fps_x10 = if det_avg > 0 { 10_000_000 / det_avg } else { 0 };
    let recovered = unsafe { core::slice::from_raw_parts_mut(ptr, len) };
    (
        recovered,
        ClipReplayReport {
            width,
            height,
            clip_frames,
            total_frames,
            hit_frames,
            full_us,
            decode_avg_us: (dec_sum / u64::from(total_frames.max(1))) as u32,
            det_avg_us: det_avg,
            det_p50_us: det_hist.p50_us(),
            det_p90_us: det_hist.p90_us(),
            det_p99_us: det_hist.p99_us(),
            det_max_us: det_hist.max_us(),
            det_fps_x10,
            relock_hits_total,
            last_tag_count,
            last_tag_ids,
        },
    )
}

/// 4-byte wire magic prefix for live USB `BTC4` camera frames (`P4 -> host -> S3` fan-out).
pub const BTC4_WIRE_MAGIC: [u8; 4] = *b"BTC4";

/// Wire header size in bytes: `magic[4] | width:u16 LE | height:u16 LE | seq:u32 LE | crc32c:u32 LE`.
pub const BTC4_WIRE_HDR_BYTES: usize = 16;

/// Pure `#![no_std]` Castagnoli CRC-32C (`0x82F6_3B78` reflected polynomial), matching Gaia
/// `gaia.firmware.clip-bundle` and `scripts/usb-camera-relay.py` bit-for-bit.
const CRC32C_TABLE: [u32; 256] = {
    let mut table = [0u32; 256];
    let mut i = 0usize;
    while i < 256 {
        let mut crc = i as u32;
        let mut b = 0u8;
        while b < 8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0x82F6_3B78 & mask);
            b += 1;
        }
        table[i] = crc;
        i += 1;
    }
    table
};

/// Castagnoli CRC-32C (`0x82F6_3B78` reflected polynomial) over `data` using a 256-entry LUT.
pub const fn crc32c(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    let mut i = 0usize;
    while i < data.len() {
        let idx = ((crc ^ (data[i] as u32)) & 0xFF) as usize;
        crc = (crc >> 8) ^ CRC32C_TABLE[idx];
        i += 1;
    }
    !crc
}

/// Writes a 16-byte `BTC4` wire header into `hdr` for `payload` and returns its Castagnoli CRC-32C.
pub fn write_btc4_wire_header(
    hdr: &mut [u8; BTC4_WIRE_HDR_BYTES],
    width: u16,
    height: u16,
    seq: u32,
    payload: &[u8],
) -> u32 {
    let crc = crc32c(payload);
    hdr[0..4].copy_from_slice(&BTC4_WIRE_MAGIC);
    hdr[4..6].copy_from_slice(&width.to_le_bytes());
    hdr[6..8].copy_from_slice(&height.to_le_bytes());
    hdr[8..12].copy_from_slice(&seq.to_le_bytes());
    hdr[12..16].copy_from_slice(&crc.to_le_bytes());
    crc
}

/// Verified metadata for one received live `BTC4` frame over USB-Serial.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Btc4WireMeta {
    pub width: u16,
    pub height: u16,
    pub seq: u32,
    pub crc32c: u32,
    pub payload_len: usize,
}

/// Zero-allocation incremental parser for live `BTC4` USB camera streams (`P4 -> host -> S3`).
///
/// Resynchronizes automatically on `b"BTC4"`, validates frame dimensions against `payload_buf.len()`,
/// and verifies Castagnoli CRC-32C fail-closed before yielding [`Btc4WireMeta`].
pub struct UsbBtc4Receiver {
    hdr: [u8; BTC4_WIRE_HDR_BYTES],
    hdr_pos: usize,
    payload_pos: usize,
    expected_len: usize,
    pending_w: u16,
    pending_h: u16,
    pending_seq: u32,
    pending_crc: u32,
    pub frames_ok: u32,
    pub crc_errors: u32,
}

impl UsbBtc4Receiver {
    pub const fn new() -> Self {
        Self {
            hdr: [0u8; BTC4_WIRE_HDR_BYTES],
            hdr_pos: 0,
            payload_pos: 0,
            expected_len: 0,
            pending_w: 0,
            pending_h: 0,
            pending_seq: 0,
            pending_crc: 0,
            frames_ok: 0,
            crc_errors: 0,
        }
    }

    /// Returns `true` when the parser is actively accumulating a header or frame payload.
    #[inline]
    pub const fn is_receiving(&self) -> bool {
        self.hdr_pos > 0 || self.expected_len > 0
    }

    /// Resets any partially received frame (e.g. after a USB idle timeout) while preserving counters.
    #[inline]
    pub fn reset_partial(&mut self) {
        self.hdr_pos = 0;
        self.payload_pos = 0;
        self.expected_len = 0;
    }

    /// Feeds one incoming byte from USB-Serial-JTAG / UART RX FIFO into the state machine.
    /// Returns `Some(Btc4WireMeta)` when a complete CRC-32C-verified frame is ready in
    /// `payload_buf[..meta.payload_len]`.
    #[inline]
    pub fn push_byte(&mut self, byte: u8, payload_buf: &mut [u8]) -> Option<Btc4WireMeta> {
        if self.expected_len == 0 {
            if self.hdr_pos < 4 {
                if byte == BTC4_WIRE_MAGIC[self.hdr_pos] {
                    self.hdr[self.hdr_pos] = byte;
                    self.hdr_pos += 1;
                } else if byte == BTC4_WIRE_MAGIC[0] {
                    self.hdr[0] = byte;
                    self.hdr_pos = 1;
                } else {
                    self.hdr_pos = 0;
                }
                return None;
            }
            self.hdr[self.hdr_pos] = byte;
            self.hdr_pos += 1;
            if self.hdr_pos == BTC4_WIRE_HDR_BYTES {
                let w = u16::from_le_bytes([self.hdr[4], self.hdr[5]]);
                let h = u16::from_le_bytes([self.hdr[6], self.hdr[7]]);
                let seq = u32::from_le_bytes([
                    self.hdr[8],
                    self.hdr[9],
                    self.hdr[10],
                    self.hdr[11],
                ]);
                let crc = u32::from_le_bytes([
                    self.hdr[12],
                    self.hdr[13],
                    self.hdr[14],
                    self.hdr[15],
                ]);
                let payload_len = ((usize::from(w) + 3) / 4)
                    .saturating_mul((usize::from(h) + 3) / 4)
                    .saturating_mul(4);
                self.hdr_pos = 0;
                if w >= 16 && h >= 16 && payload_len > 0 && payload_len <= payload_buf.len() {
                    self.pending_w = w;
                    self.pending_h = h;
                    self.pending_seq = seq;
                    self.pending_crc = crc;
                    self.expected_len = payload_len;
                    self.payload_pos = 0;
                } else {
                    self.crc_errors = self.crc_errors.saturating_add(1);
                }
            }
            return None;
        }

        payload_buf[self.payload_pos] = byte;
        self.payload_pos += 1;
        if self.payload_pos < self.expected_len {
            return None;
        }

        let len = self.expected_len;
        self.expected_len = 0;
        self.payload_pos = 0;
        let actual_crc = crc32c(&payload_buf[..len]);
        if actual_crc == self.pending_crc {
            self.frames_ok = self.frames_ok.saturating_add(1);
            Some(Btc4WireMeta {
                width: self.pending_w,
                height: self.pending_h,
                seq: self.pending_seq,
                crc32c: actual_crc,
                payload_len: len,
            })
        } else {
            self.crc_errors = self.crc_errors.saturating_add(1);
            None
        }
    }
}

impl Default for UsbBtc4Receiver {
    fn default() -> Self {
        Self::new()
    }
}

/// Per-frame timing and detection report for a live `BTC4` USB camera frame decoded and run
/// through Eidos [`TrackedTagDetector`].
#[derive(Clone, Copy, Debug)]
pub struct LiveBtc4DetectReport {
    pub decode_us: u32,
    pub detect_us: u32,
    pub detected_count: usize,
    pub detected_ids: [u32; 6],
    pub is_full_search: bool,
    pub relock_hits: usize,
}

/// Decodes one live `BTC4` compressed frame (`width x height`, `width <= 320`) IN-PLACE where the
/// compressed payload (`width * height / 4` bytes) is stored at the tail of `r8_buf` starting at
/// `payload_offset = width * height - payload_len`. Eliminates the separate 19.2 KiB `rx_payload`
/// heap buffer on zero-PSRAM MCUs (`ESP32-C5` / `ESP32-C3`), preventing OOM on 5+ real tags!
pub fn decode_btc4_in_place<C: Clock>(
    clock: &C,
    r8_buf: &mut [u8],
    payload_offset: usize,
    width: usize,
    height: usize,
) -> u32 {
    use styx_simd::{
        isp::btc4_to_r8_u32_band,
        mcu::{Btc4x4, decode_r8_btc4x4_band},
    };

    let row_bytes = Btc4x4::row_bytes(width);
    let blocks_y = Btc4x4::blocks_y(height);
    let payload_len = row_bytes.saturating_mul(blocks_y);
    let frame_r8_bytes = width.saturating_mul(height);
    assert!(
        r8_buf.len() >= frame_r8_bytes
            && payload_offset.saturating_add(payload_len) <= r8_buf.len()
            && row_bytes <= 320,
        "decode_btc4_in_place: invalid buffer geometry"
    );

    let td0 = clock.now_us();
    #[repr(align(4))]
    struct AlignedRow([u8; 320]);
    let mut row_blk = AlignedRow([0u8; 320]);
    let fast_u32 = (width & 3) == 0
        && (height & 3) == 0
        && ((r8_buf.as_ptr() as usize) & 3) == 0
        && (row_bytes & 3) == 0;
    let block_cols = width / 4;
    for by in 0..blocks_y {
        let src_off = payload_offset + by * row_bytes;
        row_blk.0[..row_bytes].copy_from_slice(&r8_buf[src_off..src_off + row_bytes]);
        let dst_off = by * 4 * width;
        let band_rows = (height - by * 4).min(4);
        let dst_end = dst_off + band_rows * width;
        if fast_u32 && band_rows == 4 {
            // SAFETY: `row_blk.0` is 4-byte aligned, `r8_buf` is 4-byte aligned, and
            // `row_bytes`, `dst_off`, and `4 * width` are all multiples of 4.
            let src_u32 = unsafe {
                core::slice::from_raw_parts(row_blk.0.as_ptr().cast::<u32>(), row_bytes / 4)
            };
            let dst_u32 = unsafe {
                core::slice::from_raw_parts_mut(
                    r8_buf[dst_off..dst_end].as_mut_ptr().cast::<u32>(),
                    (dst_end - dst_off) / 4,
                )
            };
            let _ = btc4_to_r8_u32_band(src_u32, block_cols, 0..1, dst_u32, block_cols);
        } else {
            decode_r8_btc4x4_band(
                &row_blk.0[..row_bytes],
                row_bytes,
                width,
                band_rows,
                &mut r8_buf[dst_off..dst_end],
                width,
                0..1,
            );
        }
    }
    clock.now_us().saturating_sub(td0) as u32
}

/// Decodes one live `BTC4` compressed frame (`width x height`) into `r8_buf` via Styx
/// [`styx_simd::isp::btc4_to_r8_u32_band`] (fallback [`styx_simd::mcu::decode_r8_btc4x4_band`])
/// and returns decode time in microseconds.
pub fn decode_btc4_to_r8<C: Clock>(
    clock: &C,
    btc4_payload: &[u8],
    width: usize,
    height: usize,
    r8_buf: &mut [u8],
) -> u32 {
    use styx_simd::{
        isp::btc4_to_r8_u32_band,
        mcu::{Btc4x4, decode_r8_btc4x4_band},
    };

    let frame_r8_bytes = width.saturating_mul(height);
    assert!(
        r8_buf.len() >= frame_r8_bytes,
        "decode_btc4_to_r8: r8_buf too small"
    );
    let td0 = clock.now_us();
    let blocks_y = Btc4x4::blocks_y(height);
    if (width & 3) == 0
        && (height & 3) == 0
        && ((btc4_payload.as_ptr() as usize) & 3) == 0
        && ((r8_buf.as_ptr() as usize) & 3) == 0
        && btc4_payload.len() >= (width / 4) * blocks_y * 4
    {
        let block_cols = width / 4;
        // SAFETY: both slices are 4-byte aligned and sized as exact multiples of 4 bytes.
        let src_u32 = unsafe {
            core::slice::from_raw_parts(
                btc4_payload.as_ptr().cast::<u32>(),
                block_cols * blocks_y,
            )
        };
        let dst_u32 = unsafe {
            core::slice::from_raw_parts_mut(r8_buf.as_mut_ptr().cast::<u32>(), frame_r8_bytes / 4)
        };
        let _ = btc4_to_r8_u32_band(src_u32, block_cols, 0..blocks_y, dst_u32, block_cols);
    } else {
        decode_r8_btc4x4_band(
            btc4_payload,
            Btc4x4::row_bytes(width),
            width,
            height,
            &mut r8_buf[..frame_r8_bytes],
            width,
            0..blocks_y,
        );
    }
    clock.now_us().saturating_sub(td0) as u32
}

/// Runs Eidos [`TrackedTagDetector`] on an already-decoded `R8` buffer (`width x height`),
/// returning the recovered `r8_buf` and per-frame timing/detection stats.
pub fn detect_r8_frame<C: Clock, E: BandExecutor>(
    clock: &C,
    exec: &E,
    tracker: &mut TrackedTagDetector,
    width: usize,
    height: usize,
    decode_us: u32,
    r8_buf: &'static mut [u8],
    tag_out: &mut TrackedTagOutput,
) -> (&'static mut [u8], LiveBtc4DetectReport) {
    let frame_r8_bytes = width.saturating_mul(height);
    assert!(
        r8_buf.len() >= frame_r8_bytes,
        "detect_r8_frame: r8_buf too small"
    );
    let ptr = r8_buf.as_mut_ptr();
    let len = r8_buf.len();

    // SAFETY: `frame` and `StaticMutMemory` are dropped before `recovered` is reconstructed below.
    let r8_slice = unsafe { core::slice::from_raw_parts_mut(ptr, frame_r8_bytes) };
    let frame = frame_in_memory(
        FourCc::R8,
        width as u32,
        height as u32,
        StaticMutMemory::new(r8_slice),
    )
    .expect("live BTC4 R8 frame");

    let te0 = clock.now_us();
    let rep = tracker
        .apply_frame_into_with_executor(&frame, tag_out, exec)
        .expect("live BTC4 Eidos detect");
    let detect_us = clock.now_us().saturating_sub(te0) as u32;
    drop(frame);

    let mut detected_ids = [0u32; 6];
    let detected_count = tag_out.validated.kept.items.len();
    for (i, d) in tag_out.validated.kept.items.iter().take(6).enumerate() {
        detected_ids[i] = d.id;
    }

    let recovered = unsafe { core::slice::from_raw_parts_mut(ptr, len) };
    (
        recovered,
        LiveBtc4DetectReport {
            decode_us,
            detect_us,
            detected_count,
            detected_ids,
            is_full_search: rep.plan.full_search.is_some(),
            relock_hits: rep.direct_relock_hits,
        },
    )
}

/// Decodes one live `BTC4` compressed frame (`width x height`) into `r8_buf` via Styx
/// [`styx_simd::mcu::decode_r8_btc4x4_band`] and runs Eidos [`TrackedTagDetector`] using `exec`
/// (single-core or dual-core). Returns the recovered `r8_buf` and per-frame timing/detection stats.
pub fn decode_and_detect_btc4<C: Clock, E: BandExecutor>(
    clock: &C,
    exec: &E,
    tracker: &mut TrackedTagDetector,
    btc4_payload: &[u8],
    width: usize,
    height: usize,
    r8_buf: &'static mut [u8],
    tag_out: &mut TrackedTagOutput,
) -> (&'static mut [u8], LiveBtc4DetectReport) {
    let decode_us = decode_btc4_to_r8(clock, btc4_payload, width, height, r8_buf);
    detect_r8_frame(clock, exec, tracker, width, height, decode_us, r8_buf, tag_out)
}

/// Fused single-pass SMP-parallel `BTC4 -> R8 + RGB565-{LE,BE}` decoder powered by Styx `8cc189e4`
/// (`btc4_to_r8_and_rgb565_le_u32_band` / `btc4_to_r8_and_rgb565_be_u32_band`).
///
/// Decodes `btc4_payload` (`width x height`, multiples of 4) simultaneously into `r8_buf` AND
/// directly into `fb_rgb565` at `(dst_x, dst_y)` (`dst_x` even, `fb_stride_bytes` multiple of 4)
/// split across `exec.join(...)` — eliminating the second `R8 -> RGB565` framebuffer pass!
/// Returns `Some(decode_us)` on aligned fast-path success, or `None` if geometry is unaligned.
#[allow(clippy::too_many_arguments)]
pub fn decode_btc4_to_r8_and_rgb565_band<C: Clock, E: BandExecutor>(
    clock: &C,
    exec: &E,
    btc4_payload: &[u8],
    width: usize,
    height: usize,
    r8_buf: &mut [u8],
    fb_rgb565: &mut [u8],
    fb_stride_bytes: usize,
    dst_x: usize,
    dst_y: usize,
    big_endian: bool,
) -> Option<u32> {
    use styx_simd::{
        isp::{btc4_to_r8_and_rgb565_be_u32_band, btc4_to_r8_and_rgb565_le_u32_band},
        mcu::Btc4x4,
    };

    let blocks_y = Btc4x4::blocks_y(height);
    let block_cols = width / 4;
    let frame_r8_bytes = width.saturating_mul(height);
    let fb_offset = dst_y
        .saturating_mul(fb_stride_bytes)
        .saturating_add(dst_x.saturating_mul(2));
    let fb_needed = fb_offset.saturating_add(height.saturating_mul(fb_stride_bytes));
    if width == 0
        || height == 0
        || (width & 3) != 0
        || (height & 3) != 0
        || (dst_x & 1) != 0
        || (fb_stride_bytes & 3) != 0
        || btc4_payload.len() < block_cols * blocks_y * 4
        || r8_buf.len() < frame_r8_bytes
        || fb_rgb565.len() < fb_needed
        || ((btc4_payload.as_ptr() as usize) & 3) != 0
        || ((r8_buf.as_ptr() as usize) & 3) != 0
        || ((fb_rgb565.as_ptr() as usize) & 3) != 0
    {
        return None;
    }

    let td0 = clock.now_us();
    // SAFETY: pointers and lengths are verified 4-byte aligned multiples of 4 above, and
    // `exec.run_bands` dispatches strictly disjoint `by_range` slices across workers.
    let src_u32 = unsafe {
        core::slice::from_raw_parts(btc4_payload.as_ptr().cast::<u32>(), block_cols * blocks_y)
    };
    let r8_base_addr = r8_buf.as_mut_ptr() as usize;
    let fb_stride_u32 = fb_stride_bytes / 4;
    let fb_base_addr = fb_rgb565[fb_offset..fb_needed].as_mut_ptr() as usize;

    exec.run_bands(blocks_y, |_band, by_range| {
        if by_range.is_empty() {
            return;
        }
        let rows_by = by_range.end - by_range.start;
        let r8_words_off = by_range.start * 4 * block_cols;
        let r8_words_len = rows_by * 4 * block_cols;
        let fb_words_off = by_range.start * 4 * fb_stride_u32;
        let fb_words_len = rows_by * 4 * fb_stride_u32;
        // SAFETY: `by_range` is disjoint per worker and bounded within `0..blocks_y`.
        let r8_band = unsafe {
            core::slice::from_raw_parts_mut(
                (r8_base_addr as *mut u32).add(r8_words_off),
                r8_words_len,
            )
        };
        let fb_band = unsafe {
            core::slice::from_raw_parts_mut(
                (fb_base_addr as *mut u32).add(fb_words_off),
                fb_words_len,
            )
        };
        if big_endian {
            let _ = btc4_to_r8_and_rgb565_be_u32_band(
                src_u32,
                block_cols,
                by_range,
                r8_band,
                block_cols,
                fb_band,
                fb_stride_u32,
            );
        } else {
            let _ = btc4_to_r8_and_rgb565_le_u32_band(
                src_u32,
                block_cols,
                by_range,
                r8_band,
                block_cols,
                fb_band,
                fb_stride_u32,
            );
        }
    });
    Some(clock.now_us().saturating_sub(td0) as u32)
}

/// Zero-PSRAM in-place companion to [`decode_btc4_to_r8_and_rgb565_band`] (`RGB565-BE` for ST7789):
/// decodes compressed `BTC4` stored at `r8_buf[payload_offset..]` simultaneously into `r8_buf` AND
/// `fb_rgb565` at `(dst_x, dst_y)` in one pass (`btc4_to_r8_and_rgb565_be_u32_band`), reading each
/// 4x4 block row once via a tiny 320 B aligned stack strip!
#[allow(clippy::too_many_arguments)]
pub fn decode_btc4_in_place_and_rgb565_be<C: Clock>(
    clock: &C,
    r8_buf: &mut [u8],
    payload_offset: usize,
    width: usize,
    height: usize,
    fb_rgb565: &mut [u8],
    fb_stride_bytes: usize,
    dst_x: usize,
    dst_y: usize,
) -> Option<u32> {
    use styx_simd::{isp::btc4_to_r8_and_rgb565_be_u32_band, mcu::Btc4x4};

    let row_bytes = Btc4x4::row_bytes(width);
    let blocks_y = Btc4x4::blocks_y(height);
    let payload_len = row_bytes.saturating_mul(blocks_y);
    let frame_r8_bytes = width.saturating_mul(height);
    let fb_offset = dst_y
        .saturating_mul(fb_stride_bytes)
        .saturating_add(dst_x.saturating_mul(2));
    let fb_needed = fb_offset.saturating_add(height.saturating_mul(fb_stride_bytes));
    if width == 0
        || height == 0
        || (width & 3) != 0
        || (height & 3) != 0
        || (dst_x & 1) != 0
        || (fb_stride_bytes & 3) != 0
        || row_bytes > 320
        || r8_buf.len() < frame_r8_bytes
        || payload_offset.saturating_add(payload_len) > r8_buf.len()
        || fb_rgb565.len() < fb_needed
        || ((r8_buf.as_ptr() as usize) & 3) != 0
        || ((fb_rgb565.as_ptr() as usize) & 3) != 0
    {
        return None;
    }

    let td0 = clock.now_us();
    #[repr(align(4))]
    struct AlignedRow([u8; 320]);
    let mut row_blk = AlignedRow([0u8; 320]);
    let block_cols = width / 4;
    let fb_stride_u32 = fb_stride_bytes / 4;
    for by in 0..blocks_y {
        let src_off = payload_offset + by * row_bytes;
        row_blk.0[..row_bytes].copy_from_slice(&r8_buf[src_off..src_off + row_bytes]);
        let dst_r8_off = by * 4 * width;
        let dst_fb_off = fb_offset + by * 4 * fb_stride_bytes;
        // SAFETY: `row_blk.0`, `r8_buf`, and `fb_rgb565` offsets are all 4-byte aligned.
        let src_u32 = unsafe {
            core::slice::from_raw_parts(row_blk.0.as_ptr().cast::<u32>(), block_cols)
        };
        let dst_r8_u32 = unsafe {
            core::slice::from_raw_parts_mut(
                r8_buf[dst_r8_off..dst_r8_off + 4 * width]
                    .as_mut_ptr()
                    .cast::<u32>(),
                width,
            )
        };
        let dst_fb_u32 = unsafe {
            core::slice::from_raw_parts_mut(
                fb_rgb565[dst_fb_off..dst_fb_off + 4 * fb_stride_bytes]
                    .as_mut_ptr()
                    .cast::<u32>(),
                4 * fb_stride_u32,
            )
        };
        let _ = btc4_to_r8_and_rgb565_be_u32_band(
            src_u32,
            block_cols,
            0..1,
            dst_r8_u32,
            block_cols,
            dst_fb_u32,
            fb_stride_u32,
        );
    }
    Some(clock.now_us().saturating_sub(td0) as u32)
}

/// Converts a dynamic-graph HSV hue interval (`hue_min..=hue_max` in `0..=179` OpenCV degrees,
/// wrapping if `hue_min > hue_max`) + saturation floor (`sat_min`) into a zero-float Styx
/// [`styx_simd::mcu::ColorGate`] (`Y`, `Cb`, `Cr`, `sat_min`) via an exact 18-sector BT.601 LUT.
pub fn hue_range_to_color_gate(hue_min: u8, hue_max: u8, sat_min: u8) -> styx_simd::mcu::ColorGate {
    // BT.601 (Cb, Cr) of saturated pure hues every 10 OpenCV-hue steps (0..=170 -> 0..=340 deg).
    const HUE_CBCR: [(u8, u8); 18] = [
        (85, 255),  // 0:   0 deg  (Red)
        (60, 232),  // 10:  20 deg (Red-Orange)
        (36, 200),  // 20:  40 deg (Orange)
        (16, 146),  // 30:  60 deg (Yellow)
        (28, 108),  // 40:  80 deg (Yellow-Green)
        (44, 62),   // 50:  100 deg (Green-Yellow)
        (54, 21),   // 60:  120 deg (Green)
        (88, 18),   // 70:  140 deg (Green-Cyan)
        (132, 16),  // 80:  160 deg (Cyan-Green)
        (171, 0),   // 90:  180 deg (Cyan)
        (206, 22),  // 100: 200 deg (Cyan-Blue)
        (234, 60),  // 110: 220 deg (Blue-Cyan)
        (255, 107), // 120: 240 deg (Blue)
        (246, 152), // 130: 260 deg (Blue-Magenta)
        (228, 198), // 140: 280 deg (Magenta-Blue)
        (202, 235), // 150: 300 deg (Magenta)
        (168, 252), // 160: 320 deg (Magenta-Red)
        (124, 255), // 170: 340 deg (Red-Magenta)
    ];
    let h0 = hue_min.min(179);
    let h1 = hue_max.min(179);
    let mut cb_min = 255u8;
    let mut cb_max = 0u8;
    let mut cr_min = 255u8;
    let mut cr_max = 0u8;
    let mut any = false;
    for (idx, &(cb, cr)) in HUE_CBCR.iter().enumerate() {
        let deg = (idx * 10) as u8;
        let in_arc = if h0 <= h1 {
            deg >= h0.saturating_sub(10) && deg <= h1.saturating_add(10)
        } else {
            deg >= h0.saturating_sub(10) || deg <= h1.saturating_add(10)
        };
        if in_arc {
            cb_min = cb_min.min(cb);
            cb_max = cb_max.max(cb);
            cr_min = cr_min.min(cr);
            cr_max = cr_max.max(cr);
            any = true;
        }
    }
    if !any {
        cb_min = 0;
        cb_max = 255;
        cr_min = 0;
        cr_max = 255;
    } else {
        // Pull bounds gently toward neutral 128 so realistic indoor saturation passes cleanly.
        cb_min = cb_min.min(((u16::from(cb_min) + 128) / 2) as u8).saturating_sub(12);
        cb_max = cb_max.max(((u16::from(cb_max) + 128) / 2) as u8).saturating_add(12);
        cr_min = cr_min.min(((u16::from(cr_min) + 128) / 2) as u8).saturating_sub(12);
        cr_max = cr_max.max(((u16::from(cr_max) + 128) / 2) as u8).saturating_add(12);
    }
    styx_simd::mcu::ColorGate {
        y_min: 28,
        y_max: 248,
        cb_min,
        cb_max,
        cr_min,
        cr_max,
        sat_min,
    }
}
