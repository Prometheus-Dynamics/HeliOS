//! Shared zero-alloc `#![no_std]` mini HeliOS Vision Node USB-serial protocol, dynamic
//! fixed-size `[GraphStage; 8]` pipeline executor, and integer CV kernels.
//!
//! Supported host line commands (case-insensitive verb, `\n` or `\r\n` terminated):
//! - `GET CFG` -> `[CFG] {"board":"...","camera":"ov5647"|"virtual","family":"...","mode":"...","threshold":128,"decimate":2,"led":[r,g,b],"fps_cap":0}`
//! - `GET GRAPH` -> `[GRAPH] {"nodes":[...],"edges":[...]}`
//! - `SET GRAPH <compact>` (e.g. `SET GRAPH cam->sobel(thr=96)->ccl->out` or
//!   `SET GRAPH cam->blur->otsu->apriltag(family=36h11,decimate=2)->out` or
//!   `SET GRAPH cam->fast(thr=40)->out`) -> updates the `[GraphStage; 8]` pipeline and
//!   immediately emits both `[GRAPH] {...}` and `[CFG] {...}`.
//! - `SET family=36h11|16h5|25h9|aruco4x4`, `mode=tag|sobel|otsu|ccl|fast`,
//!   `threshold=<0..255>`, `decimate=<1..4>`, `led=<r>,<g>,<b>`, `fps_cap=<0..120>` ->
//!   updates config & active graph and immediately emits `[CFG] {...}`.
//! - `SNAP` -> emits one `[FRAME] w=80 h=60 fmt=r8 b64=<base64>` line on the next frame.
//! - `STREAM ON [hz]` / `STREAM OFF` -> periodic frame streaming at capped Hz.

use core::fmt;

use eidos_aruco::{
    ArucoDictionary,
    dictionaries::{DICT_4X4_50, DICT_APRILTAG_16H5, DICT_APRILTAG_25H9, DICT_APRILTAG_36H11},
};

/// Width of the compact USB-serial live preview frame (`80x60 = 4,800 B` -> `6,400` base64 chars).
pub const STREAM_W: usize = 80;
/// Height of the compact USB-serial live preview frame.
pub const STREAM_H: usize = 60;
/// Total grayscale R8 byte count of one streamed preview frame (exact multiple of 3 for base64).
pub const STREAM_BYTES: usize = STREAM_W * STREAM_H;
/// Maximum number of stages in a static zero-alloc ESP32 pipeline graph.
pub const MAX_GRAPH_STAGES: usize = 8;

/// Active fiducial dictionary selectable at runtime via `SET family=...` or `SET GRAPH`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TagFamily {
    April16h5,
    April25h9,
    April36h11,
    Aruco4x4,
}

impl TagFamily {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::April16h5 => "16h5",
            Self::April25h9 => "25h9",
            Self::April36h11 => "36h11",
            Self::Aruco4x4 => "aruco4x4",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        let s = raw.trim();
        if s.eq_ignore_ascii_case("16h5") || s.eq_ignore_ascii_case("apriltag_16h5") {
            Some(Self::April16h5)
        } else if s.eq_ignore_ascii_case("25h9") || s.eq_ignore_ascii_case("apriltag_25h9") {
            Some(Self::April25h9)
        } else if s.eq_ignore_ascii_case("36h11") || s.eq_ignore_ascii_case("apriltag_36h11") {
            Some(Self::April36h11)
        } else if s.eq_ignore_ascii_case("aruco4x4")
            || s.eq_ignore_ascii_case("aruco_4x4")
            || s.eq_ignore_ascii_case("aruco_4x4_50")
            || s.eq_ignore_ascii_case("4x4_50")
            || s.eq_ignore_ascii_case("4x4")
        {
            Some(Self::Aruco4x4)
        } else {
            None
        }
    }

    pub fn dictionary(self) -> &'static ArucoDictionary {
        match self {
            Self::April16h5 => &DICT_APRILTAG_16H5,
            Self::April25h9 => &DICT_APRILTAG_25H9,
            Self::April36h11 => &DICT_APRILTAG_36H11,
            Self::Aruco4x4 => &DICT_4X4_50,
        }
    }
}

/// Active CV pipeline mode selectable at runtime via `SET mode=...` (synced with `PipelineGraph`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VisionMode {
    Tag,
    Sobel,
    Otsu,
    Ccl,
    Fast,
}

impl VisionMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Tag => "tag",
            Self::Sobel => "sobel",
            Self::Otsu => "otsu",
            Self::Ccl => "ccl",
            Self::Fast => "fast",
        }
    }

    pub const fn hud_label(self) -> &'static str {
        match self {
            Self::Tag => "TAG",
            Self::Sobel => "SOBEL",
            Self::Otsu => "OTSU",
            Self::Ccl => "CCL",
            Self::Fast => "FAST",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        let s = raw.trim();
        if s.eq_ignore_ascii_case("tag")
            || s.eq_ignore_ascii_case("apriltag")
            || s.eq_ignore_ascii_case("aruco")
        {
            Some(Self::Tag)
        } else if s.eq_ignore_ascii_case("sobel") || s.eq_ignore_ascii_case("edges") {
            Some(Self::Sobel)
        } else if s.eq_ignore_ascii_case("otsu") || s.eq_ignore_ascii_case("binary") {
            Some(Self::Otsu)
        } else if s.eq_ignore_ascii_case("ccl") || s.eq_ignore_ascii_case("blobs") {
            Some(Self::Ccl)
        } else if s.eq_ignore_ascii_case("fast") || s.eq_ignore_ascii_case("corners") {
            Some(Self::Fast)
        } else {
            None
        }
    }
}

/// Individual stage kind in a static `[GraphStage; MAX_GRAPH_STAGES]` dynamic pipeline graph.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StageKind {
    Source,
    Blur,
    Threshold,
    Sobel,
    Otsu,
    Ccl,
    Fast,
    AprilTag,
    Sink,
}

impl StageKind {
    pub const fn json_kind(self) -> &'static str {
        match self {
            Self::Source => "source",
            Self::Blur => "blur",
            Self::Threshold => "threshold",
            Self::Sobel => "sobel",
            Self::Otsu => "otsu",
            Self::Ccl => "ccl",
            Self::Fast => "fast",
            Self::AprilTag => "apriltag",
            Self::Sink => "sink",
        }
    }

    pub const fn base_id(self) -> &'static str {
        match self {
            Self::Source => "cam",
            Self::Blur => "blur",
            Self::Threshold => "threshold",
            Self::Sobel => "sobel",
            Self::Otsu => "otsu",
            Self::Ccl => "ccl",
            Self::Fast => "fast",
            Self::AprilTag => "det",
            Self::Sink => "out",
        }
    }

    pub const fn is_pixel_op(self) -> bool {
        matches!(
            self,
            Self::Blur | Self::Threshold | Self::Sobel | Self::Otsu | Self::Ccl | Self::Fast
        )
    }

    pub fn parse(raw: &str) -> Option<Self> {
        let s = raw.trim();
        if s.eq_ignore_ascii_case("cam")
            || s.eq_ignore_ascii_case("source")
            || s.eq_ignore_ascii_case("camera")
        {
            Some(Self::Source)
        } else if s.eq_ignore_ascii_case("blur")
            || s.eq_ignore_ascii_case("box")
            || s.eq_ignore_ascii_case("gaussian")
        {
            Some(Self::Blur)
        } else if s.eq_ignore_ascii_case("threshold")
            || s.eq_ignore_ascii_case("thresh")
            || s.eq_ignore_ascii_case("thr")
            || s.eq_ignore_ascii_case("binary")
        {
            Some(Self::Threshold)
        } else if s.eq_ignore_ascii_case("sobel") || s.eq_ignore_ascii_case("edges") {
            Some(Self::Sobel)
        } else if s.eq_ignore_ascii_case("otsu") {
            Some(Self::Otsu)
        } else if s.eq_ignore_ascii_case("ccl") || s.eq_ignore_ascii_case("blobs") {
            Some(Self::Ccl)
        } else if s.eq_ignore_ascii_case("fast") || s.eq_ignore_ascii_case("corners") {
            Some(Self::Fast)
        } else if s.eq_ignore_ascii_case("apriltag")
            || s.eq_ignore_ascii_case("tag")
            || s.eq_ignore_ascii_case("aruco")
            || s.eq_ignore_ascii_case("det")
        {
            Some(Self::AprilTag)
        } else if s.eq_ignore_ascii_case("out")
            || s.eq_ignore_ascii_case("sink")
            || s.eq_ignore_ascii_case("display")
        {
            Some(Self::Sink)
        } else {
            None
        }
    }
}

/// One configured stage inside [`PipelineGraph`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GraphStage {
    pub kind: StageKind,
    pub threshold: u8,
    pub family: TagFamily,
    pub decimate: u8,
}

impl GraphStage {
    pub const fn new(kind: StageKind) -> Self {
        Self {
            kind,
            threshold: 128,
            family: TagFamily::April16h5,
            decimate: 2,
        }
    }
}

/// Fixed-capacity zero-alloc linear vision pipeline graph (`MAX_GRAPH_STAGES = 8`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PipelineGraph {
    pub stages: [GraphStage; MAX_GRAPH_STAGES],
    pub len: usize,
}

impl PipelineGraph {
    /// Default 3-stage pipeline: `cam -> det(apriltag 16h5, decimate=2) -> out`.
    pub const fn default_apriltag() -> Self {
        let mut stages = [GraphStage::new(StageKind::Sink); MAX_GRAPH_STAGES];
        stages[0] = GraphStage::new(StageKind::Source);
        stages[1] = GraphStage::new(StageKind::AprilTag);
        stages[2] = GraphStage::new(StageKind::Sink);
        Self { stages, len: 3 }
    }

    pub fn active_stages(&self) -> &[GraphStage] {
        &self.stages[..self.len.min(MAX_GRAPH_STAGES)]
    }

    pub fn has_pixel_ops(&self) -> bool {
        self.active_stages().iter().any(|s| s.kind.is_pixel_op())
    }

    pub fn has_apriltag(&self) -> bool {
        self.active_stages()
            .iter()
            .any(|s| s.kind == StageKind::AprilTag)
    }

    /// True when the graph is a pure AprilTag pipeline (zero pre-filter pixel ops), allowing
    /// full-resolution native hardware fast-paths (e.g. 63.6 FPS P4 PPA + 3D AR cubes).
    pub fn is_pure_tag(&self) -> bool {
        self.has_apriltag() && !self.has_pixel_ops()
    }

    /// Short uppercase HUD label describing the active pipeline.
    pub fn hud_label(&self) -> &'static str {
        if self.is_pure_tag() {
            return "TAG";
        }
        let mut op_count = 0usize;
        let mut last_op = None;
        for s in self.active_stages() {
            if s.kind.is_pixel_op() {
                op_count += 1;
                last_op = Some(s.kind);
            }
        }
        if op_count > 1 {
            return "GRAPH";
        }
        match last_op {
            Some(StageKind::Blur) => "BLUR",
            Some(StageKind::Threshold) => "THRESH",
            Some(StageKind::Sobel) => "SOBEL",
            Some(StageKind::Otsu) => "OTSU",
            Some(StageKind::Ccl) => "CCL",
            Some(StageKind::Fast) => "FAST",
            _ => "PASS",
        }
    }

    /// Formats a stage's deterministic unique node ID into `f`.
    fn write_node_id(&self, idx: usize, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let kind = self.stages[idx].kind;
        let mut prior = 0usize;
        for s in &self.stages[..idx] {
            if s.kind == kind {
                prior += 1;
            }
        }
        f.write_str(kind.base_id())?;
        if prior > 0 {
            write!(f, "{}", prior + 1)?;
        }
        Ok(())
    }
}

/// Formatter wrapper emitting `[GRAPH] {"nodes":[...],"edges":[...]}` cleanly with zero heap.
pub struct GraphJson<'a> {
    pub graph: &'a PipelineGraph,
    pub cfg: &'a NodeConfig,
}

impl fmt::Display for GraphJson<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let n = self.graph.len.min(MAX_GRAPH_STAGES);
        f.write_str("[GRAPH] {\"nodes\":[")?;
        for i in 0..n {
            if i > 0 {
                f.write_str(",")?;
            }
            let st = self.graph.stages[i];
            f.write_str("{\"id\":\"")?;
            self.graph.write_node_id(i, f)?;
            write!(f, "\",\"kind\":\"{}\",\"params\":{{", st.kind.json_kind())?;
            match st.kind {
                StageKind::Source => {
                    write!(f, "\"fps_cap\":{}", self.cfg.fps_cap)?;
                }
                StageKind::Blur => {}
                StageKind::Threshold
                | StageKind::Sobel
                | StageKind::Otsu
                | StageKind::Ccl
                | StageKind::Fast => {
                    write!(f, "\"thr\":{}", st.threshold)?;
                }
                StageKind::AprilTag => {
                    write!(
                        f,
                        "\"family\":\"{}\",\"decimate\":{}",
                        st.family.as_str(),
                        st.decimate
                    )?;
                }
                StageKind::Sink => {
                    write!(
                        f,
                        "\"led\":[{},{},{}]",
                        self.cfg.led[0], self.cfg.led[1], self.cfg.led[2]
                    )?;
                }
            }
            f.write_str("}}")?;
        }
        f.write_str("],\"edges\":[")?;
        for i in 0..n.saturating_sub(1) {
            if i > 0 {
                f.write_str(",")?;
            }
            f.write_str("[\"")?;
            self.graph.write_node_id(i, f)?;
            f.write_str("\",\"")?;
            self.graph.write_node_id(i + 1, f)?;
            f.write_str("\"]")?;
        }
        f.write_str("]}")
    }
}

/// Live mutable runtime configuration for one ESP32 HeliOS vision node.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NodeConfig {
    pub board: &'static str,
    pub camera: &'static str,
    pub family: TagFamily,
    pub mode: VisionMode,
    pub threshold: u8,
    pub decimate: u8,
    pub led: [u8; 3],
    pub led_override: bool,
    pub fps_cap: u8,
}

impl NodeConfig {
    pub const fn new(board: &'static str, camera: &'static str) -> Self {
        Self {
            board,
            camera,
            family: TagFamily::April16h5,
            mode: VisionMode::Tag,
            threshold: 128,
            decimate: 2,
            led: [0, 180, 220],
            led_override: false,
            fps_cap: 0,
        }
    }
}

impl fmt::Display for NodeConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "[CFG] {{\"board\":\"{}\",\"camera\":\"{}\",\"family\":\"{}\",\"mode\":\"{}\",\"threshold\":{},\"decimate\":{},\"led\":[{},{},{}],\"fps_cap\":{}}}",
            self.board,
            self.camera,
            self.family.as_str(),
            self.mode.as_str(),
            self.threshold,
            self.decimate,
            self.led[0],
            self.led[1],
            self.led[2],
            self.fps_cap,
        )
    }
}

/// Side-effect flags collected while polling incoming USB-serial command bytes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct NodeActions {
    pub emit_cfg: bool,
    pub emit_graph: bool,
    pub family_changed: bool,
    pub mode_changed: bool,
    pub led_changed: bool,
}

/// Non-blocking line parser + dynamic graph + frame-stream scheduler for USB-serial vision nodes.
pub struct NodeProto {
    pub cfg: NodeConfig,
    pub graph: PipelineGraph,
    pub stream_on: bool,
    pub stream_interval_us: u64,
    default_stream_interval_us: u64,
    min_stream_interval_us: u64,
    last_stream_us: u64,
    snap_pending: bool,
    rx_buf: [u8; 256],
    rx_len: usize,
    rx_overflow: bool,
}

impl NodeProto {
    /// Creates a new protocol handler.
    /// - `default_stream_hz`: default rate for `STREAM ON` (e.g. `4` for USB-CDC, `1` for 115200 UART0).
    /// - `max_stream_hz`: upper clamp for `STREAM ON <hz>` so serial never saturates.
    pub const fn new(
        board: &'static str,
        camera: &'static str,
        default_stream_hz: u32,
        max_stream_hz: u32,
    ) -> Self {
        let def_hz = if default_stream_hz == 0 {
            1
        } else {
            default_stream_hz
        };
        let max_hz = if max_stream_hz < def_hz {
            def_hz
        } else {
            max_stream_hz
        };
        let def_us = 1_000_000 / (def_hz as u64);
        let min_us = 1_000_000 / (max_hz as u64);
        Self {
            cfg: NodeConfig::new(board, camera),
            graph: PipelineGraph::default_apriltag(),
            stream_on: false,
            stream_interval_us: def_us,
            default_stream_interval_us: def_us,
            min_stream_interval_us: min_us,
            last_stream_us: 0,
            snap_pending: false,
            rx_buf: [0; 256],
            rx_len: 0,
            rx_overflow: false,
        }
    }

    /// Returns a zero-alloc [`Display`] formatter for `[GRAPH] {...}`.
    pub const fn graph_json(&self) -> GraphJson<'_> {
        GraphJson {
            graph: &self.graph,
            cfg: &self.cfg,
        }
    }

    /// Feeds one raw byte from USB-Serial-JTAG or UART0 RX FIFO (zero allocation, non-blocking).
    pub fn push_rx_byte(&mut self, byte: u8, actions: &mut NodeActions) {
        if byte == b'\r' {
            return;
        }
        if byte == b'\n' {
            if !self.rx_overflow && self.rx_len > 0 {
                let mut line = [0u8; 256];
                let n = self.rx_len;
                line[..n].copy_from_slice(&self.rx_buf[..n]);
                self.rx_len = 0;
                if let Ok(text) = core::str::from_utf8(&line[..n]) {
                    self.handle_line(text, actions);
                }
            } else {
                self.rx_len = 0;
                self.rx_overflow = false;
            }
            return;
        }
        if self.rx_overflow {
            return;
        }
        if self.rx_len < self.rx_buf.len() {
            if (0x20..=0x7E).contains(&byte) || byte == b'\t' {
                self.rx_buf[self.rx_len] = byte;
                self.rx_len += 1;
            }
        } else {
            self.rx_overflow = true;
        }
    }

    /// Parses one complete trimmed command line and updates `self` + `actions`.
    pub fn handle_line(&mut self, raw: &str, actions: &mut NodeActions) {
        let line = raw.trim();
        if line.is_empty() {
            return;
        }
        let mut parts = line.split_ascii_whitespace();
        let Some(cmd) = parts.next() else {
            return;
        };

        if cmd.eq_ignore_ascii_case("SNAP") {
            self.snap_pending = true;
            return;
        }

        if cmd.eq_ignore_ascii_case("GET") {
            if let Some(arg) = parts.next() {
                if arg.eq_ignore_ascii_case("CFG") {
                    actions.emit_cfg = true;
                } else if arg.eq_ignore_ascii_case("GRAPH") {
                    actions.emit_graph = true;
                }
            }
            return;
        }

        if cmd.eq_ignore_ascii_case("STREAM") {
            if let Some(arg) = parts.next() {
                if arg.eq_ignore_ascii_case("ON") {
                    self.stream_on = true;
                    if let Some(hz_s) = parts.next()
                        && let Some(hz) = parse_u8(hz_s)
                        && hz > 0
                    {
                        let req_us = 1_000_000u64 / u64::from(hz);
                        self.stream_interval_us = req_us.max(self.min_stream_interval_us);
                    } else {
                        self.stream_interval_us = self.default_stream_interval_us;
                    }
                    self.snap_pending = true;
                } else if arg.eq_ignore_ascii_case("OFF") {
                    self.stream_on = false;
                    self.snap_pending = false;
                }
            }
            return;
        }

        if cmd.eq_ignore_ascii_case("SET") {
            // Check for `SET GRAPH <compact>` (preserving everything after `GRAPH` verbatim).
            let rest = line[cmd.len()..].trim_start();
            if rest.len() >= 5
                && rest[..5].eq_ignore_ascii_case("GRAPH")
                && rest
                    .as_bytes()
                    .get(5)
                    .is_none_or(|b| b.is_ascii_whitespace())
            {
                let spec = rest[5..].trim();
                if !spec.is_empty() && self.apply_graph_spec(spec, actions) {
                    actions.emit_graph = true;
                    actions.emit_cfg = true;
                }
                return;
            }

            let mut saw_any = false;
            let mut mode_touched = false;
            for tok in parts {
                if let Some((k, v)) = tok.split_once('=') {
                    saw_any = true;
                    if k.trim().eq_ignore_ascii_case("mode") {
                        mode_touched = true;
                    }
                    self.apply_kv(k.trim(), v.trim(), actions);
                }
            }
            if saw_any {
                self.sync_graph_from_cfg(mode_touched);
                actions.emit_cfg = true;
            }
        }
    }

    fn apply_kv(&mut self, key: &str, val: &str, actions: &mut NodeActions) {
        if key.eq_ignore_ascii_case("family") {
            if let Some(fam) = TagFamily::parse(val)
                && fam != self.cfg.family
            {
                self.cfg.family = fam;
                actions.family_changed = true;
            }
        } else if key.eq_ignore_ascii_case("mode") {
            if let Some(mode) = VisionMode::parse(val)
                && mode != self.cfg.mode
            {
                self.cfg.mode = mode;
                actions.mode_changed = true;
            }
        } else if key.eq_ignore_ascii_case("threshold") || key.eq_ignore_ascii_case("thr") {
            if let Some(t) = parse_u8(val) {
                self.cfg.threshold = t;
            }
        } else if key.eq_ignore_ascii_case("decimate") {
            if let Some(d) = parse_u8(val) {
                self.cfg.decimate = d.clamp(1, 4);
            }
        } else if key.eq_ignore_ascii_case("fps_cap") {
            if let Some(cap) = parse_u8(val) {
                self.cfg.fps_cap = cap.min(120);
            }
        } else if key.eq_ignore_ascii_case("led")
            && let Some(rgb) = parse_rgb_csv(val)
        {
            self.cfg.led = rgb;
            self.cfg.led_override = true;
            actions.led_changed = true;
        }
    }

    /// Keeps `self.graph` synchronized when legacy `SET mode=/family=/threshold=/decimate=` is used.
    fn sync_graph_from_cfg(&mut self, rebuild_mode_stage: bool) {
        if rebuild_mode_stage {
            let mid = match self.cfg.mode {
                VisionMode::Tag => StageKind::AprilTag,
                VisionMode::Sobel => StageKind::Sobel,
                VisionMode::Otsu => StageKind::Otsu,
                VisionMode::Ccl => StageKind::Ccl,
                VisionMode::Fast => StageKind::Fast,
            };
            let mut stages = [GraphStage::new(StageKind::Sink); MAX_GRAPH_STAGES];
            stages[0] = GraphStage::new(StageKind::Source);
            stages[1] = GraphStage {
                kind: mid,
                threshold: self.cfg.threshold,
                family: self.cfg.family,
                decimate: self.cfg.decimate,
            };
            stages[2] = GraphStage::new(StageKind::Sink);
            self.graph = PipelineGraph { stages, len: 3 };
            return;
        }
        // Update matching parameters in-place across existing graph stages.
        for s in &mut self.graph.stages[..self.graph.len] {
            match s.kind {
                StageKind::AprilTag => {
                    s.family = self.cfg.family;
                    s.decimate = self.cfg.decimate;
                }
                StageKind::Threshold
                | StageKind::Sobel
                | StageKind::Otsu
                | StageKind::Ccl
                | StageKind::Fast => {
                    s.threshold = self.cfg.threshold;
                }
                StageKind::Source | StageKind::Blur | StageKind::Sink => {}
            }
        }
    }

    /// Parses compact `SET GRAPH cam->sobel(thr=96)->ccl->out` into `self.graph` (`[GraphStage; 8]`).
    fn apply_graph_spec(&mut self, spec: &str, actions: &mut NodeActions) -> bool {
        let mut stages = [GraphStage::new(StageKind::Sink); MAX_GRAPH_STAGES];
        let mut len = 0usize;

        for raw_seg in spec.split("->") {
            let seg = raw_seg.trim();
            if seg.is_empty() {
                continue;
            }
            if len >= MAX_GRAPH_STAGES {
                break;
            }
            let (name_part, params_part) = if let Some(open) = seg.find('(') {
                let close = seg.rfind(')').unwrap_or(seg.len());
                (&seg[..open], Some(&seg[open + 1..close]))
            } else {
                (seg, None)
            };
            let Some(kind) = StageKind::parse(name_part) else {
                return false;
            };
            let mut stage = GraphStage {
                kind,
                threshold: self.cfg.threshold,
                family: self.cfg.family,
                decimate: self.cfg.decimate,
            };
            if let Some(params) = params_part {
                self.parse_stage_params(params, &mut stage, actions);
            }
            stages[len] = stage;
            len += 1;
        }

        if len == 0 {
            return false;
        }
        // Ensure a Source at index 0 and Sink at the tail if space allows.
        if stages[0].kind != StageKind::Source && len < MAX_GRAPH_STAGES {
            for i in (0..len).rev() {
                stages[i + 1] = stages[i];
            }
            stages[0] = GraphStage::new(StageKind::Source);
            len += 1;
        }
        if stages[len - 1].kind != StageKind::Sink && len < MAX_GRAPH_STAGES {
            stages[len] = GraphStage::new(StageKind::Sink);
            len += 1;
        }

        self.graph = PipelineGraph { stages, len };
        actions.mode_changed = true;

        // Sync `self.cfg` summary fields from the new graph so `GET CFG` stays consistent.
        let mut first_thr: Option<u8> = None;
        let mut last_mode = VisionMode::Tag;
        for s in self.graph.active_stages() {
            match s.kind {
                StageKind::AprilTag => {
                    if s.family != self.cfg.family {
                        self.cfg.family = s.family;
                        actions.family_changed = true;
                    }
                    self.cfg.decimate = s.decimate;
                    last_mode = VisionMode::Tag;
                }
                StageKind::Sobel => {
                    if first_thr.is_none() {
                        first_thr = Some(s.threshold);
                    }
                    last_mode = VisionMode::Sobel;
                }
                StageKind::Otsu => {
                    if first_thr.is_none() {
                        first_thr = Some(s.threshold);
                    }
                    last_mode = VisionMode::Otsu;
                }
                StageKind::Ccl => {
                    if first_thr.is_none() {
                        first_thr = Some(s.threshold);
                    }
                    last_mode = VisionMode::Ccl;
                }
                StageKind::Fast => {
                    if first_thr.is_none() {
                        first_thr = Some(s.threshold);
                    }
                    last_mode = VisionMode::Fast;
                }
                StageKind::Threshold => {
                    if first_thr.is_none() {
                        first_thr = Some(s.threshold);
                    }
                    last_mode = VisionMode::Otsu;
                }
                StageKind::Source | StageKind::Blur | StageKind::Sink => {}
            }
        }
        if let Some(t) = first_thr {
            self.cfg.threshold = t;
        }
        self.cfg.mode = last_mode;
        true
    }

    fn parse_stage_params(
        &mut self,
        params: &str,
        stage: &mut GraphStage,
        actions: &mut NodeActions,
    ) {
        // Parse comma-separated `k=v` pairs while supporting `led=r,g,b` and `led=[r,g,b]`.
        let bytes = params.as_bytes();
        let mut i = 0usize;
        while i < bytes.len() {
            while i < bytes.len() && (bytes[i] == b',' || bytes[i].is_ascii_whitespace()) {
                i += 1;
            }
            if i >= bytes.len() {
                break;
            }
            let start = i;
            let mut in_brackets = false;
            while i < bytes.len() {
                let b = bytes[i];
                if b == b'[' {
                    in_brackets = true;
                } else if b == b']' {
                    in_brackets = false;
                } else if b == b',' && !in_brackets {
                    // If this pair is `led=r,g,b` (next segment has no `=`), keep consuming.
                    let cur = &params[start..i];
                    let is_led = cur
                        .split_once('=')
                        .is_some_and(|(k, _)| k.trim().eq_ignore_ascii_case("led"));
                    if is_led {
                        let rest = &params[i + 1..];
                        let next_seg = rest.split(',').next().unwrap_or("");
                        if !next_seg.contains('=') {
                            i += 1;
                            continue;
                        }
                    }
                    break;
                }
                i += 1;
            }
            let item = params[start..i].trim();
            if let Some((k, v)) = item.split_once('=') {
                let key = k.trim();
                let val = v.trim().trim_matches(|c| c == '[' || c == ']');
                if key.eq_ignore_ascii_case("thr") || key.eq_ignore_ascii_case("threshold") {
                    if let Some(t) = parse_u8(val) {
                        stage.threshold = t;
                    }
                } else if key.eq_ignore_ascii_case("family") || key.eq_ignore_ascii_case("dict") {
                    if let Some(fam) = TagFamily::parse(val) {
                        stage.family = fam;
                    }
                } else if key.eq_ignore_ascii_case("decimate") || key.eq_ignore_ascii_case("dec") {
                    if let Some(d) = parse_u8(val) {
                        stage.decimate = d.clamp(1, 4);
                    }
                } else if key.eq_ignore_ascii_case("fps_cap") || key.eq_ignore_ascii_case("fps") {
                    if let Some(cap) = parse_u8(val) {
                        self.cfg.fps_cap = cap.min(120);
                    }
                } else if key.eq_ignore_ascii_case("led")
                    && let Some(rgb) = parse_rgb_csv(val)
                {
                    self.cfg.led = rgb;
                    self.cfg.led_override = true;
                    actions.led_changed = true;
                }
            }
        }
    }

    /// Returns `true` when the caller should capture & emit one `[FRAME]` line now.
    /// Zero-cost when neither `SNAP` nor `STREAM ON` is active.
    #[inline]
    pub fn should_emit_frame(&mut self, now_us: u64) -> bool {
        if self.snap_pending {
            self.snap_pending = false;
            self.last_stream_us = now_us;
            return true;
        }
        if self.stream_on && now_us.saturating_sub(self.last_stream_us) >= self.stream_interval_us {
            self.last_stream_us = now_us;
            return true;
        }
        false
    }

    /// Returns microseconds to busy-wait/delay at the end of a frame to honor `fps_cap` (`0` = uncapped).
    #[inline]
    pub const fn pacing_delay_us(&self, frame_elapsed_us: u32) -> u32 {
        if self.cfg.fps_cap == 0 {
            return 0;
        }
        let target_us = 1_000_000 / (self.cfg.fps_cap as u32);
        target_us.saturating_sub(frame_elapsed_us)
    }
}

fn parse_u8(s: &str) -> Option<u8> {
    let bytes = s.as_bytes();
    if bytes.is_empty() || bytes.len() > 3 {
        return None;
    }
    let mut acc: u16 = 0;
    for &b in bytes {
        if !b.is_ascii_digit() {
            return None;
        }
        acc = acc * 10 + u16::from(b - b'0');
    }
    u8::try_from(acc).ok()
}

fn parse_rgb_csv(s: &str) -> Option<[u8; 3]> {
    let mut it = s.split([',', ':']);
    let r = parse_u8(it.next()?.trim())?;
    let g = parse_u8(it.next()?.trim())?;
    let b = parse_u8(it.next()?.trim())?;
    if it.next().is_some() {
        return None;
    }
    Some([r, g, b])
}

/// Fast zero-alloc nearest-neighbor downscale of an `R8` grayscale image into `80x60`.
pub fn downsample_r8_to_80x60(
    src: &[u8],
    src_w: usize,
    src_h: usize,
    dst: &mut [u8; STREAM_BYTES],
) {
    if src_w == 0 || src_h == 0 || src.len() < src_w * src_h {
        dst.fill(0);
        return;
    }
    for dy in 0..STREAM_H {
        let sy = (dy * src_h) / STREAM_H;
        let srow = &src[sy * src_w..(sy + 1) * src_w];
        let drow = &mut dst[dy * STREAM_W..(dy + 1) * STREAM_W];
        for (dx, out) in drow.iter_mut().enumerate() {
            let sx = (dx * src_w) / STREAM_W;
            *out = srow[sx];
        }
    }
}

/// Fast zero-alloc luma extraction + downscale of a packed `UYVY` (`[U, Y0, V, Y1]`) camera
/// buffer (e.g. ESP32-P4 live `1280x720` OV5647) directly into `80x60` grayscale `R8`.
pub fn downsample_uyvy_to_80x60(
    uyvy: &[u8],
    src_w: usize,
    src_h: usize,
    dst: &mut [u8; STREAM_BYTES],
) {
    let stride = src_w * 2;
    if src_w == 0 || src_h == 0 || uyvy.len() < stride * src_h {
        dst.fill(0);
        return;
    }
    for dy in 0..STREAM_H {
        let sy = (dy * src_h) / STREAM_H;
        let srow = &uyvy[sy * stride..(sy + 1) * stride];
        let drow = &mut dst[dy * STREAM_W..(dy + 1) * STREAM_W];
        for (dx, out) in drow.iter_mut().enumerate() {
            let sx = (dx * src_w) / STREAM_W;
            *out = srow[sx * 2 + 1];
        }
    }
}

/// Result of running [`execute_graph_r8`] over two zero-alloc ping-pong `R8` buffers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GraphExecResult {
    /// Number of pixel filter stages executed (0 means `out` is a straight copy of `src`).
    pub ops_run: usize,
    /// Feature count returned by the last pixel filter stage (edges / fg% / components / corners).
    pub features: usize,
}

/// Executes all pixel-processing stages of `graph` in exact order (`src -> ping-pong -> out`),
/// writing the final output image into `out` with **zero heap allocation**.
/// `scratch` must be at least `w * h` bytes (used when `>= 2` pixel stages are chained).
pub fn execute_graph_r8(
    graph: &PipelineGraph,
    src: &[u8],
    out: &mut [u8],
    scratch: &mut [u8],
    w: usize,
    h: usize,
) -> GraphExecResult {
    let n = w * h;
    if w < 4 || h < 4 || src.len() < n || out.len() < n || scratch.len() < n {
        return GraphExecResult {
            ops_run: 0,
            features: 0,
        };
    }

    let mut op_count = 0usize;
    for s in graph.active_stages() {
        if s.kind.is_pixel_op() {
            op_count += 1;
        }
    }
    if op_count == 0 {
        out[..n].copy_from_slice(&src[..n]);
        return GraphExecResult {
            ops_run: 0,
            features: 0,
        };
    }

    // Choose initial target so the FINAL op always lands directly in `out` with zero extra copy!
    let mut dst_is_out = (op_count & 1) == 1;
    let mut is_first = true;
    let mut features = 0usize;

    for s in graph.active_stages() {
        if !s.kind.is_pixel_op() {
            continue;
        }
        features = if is_first {
            is_first = false;
            if dst_is_out {
                run_stage_op(s, src, out, w, h)
            } else {
                run_stage_op(s, src, scratch, w, h)
            }
        } else if dst_is_out {
            run_stage_op(s, scratch, out, w, h)
        } else {
            run_stage_op(s, out, scratch, w, h)
        };
        dst_is_out = !dst_is_out;
    }

    GraphExecResult {
        ops_run: op_count,
        features,
    }
}

fn run_stage_op(stage: &GraphStage, src: &[u8], dst: &mut [u8], w: usize, h: usize) -> usize {
    match stage.kind {
        StageKind::Blur => apply_blur_r8(src, dst, w, h),
        StageKind::Threshold => apply_threshold_r8(src, dst, w, h, stage.threshold),
        StageKind::Sobel => apply_sobel_r8(src, dst, w, h, stage.threshold),
        StageKind::Otsu => apply_otsu_r8(src, dst, w, h, stage.threshold),
        StageKind::Ccl => apply_ccl_r8(src, dst, w, h, stage.threshold),
        StageKind::Fast => apply_fast9_r8(src, dst, w, h, stage.threshold),
        StageKind::Source | StageKind::AprilTag | StageKind::Sink => 0,
    }
}

/// Applies one single CV mode onto a grayscale `R8` buffer (`src -> dst`).
pub fn apply_cv_mode_r8(
    src: &[u8],
    dst: &mut [u8],
    w: usize,
    h: usize,
    mode: VisionMode,
    threshold: u8,
) -> usize {
    let n = w * h;
    if w < 4 || h < 4 || src.len() < n || dst.len() < n {
        return 0;
    }
    match mode {
        VisionMode::Tag => {
            dst[..n].copy_from_slice(&src[..n]);
            0
        }
        VisionMode::Sobel => apply_sobel_r8(src, dst, w, h, threshold),
        VisionMode::Otsu => apply_otsu_r8(src, dst, w, h, threshold),
        VisionMode::Ccl => apply_ccl_r8(src, dst, w, h, threshold),
        VisionMode::Fast => apply_fast9_r8(src, dst, w, h, threshold),
    }
}

/// Fast zero-alloc 3x3 integer Gaussian blur (`[1 2 1; 2 4 2; 1 2 1] >> 4`).
fn apply_blur_r8(src: &[u8], dst: &mut [u8], w: usize, h: usize) -> usize {
    dst[..w].copy_from_slice(&src[..w]);
    dst[(h - 1) * w..h * w].copy_from_slice(&src[(h - 1) * w..h * w]);
    for y in 1..h - 1 {
        let r0 = &src[(y - 1) * w..y * w];
        let r1 = &src[y * w..(y + 1) * w];
        let r2 = &src[(y + 1) * w..(y + 2) * w];
        let out = &mut dst[y * w..(y + 1) * w];
        out[0] = r1[0];
        out[w - 1] = r1[w - 1];
        for x in 1..w - 1 {
            let acc = u32::from(r0[x - 1])
                + 2 * u32::from(r0[x])
                + u32::from(r0[x + 1])
                + 2 * u32::from(r1[x - 1])
                + 4 * u32::from(r1[x])
                + 2 * u32::from(r1[x + 1])
                + u32::from(r2[x - 1])
                + 2 * u32::from(r2[x])
                + u32::from(r2[x + 1]);
            out[x] = ((acc + 8) >> 4) as u8;
        }
    }
    0
}

fn apply_threshold_r8(src: &[u8], dst: &mut [u8], w: usize, h: usize, threshold: u8) -> usize {
    let n = w * h;
    let mut fg = 0usize;
    for (out, &p) in dst[..n].iter_mut().zip(&src[..n]) {
        if p >= threshold {
            *out = 248;
            fg += 1;
        } else {
            *out = 8;
        }
    }
    (fg * 100) / n.max(1)
}

fn apply_sobel_r8(src: &[u8], dst: &mut [u8], w: usize, h: usize, threshold: u8) -> usize {
    dst[..w].fill(0);
    dst[(h - 1) * w..h * w].fill(0);
    let gate = i32::from(threshold) / 2;
    let mut strong = 0usize;
    for y in 1..h - 1 {
        let r0 = &src[(y - 1) * w..y * w];
        let r1 = &src[y * w..(y + 1) * w];
        let r2 = &src[(y + 1) * w..(y + 2) * w];
        let out = &mut dst[y * w..(y + 1) * w];
        out[0] = 0;
        out[w - 1] = 0;
        for x in 1..w - 1 {
            let gx = -i32::from(r0[x - 1]) + i32::from(r0[x + 1]) - 2 * i32::from(r1[x - 1])
                + 2 * i32::from(r1[x + 1])
                - i32::from(r2[x - 1])
                + i32::from(r2[x + 1]);
            let gy = -i32::from(r0[x - 1]) - 2 * i32::from(r0[x]) - i32::from(r0[x + 1])
                + i32::from(r2[x - 1])
                + 2 * i32::from(r2[x])
                + i32::from(r2[x + 1]);
            let mag = (gx.abs() + gy.abs()) >> 2;
            if mag >= gate {
                out[x] = mag.min(255) as u8;
                strong += 1;
            } else {
                out[x] = (mag >> 2) as u8;
            }
        }
    }
    strong / 32
}

fn apply_otsu_r8(src: &[u8], dst: &mut [u8], w: usize, h: usize, threshold: u8) -> usize {
    let n = w * h;
    let mut hist = [0u32; 256];
    for &p in &src[..n] {
        hist[usize::from(p)] += 1;
    }
    let total = n as u64;
    let mut sum_all = 0u64;
    for (i, &c) in hist.iter().enumerate() {
        sum_all += (i as u64) * u64::from(c);
    }
    let mut w_bg = 0u64;
    let mut sum_bg = 0u64;
    let mut best_t = 128u8;
    let mut best_score = 0u128;
    for (t, &c) in hist.iter().enumerate() {
        w_bg += u64::from(c);
        if w_bg == 0 {
            continue;
        }
        let w_fg = total - w_bg;
        if w_fg == 0 {
            break;
        }
        sum_bg += (t as u64) * u64::from(c);
        let lhs = u128::from(sum_bg) * u128::from(w_fg);
        let rhs = u128::from(sum_all - sum_bg) * u128::from(w_bg);
        let diff = lhs.abs_diff(rhs);
        let denom = u128::from(w_bg) * u128::from(w_fg);
        let score = (diff / denom.max(1)).saturating_mul(diff);
        if score > best_score {
            best_score = score;
            best_t = t as u8;
        }
    }
    let bias = i32::from(threshold) - 128;
    let effective_t = (i32::from(best_t) + bias).clamp(1, 254) as u8;
    let mut fg_count = 0usize;
    for (out, &p) in dst[..n].iter_mut().zip(&src[..n]) {
        if p >= effective_t {
            *out = 248;
            fg_count += 1;
        } else {
            *out = 8;
        }
    }
    (fg_count * 100) / n.max(1)
}

fn apply_ccl_r8(src: &[u8], dst: &mut [u8], w: usize, h: usize, threshold: u8) -> usize {
    const MAX_LABELS: usize = 128;
    let mut parent = [0u8; MAX_LABELS];
    let mut area = [0u16; MAX_LABELS];
    for (i, p) in parent.iter_mut().enumerate() {
        *p = i as u8;
    }

    #[inline]
    fn find(parent: &mut [u8; MAX_LABELS], mut x: u8) -> u8 {
        while parent[usize::from(x)] != x {
            let px = parent[usize::from(x)];
            parent[usize::from(x)] = parent[usize::from(px)];
            x = px;
        }
        x
    }

    #[inline]
    fn union(parent: &mut [u8; MAX_LABELS], a: u8, b: u8) -> u8 {
        let ra = find(parent, a);
        let rb = find(parent, b);
        if ra == rb {
            return ra;
        }
        let (lo, hi) = if ra < rb { (ra, rb) } else { (rb, ra) };
        parent[usize::from(hi)] = lo;
        lo
    }

    // Auto-select polarity: if the majority of pixels are dark (e.g. after `sobel`), label
    // bright foreground (`>= threshold / 2`); otherwise label dark objects (`< threshold`).
    let n = w * h;
    let mut dark_cnt = 0usize;
    for &p in &src[..n] {
        if p < threshold {
            dark_cnt += 1;
        }
    }
    let label_bright = dark_cnt > (n * 3) / 4;
    let bright_gate = (threshold / 2).max(24);

    let mut next_label: u8 = 1;
    for y in 0..h {
        let row_off = y * w;
        for x in 0..w {
            let px = src[row_off + x];
            let fg = if label_bright {
                px >= bright_gate
            } else {
                px < threshold
            };
            if !fg {
                dst[row_off + x] = 0;
                continue;
            }
            let left = if x > 0 { dst[row_off + x - 1] } else { 0 };
            let up = if y > 0 { dst[row_off - w + x] } else { 0 };
            let lbl = match (left, up) {
                (0, 0) => {
                    if (next_label as usize) < MAX_LABELS {
                        let l = next_label;
                        next_label += 1;
                        l
                    } else {
                        (MAX_LABELS - 1) as u8
                    }
                }
                (l, 0) | (0, l) => l,
                (l, u) => union(&mut parent, l, u),
            };
            dst[row_off + x] = lbl;
        }
    }

    let mut root_map = [0u8; MAX_LABELS];
    for (i, slot) in root_map
        .iter_mut()
        .enumerate()
        .take(next_label as usize)
        .skip(1)
    {
        *slot = find(&mut parent, i as u8);
    }
    for p in &mut dst[..n] {
        let l = *p;
        if l != 0 {
            let r = root_map[usize::from(l)];
            *p = r;
            area[usize::from(r)] = area[usize::from(r)].saturating_add(1);
        }
    }

    let mut comp_count = 0usize;
    let mut shade_map = [20u8; MAX_LABELS];
    for i in 1..(next_label as usize) {
        if area[i] >= 8 {
            comp_count += 1;
            shade_map[i] = 96u8.wrapping_add(((comp_count * 47) % 152) as u8);
        }
    }

    for p in &mut dst[..n] {
        let l = *p;
        *p = if l == 0 {
            16
        } else {
            shade_map[usize::from(l)]
        };
    }
    comp_count
}

fn apply_fast9_r8(src: &[u8], dst: &mut [u8], w: usize, h: usize, threshold: u8) -> usize {
    const RING: [(isize, isize); 16] = [
        (0, -3),
        (1, -3),
        (2, -2),
        (3, -1),
        (3, 0),
        (3, 1),
        (2, 2),
        (1, 3),
        (0, 3),
        (-1, 3),
        (-2, 2),
        (-3, 1),
        (-3, 0),
        (-3, -1),
        (-2, -2),
        (-1, -3),
    ];
    let n = w * h;
    for (out, &p) in dst[..n].iter_mut().zip(&src[..n]) {
        *out = p >> 1;
    }
    let thresh = i32::from(threshold.clamp(16, 200)) / 3;
    let mut corners = 0usize;
    let wi = w as isize;
    for y in 3..h - 3 {
        let base = y * w;
        for x in 3..w - 3 {
            let c = i32::from(src[base + x]);
            let hi = c + thresh;
            let lo = c - thresh;
            let c0 = i32::from(src[(y - 3) * w + x]);
            let c4 = i32::from(src[base + x + 3]);
            let c8 = i32::from(src[(y + 3) * w + x]);
            let c12 = i32::from(src[base + x - 3]);
            let nb = usize::from(c0 > hi)
                + usize::from(c4 > hi)
                + usize::from(c8 > hi)
                + usize::from(c12 > hi);
            let nd = usize::from(c0 < lo)
                + usize::from(c4 < lo)
                + usize::from(c8 < lo)
                + usize::from(c12 < lo);
            if nb < 2 && nd < 2 {
                continue;
            }
            let mut bright_run = 0u8;
            let mut dark_run = 0u8;
            let mut is_corner = false;
            for step in 0..24 {
                let (dx, dy) = RING[step & 15];
                let idx = ((y as isize + dy) * wi + (x as isize + dx)) as usize;
                let v = i32::from(src[idx]);
                if v > hi {
                    bright_run += 1;
                    dark_run = 0;
                } else if v < lo {
                    dark_run += 1;
                    bright_run = 0;
                } else {
                    bright_run = 0;
                    dark_run = 0;
                }
                if bright_run >= 9 || dark_run >= 9 {
                    is_corner = true;
                    break;
                }
            }
            if is_corner {
                corners += 1;
                dst[base + x] = 255;
                dst[base + x - 1] = 255;
                dst[base + x + 1] = 255;
                dst[(y - 1) * w + x] = 255;
                dst[(y + 1) * w + x] = 255;
            }
        }
    }
    corners
}

const B64_TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// Streams `[FRAME] w=80 h=60 fmt=r8 b64=<6400 chars>\n` using 40-byte ASCII chunks (`< 64 B`
/// USB-Serial-JTAG hardware FIFO packet size!) and ZERO heap.
pub fn emit_frame_r8_b64<F: FnMut(&str)>(frame: &[u8; STREAM_BYTES], mut write_str: F) {
    write_str("[FRAME] w=80 h=60 fmt=r8 b64=");
    let mut chunk_b64 = [0u8; 40];
    let mut i = 0usize;
    while i < STREAM_BYTES {
        let mut o = 0usize;
        let end = (i + 30).min(STREAM_BYTES);
        while i + 3 <= end {
            let b0 = u32::from(frame[i]);
            let b1 = u32::from(frame[i + 1]);
            let b2 = u32::from(frame[i + 2]);
            let triple = (b0 << 16) | (b1 << 8) | b2;
            chunk_b64[o] = B64_TABLE[((triple >> 18) & 0x3F) as usize];
            chunk_b64[o + 1] = B64_TABLE[((triple >> 12) & 0x3F) as usize];
            chunk_b64[o + 2] = B64_TABLE[((triple >> 6) & 0x3F) as usize];
            chunk_b64[o + 3] = B64_TABLE[(triple & 0x3F) as usize];
            i += 3;
            o += 4;
        }
        let s = unsafe { core::str::from_utf8_unchecked(&chunk_b64[..o]) };
        write_str(s);
    }
    write_str("\n");
}

#[cfg(test)]
mod tests {
    extern crate std;
    use std::string::String;

    use super::*;

    #[test]
    fn parses_cfg_set_snap_and_stream_commands() {
        let mut proto = NodeProto::new("esp32-c5-147", "virtual", 4, 5);
        let mut act = NodeActions::default();

        for &b in b"GET CFG\r\n" {
            proto.push_rx_byte(b, &mut act);
        }
        assert!(act.emit_cfg);
        assert!(!proto.should_emit_frame(1_000));

        act = NodeActions::default();
        for &b in b"SET family=36h11 mode=sobel threshold=96 led=255,64,0 fps_cap=30\n" {
            proto.push_rx_byte(b, &mut act);
        }
        assert!(act.emit_cfg);
        assert!(act.family_changed);
        assert!(act.mode_changed);
        assert!(act.led_changed);
        assert_eq!(proto.cfg.family, TagFamily::April36h11);
        assert_eq!(proto.cfg.mode, VisionMode::Sobel);
        assert_eq!(proto.cfg.threshold, 96);
        assert_eq!(proto.cfg.led, [255, 64, 0]);
        assert!(proto.cfg.led_override);
        assert_eq!(proto.cfg.fps_cap, 30);

        let cfg_str = alloc::format!("{}", proto.cfg);
        assert_eq!(
            cfg_str,
            "[CFG] {\"board\":\"esp32-c5-147\",\"camera\":\"virtual\",\"family\":\"36h11\",\"mode\":\"sobel\",\"threshold\":96,\"decimate\":2,\"led\":[255,64,0],\"fps_cap\":30}"
        );

        for &b in b"SNAP\n" {
            proto.push_rx_byte(b, &mut act);
        }
        assert!(proto.should_emit_frame(1_000_000));
        assert!(!proto.should_emit_frame(1_000_001));

        for &b in b"STREAM ON\n" {
            proto.push_rx_byte(b, &mut act);
        }
        assert!(proto.should_emit_frame(2_000_000));
        assert!(!proto.should_emit_frame(2_100_000));
        assert!(proto.should_emit_frame(2_250_000));

        for &b in b"STREAM OFF\n" {
            proto.push_rx_byte(b, &mut act);
        }
        assert!(!proto.should_emit_frame(9_000_000));
    }

    #[test]
    fn get_and_set_graph_roundtrip_and_multistage_exec() {
        let mut proto = NodeProto::new("esp32-p4", "ov5647", 1, 2);
        let mut act = NodeActions::default();

        for &b in b"GET GRAPH\n" {
            proto.push_rx_byte(b, &mut act);
        }
        assert!(act.emit_graph);
        assert_eq!(
            alloc::format!("{}", proto.graph_json()),
            "[GRAPH] {\"nodes\":[{\"id\":\"cam\",\"kind\":\"source\",\"params\":{\"fps_cap\":0}},{\"id\":\"det\",\"kind\":\"apriltag\",\"params\":{\"family\":\"16h5\",\"decimate\":2}},{\"id\":\"out\",\"kind\":\"sink\",\"params\":{\"led\":[0,180,220]}}],\"edges\":[[\"cam\",\"det\"],[\"det\",\"out\"]]}"
        );

        // Chained Sobel -> CCL graph
        act = NodeActions::default();
        for &b in b"SET GRAPH cam->sobel(thr=96)->ccl->out\n" {
            proto.push_rx_byte(b, &mut act);
        }
        assert!(act.emit_graph);
        assert!(act.emit_cfg);
        assert!(act.mode_changed);
        assert_eq!(proto.graph.len, 4);
        assert!(proto.graph.has_pixel_ops());
        assert!(!proto.graph.has_apriltag());
        assert_eq!(proto.cfg.threshold, 96);
        assert_eq!(
            alloc::format!("{}", proto.graph_json()),
            "[GRAPH] {\"nodes\":[{\"id\":\"cam\",\"kind\":\"source\",\"params\":{\"fps_cap\":0}},{\"id\":\"sobel\",\"kind\":\"sobel\",\"params\":{\"thr\":96}},{\"id\":\"ccl\",\"kind\":\"ccl\",\"params\":{\"thr\":128}},{\"id\":\"out\",\"kind\":\"sink\",\"params\":{\"led\":[0,180,220]}}],\"edges\":[[\"cam\",\"sobel\"],[\"sobel\",\"ccl\"],[\"ccl\",\"out\"]]}"
        );

        // Execute Sobel -> CCL on a synthetic two-square frame
        let mut frame = [220u8; STREAM_BYTES];
        for y in 12..28 {
            for x in 10..26 {
                frame[y * STREAM_W + x] = 16;
            }
            for x in 46..62 {
                frame[y * STREAM_W + x] = 16;
            }
        }
        let mut out = [0u8; STREAM_BYTES];
        let mut scratch = [0u8; STREAM_BYTES];
        let res = execute_graph_r8(
            &proto.graph,
            &frame,
            &mut out,
            &mut scratch,
            STREAM_W,
            STREAM_H,
        );
        assert_eq!(res.ops_run, 2);
        assert!(res.features >= 2);

        // Chained Blur -> Otsu -> AprilTag(36h11, decimate=2) -> Out
        act = NodeActions::default();
        for &b in b"SET GRAPH cam->blur->otsu->apriltag(family=36h11,decimate=2)->out\n" {
            proto.push_rx_byte(b, &mut act);
        }
        assert!(act.emit_graph);
        assert!(act.emit_cfg);
        assert!(act.family_changed);
        assert_eq!(proto.graph.len, 5);
        assert!(proto.graph.has_pixel_ops());
        assert!(proto.graph.has_apriltag());
        assert_eq!(proto.cfg.family, TagFamily::April36h11);
        let res2 = execute_graph_r8(
            &proto.graph,
            &frame,
            &mut out,
            &mut scratch,
            STREAM_W,
            STREAM_H,
        );
        assert_eq!(res2.ops_run, 2);

        // FAST(thr=40)
        act = NodeActions::default();
        for &b in b"SET GRAPH cam->fast(thr=40)->out(led=255,64,0)\n" {
            proto.push_rx_byte(b, &mut act);
        }
        assert!(act.emit_graph);
        assert!(act.emit_cfg);
        assert!(act.led_changed);
        assert_eq!(proto.cfg.led, [255, 64, 0]);
        assert_eq!(proto.cfg.threshold, 40);
        let res3 = execute_graph_r8(
            &proto.graph,
            &frame,
            &mut out,
            &mut scratch,
            STREAM_W,
            STREAM_H,
        );
        assert_eq!(res3.ops_run, 1);
        assert!(res3.features >= 8);
    }

    #[test]
    fn base64_frame_and_cv_modes_work() {
        let mut frame = [220u8; STREAM_BYTES];
        for y in 12..28 {
            for x in 10..26 {
                frame[y * STREAM_W + x] = 16;
            }
            for x in 46..62 {
                frame[y * STREAM_W + x] = 16;
            }
        }
        let mut out = [0u8; STREAM_BYTES];
        assert!(apply_cv_mode_r8(&frame, &mut out, STREAM_W, STREAM_H, VisionMode::Sobel, 128) > 0);
        assert!(apply_cv_mode_r8(&frame, &mut out, STREAM_W, STREAM_H, VisionMode::Otsu, 128) > 0);
        assert_eq!(
            apply_cv_mode_r8(&frame, &mut out, STREAM_W, STREAM_H, VisionMode::Ccl, 128),
            2
        );
        assert!(apply_cv_mode_r8(&frame, &mut out, STREAM_W, STREAM_H, VisionMode::Fast, 128) >= 8);

        let mut wire = String::new();
        emit_frame_r8_b64(&frame, |s| wire.push_str(s));
        assert!(wire.starts_with("[FRAME] w=80 h=60 fmt=r8 b64="));
        assert!(wire.ends_with('\n'));
        let b64 = wire
            .strip_prefix("[FRAME] w=80 h=60 fmt=r8 b64=")
            .unwrap()
            .trim_end();
        assert_eq!(b64.len(), (STREAM_BYTES / 3) * 4);
    }
}
