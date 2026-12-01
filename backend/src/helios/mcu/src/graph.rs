//! Zero-allocation `#![no_std]` dynamic vision graph store, catalog, templates,
//! DAG validator/topological planner, and runtime `ActiveGraphPlan` compiler for `helios-mcu`.
//!
//! Speaks the exact `helios.node-catalog` (`GET /v1/catalog`), `daedalus.graph`
//! (`GET/POST/PUT/PATCH/DELETE /v1/pipelines`), and `helios.engine.plan.v1`
//! (`GET /v1/pipelines/{id}/plan`) JSON wire schemas expected by the HeliOS Svelte 5 UI,
//! with zero heap allocation, zero `core::fmt`, and zero floating-point codegen.

use crate::json::{BufWriter, FixedStr};

/// Maximum nodes in one bare-metal MCU pipeline graph.
pub const MAX_GRAPH_NODES: usize = 8;
/// Maximum directed edges in one bare-metal MCU pipeline graph.
pub const MAX_GRAPH_EDGES: usize = 12;
/// Maximum stored pipelines per MCU node.
pub const MAX_PIPELINES: usize = 4;
/// Maximum revision history entries kept per pipeline for `POST /rollback`.
pub const MAX_REVISIONS: usize = 4;

/// Search mode exposed on `PipelineSpec.search_mode` (`"tracked"` | `"full"`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SearchMode {
    #[default]
    Tracked,
    Full,
}

impl SearchMode {
    #[inline]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Tracked => "tracked",
            Self::Full => "full",
        }
    }
}

/// Primary bare-metal vision workload compiled from the active DAG.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum VisionWorkload {
    Passthrough,
    #[default]
    AprilTag,
    Aruco,
    ColorBlobs,
    SobelEdges,
}

impl VisionWorkload {
    #[inline]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Passthrough => "passthrough",
            Self::AprilTag => "apriltag",
            Self::Aruco => "aruco",
            Self::ColorBlobs => "color_blobs",
            Self::SobelEdges => "sobel_edges",
        }
    }
}

/// Built-in node kinds executable by bare-metal MCU firmware.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum McuNodeKind {
    #[default]
    HostBridge,
    AprilTagTracked,
    ArucoTracked,
    PoseSolveTag,
    ColorMaskBlobs,
    SobelEdges,
    OverlayArCube3d,
    OverlayTagHud,
}

impl McuNodeKind {
    pub fn from_id(id: &str) -> Option<Self> {
        match id {
            "io.host_bridge" | "host" | "camera.source" => Some(Self::HostBridge),
            "eidos:detectors.apriltag_tracked" | "eidos:apriltag.detect" => Some(Self::AprilTagTracked),
            "eidos:detectors.aruco_tracked" | "eidos:aruco.detect" => Some(Self::ArucoTracked),
            "eidos:pose.solve_tag" | "eidos:pose.ippe" => Some(Self::PoseSolveTag),
            "styx:color.mask_blobs" | "styx:color.blobs" => Some(Self::ColorMaskBlobs),
            "styx:filter.sobel_edges" | "styx:filter.edges" => Some(Self::SobelEdges),
            "styx:overlay.ar_cube_3d" => Some(Self::OverlayArCube3d),
            "styx:overlay.tag_hud" => Some(Self::OverlayTagHud),
            _ => None,
        }
    }

    #[inline]
    pub const fn id(self) -> &'static str {
        match self {
            Self::HostBridge => "io.host_bridge",
            Self::AprilTagTracked => "eidos:detectors.apriltag_tracked",
            Self::ArucoTracked => "eidos:detectors.aruco_tracked",
            Self::PoseSolveTag => "eidos:pose.solve_tag",
            Self::ColorMaskBlobs => "styx:color.mask_blobs",
            Self::SobelEdges => "styx:filter.sobel_edges",
            Self::OverlayArCube3d => "styx:overlay.ar_cube_3d",
            Self::OverlayTagHud => "styx:overlay.tag_hud",
        }
    }

    #[inline]
    pub const fn default_label(self) -> &'static str {
        match self {
            Self::HostBridge => "host",
            Self::AprilTagTracked => "apriltag",
            Self::ArucoTracked => "aruco",
            Self::PoseSolveTag => "pose_6dof",
            Self::ColorMaskBlobs => "color_blobs",
            Self::SobelEdges => "sobel_edges",
            Self::OverlayArCube3d => "ar_cube_3d",
            Self::OverlayTagHud => "tag_hud",
        }
    }

    #[inline]
    pub const fn inputs(self) -> &'static [&'static str] {
        match self {
            Self::HostBridge => &["detections", "poses", "frame"],
            Self::AprilTagTracked => &["frame"],
            Self::ArucoTracked => &["frame"],
            Self::PoseSolveTag => &["detections"],
            Self::ColorMaskBlobs => &["frame"],
            Self::SobelEdges => &["frame"],
            Self::OverlayArCube3d => &["frame", "detections", "poses"],
            Self::OverlayTagHud => &["frame", "detections"],
        }
    }

    #[inline]
    pub const fn outputs(self) -> &'static [&'static str] {
        match self {
            Self::HostBridge => &["frame"],
            Self::AprilTagTracked => &["detections"],
            Self::ArucoTracked => &["detections"],
            Self::PoseSolveTag => &["poses"],
            Self::ColorMaskBlobs => &["detections"],
            Self::SobelEdges => &["frame"],
            Self::OverlayArCube3d => &["frame"],
            Self::OverlayTagHud => &["frame"],
        }
    }
}

/// One node instance inside a `#![no_std]` `McuGraph`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct McuGraphNode {
    pub kind: McuNodeKind,
    pub label: FixedStr<24>,
    pub dictionary: FixedStr<24>,
    pub tag_size_mm: u16,
    pub full_search_every: u16,
    pub edge_thresh: u8,
    pub hue_min: u8,
    pub hue_max: u8,
    pub sat_min: u8,
    pub overlay_enabled: bool,
}

impl Default for McuGraphNode {
    fn default() -> Self {
        Self::new(McuNodeKind::HostBridge)
    }
}

impl McuGraphNode {
    pub fn new(kind: McuNodeKind) -> Self {
        let dict = match kind {
            McuNodeKind::ArucoTracked => FixedStr::from_str_trunc("aruco_4x4_50"),
            _ => FixedStr::from_str_trunc("apriltag_16h5"),
        };
        Self {
            kind,
            label: FixedStr::from_str_trunc(kind.default_label()),
            dictionary: dict,
            tag_size_mm: 100,
            full_search_every: 8,
            edge_thresh: 32,
            hue_min: 10,
            hue_max: 45,
            sat_min: 80,
            overlay_enabled: true,
        }
    }
}

/// One directed edge connecting `(from_node, from_port)` -> `(to_node, to_port)`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct McuGraphEdge {
    pub from_node: u8,
    pub from_port: FixedStr<16>,
    pub to_node: u8,
    pub to_port: FixedStr<16>,
}

impl McuGraphEdge {
    pub fn new(from_node: u8, from_port: &str, to_node: u8, to_port: &str) -> Self {
        Self { from_node, from_port: FixedStr::from_str_trunc(from_port), to_node, to_port: FixedStr::from_str_trunc(to_port) }
    }
}

/// Validation failure returned by `McuGraph::compile`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GraphValidationError {
    EmptyGraph,
    InvalidEdgeEndpoint,
    CycleDetected,
    UnknownNodeKind,
}

impl GraphValidationError {
    #[inline]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::EmptyGraph => "graph has no nodes",
            Self::InvalidEdgeEndpoint => "edge references out-of-range node index",
            Self::CycleDetected => "graph contains a directed cycle",
            Self::UnknownNodeKind => "unknown node id not in MCU catalog",
        }
    }
}

/// Fixed-capacity `#![no_std]` directed acyclic graph for a bare-metal MCU pipeline.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct McuGraph {
    pub nodes: [McuGraphNode; MAX_GRAPH_NODES],
    pub node_count: u8,
    pub edges: [McuGraphEdge; MAX_GRAPH_EDGES],
    pub edge_count: u8,
    pub search_mode: SearchMode,
    pub full_search_every: u16,
    pub pyramid: u8,
}

impl Default for McuGraph {
    fn default() -> Self {
        Self::template_apriltag_ar_3d("apriltag_16h5", 100)
    }
}

/// Compiled execution plan handed to the bare-metal MCU camera/vision loop whenever
/// a pipeline is created, edited, switched, started, stopped, or rolled back.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ActiveGraphPlan {
    pub revision: u32,
    pub enabled: bool,
    pub workload: VisionWorkload,
    pub search_mode: SearchMode,
    pub full_search_every: u16,
    pub solve_pose: bool,
    pub overlay_ar_cube: bool,
    pub overlay_hud: bool,
    pub tag_size_mm: u16,
    pub edge_thresh: u8,
    pub hue_min: u8,
    pub hue_max: u8,
    pub sat_min: u8,
    pub dictionary: FixedStr<24>,
    pub topo_order: [u8; MAX_GRAPH_NODES],
    pub topo_len: u8,
}

impl McuGraph {
    pub fn empty() -> Self {
        Self {
            nodes: [McuGraphNode::default(); MAX_GRAPH_NODES],
            node_count: 0,
            edges: [McuGraphEdge::default(); MAX_GRAPH_EDGES],
            edge_count: 0,
            search_mode: SearchMode::Tracked,
            full_search_every: 8,
            pyramid: 1,
        }
    }

    pub fn push_node(&mut self, node: McuGraphNode) -> Option<u8> {
        let idx = usize::from(self.node_count);
        if idx >= MAX_GRAPH_NODES {
            return None;
        }
        self.nodes[idx] = node;
        self.node_count += 1;
        Some(idx as u8)
    }

    pub fn push_edge(&mut self, edge: McuGraphEdge) -> bool {
        let idx = usize::from(self.edge_count);
        if idx >= MAX_GRAPH_EDGES {
            return false;
        }
        self.edges[idx] = edge;
        self.edge_count += 1;
        true
    }

    #[inline]
    pub fn nodes_slice(&self) -> &[McuGraphNode] {
        &self.nodes[..usize::from(self.node_count)]
    }

    #[inline]
    pub fn edges_slice(&self) -> &[McuGraphEdge] {
        &self.edges[..usize::from(self.edge_count)]
    }

    /// Template 1: AprilTag + 6-DOF IPPE Pose + 3D AR Wireframe Cubes.
    pub fn template_apriltag_ar_3d(dictionary: &str, tag_size_mm: u16) -> Self {
        let mut g = Self::empty();
        g.push_node(McuGraphNode::new(McuNodeKind::HostBridge));
        let mut det = McuGraphNode::new(McuNodeKind::AprilTagTracked);
        det.dictionary = FixedStr::from_str_trunc(dictionary);
        g.push_node(det);
        let mut pose = McuGraphNode::new(McuNodeKind::PoseSolveTag);
        pose.tag_size_mm = tag_size_mm.clamp(10, 5000);
        g.push_node(pose);
        g.push_node(McuGraphNode::new(McuNodeKind::OverlayArCube3d));
        g.push_edge(McuGraphEdge::new(0, "frame", 1, "frame"));
        g.push_edge(McuGraphEdge::new(1, "detections", 2, "detections"));
        g.push_edge(McuGraphEdge::new(1, "detections", 0, "detections"));
        g.push_edge(McuGraphEdge::new(2, "poses", 0, "poses"));
        g.push_edge(McuGraphEdge::new(0, "frame", 3, "frame"));
        g.push_edge(McuGraphEdge::new(2, "poses", 3, "poses"));
        g
    }

    /// Template 2: High-Speed AprilTag Tracked + 2D HUD (no 3D pose overhead).
    pub fn template_apriltag_fast(dictionary: &str) -> Self {
        let mut g = Self::empty();
        g.push_node(McuGraphNode::new(McuNodeKind::HostBridge));
        let mut det = McuGraphNode::new(McuNodeKind::AprilTagTracked);
        det.dictionary = FixedStr::from_str_trunc(dictionary);
        g.push_node(det);
        g.push_node(McuGraphNode::new(McuNodeKind::OverlayTagHud));
        g.push_edge(McuGraphEdge::new(0, "frame", 1, "frame"));
        g.push_edge(McuGraphEdge::new(1, "detections", 0, "detections"));
        g.push_edge(McuGraphEdge::new(0, "frame", 2, "frame"));
        g.push_edge(McuGraphEdge::new(1, "detections", 2, "detections"));
        g
    }

    /// Template 3: ArUco 4x4 + 6-DOF IPPE Pose + 3D AR Cubes.
    pub fn template_aruco_4x4(tag_size_mm: u16) -> Self {
        let mut g = Self::empty();
        g.push_node(McuGraphNode::new(McuNodeKind::HostBridge));
        let mut det = McuGraphNode::new(McuNodeKind::ArucoTracked);
        det.dictionary = FixedStr::from_str_trunc("aruco_4x4_50");
        g.push_node(det);
        let mut pose = McuGraphNode::new(McuNodeKind::PoseSolveTag);
        pose.tag_size_mm = tag_size_mm.clamp(10, 5000);
        g.push_node(pose);
        g.push_node(McuGraphNode::new(McuNodeKind::OverlayArCube3d));
        g.push_edge(McuGraphEdge::new(0, "frame", 1, "frame"));
        g.push_edge(McuGraphEdge::new(1, "detections", 2, "detections"));
        g.push_edge(McuGraphEdge::new(1, "detections", 0, "detections"));
        g.push_edge(McuGraphEdge::new(2, "poses", 0, "poses"));
        g.push_edge(McuGraphEdge::new(0, "frame", 3, "frame"));
        g.push_edge(McuGraphEdge::new(2, "poses", 3, "poses"));
        g
    }

    /// Template 4: Styx Color Mask Blob Tracker + 2D HUD.
    pub fn template_color_blobs() -> Self {
        let mut g = Self::empty();
        g.push_node(McuGraphNode::new(McuNodeKind::HostBridge));
        g.push_node(McuGraphNode::new(McuNodeKind::ColorMaskBlobs));
        g.push_node(McuGraphNode::new(McuNodeKind::OverlayTagHud));
        g.push_edge(McuGraphEdge::new(0, "frame", 1, "frame"));
        g.push_edge(McuGraphEdge::new(1, "detections", 0, "detections"));
        g.push_edge(McuGraphEdge::new(0, "frame", 2, "frame"));
        g.push_edge(McuGraphEdge::new(1, "detections", 2, "detections"));
        g
    }

    /// Template 5: Styx Sobel Edge Filter passthrough.
    pub fn template_sobel_edges() -> Self {
        let mut g = Self::empty();
        g.push_node(McuGraphNode::new(McuNodeKind::HostBridge));
        g.push_node(McuGraphNode::new(McuNodeKind::SobelEdges));
        g.push_edge(McuGraphEdge::new(0, "frame", 1, "frame"));
        g.push_edge(McuGraphEdge::new(1, "frame", 0, "frame"));
        g
    }

    /// Looks up a built-in template by ID.
    pub fn from_template_id(id: &str) -> Option<Self> {
        match id {
            "mcu-apriltag-ar-3d" | "apriltag-ar-3d" => Some(Self::template_apriltag_ar_3d("apriltag_16h5", 100)),
            "mcu-apriltag-fast" | "apriltag-fast" => Some(Self::template_apriltag_fast("apriltag_16h5")),
            "mcu-aruco-4x4" | "aruco-4x4" => Some(Self::template_aruco_4x4(100)),
            "mcu-color-blobs" | "color-blobs" => Some(Self::template_color_blobs()),
            "mcu-sobel-edges" | "sobel-edges" => Some(Self::template_sobel_edges()),
            _ => None,
        }
    }

    /// Validates DAG acyclicity (treating `io.host_bridge` output sink edges back to node 0 as
    /// terminal sinks, matching `daedalus.graph` host-bridge convention) and compiles a zero-alloc
    /// `ActiveGraphPlan` for the bare-metal MCU main loop.
    pub fn compile(&self, revision: u32, enabled: bool) -> Result<ActiveGraphPlan, GraphValidationError> {
        let n = usize::from(self.node_count);
        if n == 0 {
            return Err(GraphValidationError::EmptyGraph);
        }

        let mut indegree = [0u8; MAX_GRAPH_NODES];
        for e in self.edges_slice() {
            let u = usize::from(e.from_node);
            let v = usize::from(e.to_node);
            if u >= n || v >= n {
                return Err(GraphValidationError::InvalidEdgeEndpoint);
            }
            // Edges returning results into `io.host_bridge` are terminal sink writes, not cycles.
            if self.nodes[v].kind == McuNodeKind::HostBridge {
                continue;
            }
            if u == v {
                return Err(GraphValidationError::CycleDetected);
            }
            indegree[v] = indegree[v].saturating_add(1);
        }

        // Kahn topological sort using fixed stack array (zero allocation).
        let mut topo = [0u8; MAX_GRAPH_NODES];
        let mut topo_len = 0usize;
        let mut visited = [false; MAX_GRAPH_NODES];

        loop {
            let mut picked = None;
            for i in 0..n {
                if !visited[i] && indegree[i] == 0 {
                    picked = Some(i);
                    break;
                }
            }
            let Some(u) = picked else {
                break;
            };
            visited[u] = true;
            topo[topo_len] = u as u8;
            topo_len += 1;
            for e in self.edges_slice() {
                if usize::from(e.from_node) == u {
                    let v = usize::from(e.to_node);
                    if self.nodes[v].kind != McuNodeKind::HostBridge {
                        indegree[v] = indegree[v].saturating_sub(1);
                    }
                }
            }
        }

        if topo_len != n {
            return Err(GraphValidationError::CycleDetected);
        }

        let mut plan = ActiveGraphPlan {
            revision,
            enabled,
            workload: VisionWorkload::Passthrough,
            search_mode: self.search_mode,
            full_search_every: self.full_search_every.clamp(1, 240),
            solve_pose: false,
            overlay_ar_cube: false,
            overlay_hud: false,
            tag_size_mm: 100,
            edge_thresh: 32,
            hue_min: 10,
            hue_max: 45,
            sat_min: 80,
            dictionary: FixedStr::from_str_trunc("apriltag_16h5"),
            topo_order: topo,
            topo_len: topo_len as u8,
        };

        for &idx in &topo[..topo_len] {
            let node = &self.nodes[usize::from(idx)];
            match node.kind {
                McuNodeKind::HostBridge => {}
                McuNodeKind::AprilTagTracked => {
                    plan.workload = VisionWorkload::AprilTag;
                    if !node.dictionary.is_empty() {
                        plan.dictionary = node.dictionary;
                    }
                    if node.full_search_every > 0 {
                        plan.full_search_every = node.full_search_every.clamp(1, 240);
                    }
                }
                McuNodeKind::ArucoTracked => {
                    plan.workload = VisionWorkload::Aruco;
                    if !node.dictionary.is_empty() {
                        plan.dictionary = node.dictionary;
                    }
                    if node.full_search_every > 0 {
                        plan.full_search_every = node.full_search_every.clamp(1, 240);
                    }
                }
                McuNodeKind::PoseSolveTag => {
                    plan.solve_pose = true;
                    plan.tag_size_mm = node.tag_size_mm.clamp(10, 5000);
                }
                McuNodeKind::ColorMaskBlobs => {
                    plan.workload = VisionWorkload::ColorBlobs;
                    plan.hue_min = node.hue_min;
                    plan.hue_max = node.hue_max;
                    plan.sat_min = node.sat_min;
                }
                McuNodeKind::SobelEdges => {
                    if plan.workload == VisionWorkload::Passthrough {
                        plan.workload = VisionWorkload::SobelEdges;
                    }
                    plan.edge_thresh = node.edge_thresh;
                }
                McuNodeKind::OverlayArCube3d => {
                    plan.overlay_ar_cube = node.overlay_enabled;
                }
                McuNodeKind::OverlayTagHud => {
                    plan.overlay_hud = node.overlay_enabled;
                }
            }
        }

        Ok(plan)
    }

    /// Updates the dictionary on the primary tag-detector node (if any).
    pub fn set_dictionary(&mut self, dict: FixedStr<24>) {
        for i in 0..usize::from(self.node_count) {
            if matches!(self.nodes[i].kind, McuNodeKind::AprilTagTracked | McuNodeKind::ArucoTracked) {
                self.nodes[i].dictionary = dict;
            }
        }
    }

    /// Updates `tag_size_mm` on any pose-solver node.
    pub fn set_tag_size_mm(&mut self, mm: u16) {
        let clamped = mm.clamp(10, 5000);
        for i in 0..usize::from(self.node_count) {
            if self.nodes[i].kind == McuNodeKind::PoseSolveTag {
                self.nodes[i].tag_size_mm = clamped;
            }
        }
    }
}

/// One stored revision entry for `GET /v1/pipelines/{id}/revisions` & `POST /rollback`.
#[derive(Clone, Copy, Debug)]
pub struct PipelineRevision {
    pub revision: u32,
    pub graph: McuGraph,
}

/// One stored bare-metal MCU pipeline record inside `McuPipelineStore`.
#[derive(Clone, Copy, Debug)]
pub struct StoredPipeline {
    pub id: FixedStr<40>,
    pub name: FixedStr<40>,
    pub enabled: bool,
    pub revision: u32,
    pub camera_resource_id: FixedStr<48>,
    pub graph: McuGraph,
    pub graph_error: Option<GraphValidationError>,
    history: [Option<PipelineRevision>; MAX_REVISIONS],
    history_len: u8,
}

impl StoredPipeline {
    pub fn new(id: &str, name: &str, camera_resource_id: &str, graph: McuGraph, enabled: bool) -> Self {
        let mut p = Self {
            id: FixedStr::from_str_trunc(id),
            name: FixedStr::from_str_trunc(name),
            enabled,
            revision: 1,
            camera_resource_id: FixedStr::from_str_trunc(camera_resource_id),
            graph,
            graph_error: graph.compile(1, enabled).err(),
            history: [None; MAX_REVISIONS],
            history_len: 0,
        };
        p.push_revision(1, graph);
        p
    }

    fn push_revision(&mut self, rev: u32, graph: McuGraph) {
        let len = usize::from(self.history_len);
        if len < MAX_REVISIONS {
            self.history[len] = Some(PipelineRevision { revision: rev, graph });
            self.history_len += 1;
        } else {
            for i in 1..MAX_REVISIONS {
                self.history[i - 1] = self.history[i];
            }
            self.history[MAX_REVISIONS - 1] = Some(PipelineRevision { revision: rev, graph });
        }
    }

    /// Commits a new validated graph, incrementing `revision` and pushing rollback history.
    pub fn update_graph(&mut self, graph: McuGraph) -> Result<ActiveGraphPlan, GraphValidationError> {
        let next_rev = self.revision.saturating_add(1);
        let plan = graph.compile(next_rev, self.enabled)?;
        self.revision = next_rev;
        self.graph = graph;
        self.graph_error = None;
        self.push_revision(next_rev, graph);
        Ok(plan)
    }

    /// Rolls back to the previous revision in history, if one exists.
    pub fn rollback(&mut self) -> Option<ActiveGraphPlan> {
        let len = usize::from(self.history_len);
        if len < 2 {
            return None;
        }
        let prev = self.history[len - 2]?;
        self.history[len - 1] = None;
        self.history_len -= 1;
        self.revision = prev.revision;
        self.graph = prev.graph;
        self.graph_error = None;
        self.graph.compile(self.revision, self.enabled).ok()
    }

    #[inline]
    pub fn revisions(&self) -> &[Option<PipelineRevision>] {
        &self.history[..usize::from(self.history_len)]
    }
}

/// Fixed-capacity multi-pipeline registry held inside `McuEngine`.
#[derive(Clone, Copy, Debug)]
pub struct McuPipelineStore {
    slots: [Option<StoredPipeline>; MAX_PIPELINES],
    active_idx: usize,
}

impl McuPipelineStore {
    pub fn new_default(id: &str, name: &str, camera_id: &str, dictionary: &str, tag_size_mm: u16, enabled: bool) -> Self {
        let mut slots = [None; MAX_PIPELINES];
        let graph = McuGraph::template_apriltag_ar_3d(dictionary, tag_size_mm);
        slots[0] = Some(StoredPipeline::new(id, name, camera_id, graph, enabled));
        Self { slots, active_idx: 0 }
    }

    #[inline]
    pub fn active(&self) -> &StoredPipeline {
        self.slots[self.active_idx].as_ref().expect("active pipeline slot must exist")
    }

    #[inline]
    pub fn active_mut(&mut self) -> &mut StoredPipeline {
        self.slots[self.active_idx].as_mut().expect("active pipeline slot must exist")
    }

    pub fn iter(&self) -> impl Iterator<Item = &StoredPipeline> {
        self.slots.iter().filter_map(|s| s.as_ref())
    }

    pub fn find_index(&self, id: &str) -> Option<usize> {
        for (i, slot) in self.slots.iter().enumerate() {
            if let Some(p) = slot
                && p.id.as_str() == id
            {
                return Some(i);
            }
        }
        None
    }

    pub fn get(&self, id: &str) -> Option<&StoredPipeline> {
        self.find_index(id).and_then(|i| self.slots[i].as_ref())
    }

    pub fn get_mut(&mut self, id: &str) -> Option<&mut StoredPipeline> {
        self.find_index(id).and_then(|i| self.slots[i].as_mut())
    }

    /// Creates or replaces a pipeline slot, validating its DAG first. Makes it active if enabled.
    pub fn create(&mut self, id: &str, name: &str, camera_id: &str, graph: McuGraph, enabled: bool) -> Result<usize, &'static str> {
        if let Err(e) = graph.compile(1, enabled) {
            return Err(e.as_str());
        }
        if let Some(existing) = self.find_index(id) {
            self.slots[existing] = Some(StoredPipeline::new(id, name, camera_id, graph, enabled));
            if enabled {
                self.set_active(existing);
            }
            return Ok(existing);
        }
        for i in 0..MAX_PIPELINES {
            if self.slots[i].is_none() {
                self.slots[i] = Some(StoredPipeline::new(id, name, camera_id, graph, enabled));
                if enabled {
                    self.set_active(i);
                }
                return Ok(i);
            }
        }
        Err("pipeline store full (max 4 pipelines on MCU)")
    }

    pub fn set_active(&mut self, idx: usize) {
        if idx < MAX_PIPELINES && self.slots[idx].is_some() {
            self.active_idx = idx;
            for i in 0..MAX_PIPELINES {
                if let Some(p) = self.slots[i].as_mut() {
                    p.enabled = i == idx;
                }
            }
        }
    }

    /// Deletes a pipeline by ID (refuses deleting the last remaining pipeline).
    pub fn delete(&mut self, id: &str) -> Result<(), &'static str> {
        let count = self.slots.iter().filter(|s| s.is_some()).count();
        if count <= 1 {
            return Err("cannot delete the last remaining MCU pipeline");
        }
        let Some(idx) = self.find_index(id) else {
            return Err("pipeline not found");
        };
        self.slots[idx] = None;
        if self.active_idx == idx {
            for i in 0..MAX_PIPELINES {
                if self.slots[i].is_some() {
                    self.active_idx = i;
                    break;
                }
            }
        }
        Ok(())
    }
}

/// Serializes `GET /v1/catalog` (`helios.node-catalog` v1) strictly zero-alloc.
pub fn write_catalog_json(w: &mut BufWriter<'_>) {
    w.push_str(concat!(
        "{\"format\":\"helios.node-catalog\",\"schema_version\":1,",
        "\"plugins\":[{\"id\":\"eidos\",\"version\":\"mcu-1.0\"},{\"id\":\"styx\",\"version\":\"mcu-1.0\"}],",
        "\"nodes\":[",
        "{\"id\":\"io.host_bridge\",\"plugin\":\"helios\",\"label\":\"Camera / Host Bridge\",\"summary\":\"MCU capture input and live telemetry output bridge\",\"category\":\"io\",",
        "\"inputs\":[{\"name\":\"detections\",\"type_key\":\"eidos.detections\",\"optional\":true},{\"name\":\"poses\",\"type_key\":\"eidos.poses\",\"optional\":true},{\"name\":\"frame\",\"type_key\":\"styx.frame\",\"optional\":true}],",
        "\"outputs\":[{\"name\":\"frame\",\"type_key\":\"styx.frame\"}]},",
        "{\"id\":\"eidos:detectors.apriltag_tracked\",\"plugin\":\"eidos\",\"label\":\"AprilTag Detector\",\"summary\":\"Zero-alloc bare-metal AprilTag tracked/full detector\",\"category\":\"fiducials\",",
        "\"inputs\":[{\"name\":\"frame\",\"type_key\":\"styx.frame\"},{\"name\":\"dictionary\",\"type_key\":\"string\",\"default\":\"apriltag_16h5\",\"options\":[\"apriltag_16h5\",\"apriltag_36h11\",\"tag16h5\",\"tag36h11\"],\"label\":\"Dictionary\"},{\"name\":\"full_search_every\",\"type_key\":\"int\",\"default\":8,\"min\":1,\"max\":240,\"step\":1,\"label\":\"Full Search Every\",\"unit\":\"frames\"}],",
        "\"outputs\":[{\"name\":\"detections\",\"type_key\":\"eidos.detections\"}]},",
        "{\"id\":\"eidos:detectors.aruco_tracked\",\"plugin\":\"eidos\",\"label\":\"ArUco Detector\",\"summary\":\"Zero-alloc bare-metal ArUco tracked/full detector\",\"category\":\"fiducials\",",
        "\"inputs\":[{\"name\":\"frame\",\"type_key\":\"styx.frame\"},{\"name\":\"dictionary\",\"type_key\":\"string\",\"default\":\"aruco_4x4_50\",\"options\":[\"aruco_4x4_50\",\"aruco_5x5_50\",\"aruco_6x6_50\"],\"label\":\"Dictionary\"},{\"name\":\"full_search_every\",\"type_key\":\"int\",\"default\":8,\"min\":1,\"max\":240,\"step\":1,\"label\":\"Full Search Every\",\"unit\":\"frames\"}],",
        "\"outputs\":[{\"name\":\"detections\",\"type_key\":\"eidos.detections\"}]},",
        "{\"id\":\"eidos:pose.solve_tag\",\"plugin\":\"eidos\",\"label\":\"6-DOF IPPE Pose\",\"summary\":\"Pure-f32 IPPE square tag 6-DOF pose solver\",\"category\":\"pose\",",
        "\"inputs\":[{\"name\":\"detections\",\"type_key\":\"eidos.detections\"},{\"name\":\"tag_size_mm\",\"type_key\":\"int\",\"default\":100,\"min\":10,\"max\":5000,\"step\":5,\"label\":\"Tag Size\",\"unit\":\"mm\"}],",
        "\"outputs\":[{\"name\":\"poses\",\"type_key\":\"eidos.poses\"}]},",
        "{\"id\":\"styx:color.mask_blobs\",\"plugin\":\"styx\",\"label\":\"Color Mask Blobs\",\"summary\":\"Zero-alloc HSV/YCbCr color threshold and RLE blob tracker\",\"category\":\"mask\",",
        "\"inputs\":[{\"name\":\"frame\",\"type_key\":\"styx.frame\"},{\"name\":\"hue_min\",\"type_key\":\"int\",\"default\":10,\"min\":0,\"max\":255,\"step\":1,\"label\":\"Hue Low\"},{\"name\":\"hue_max\",\"type_key\":\"int\",\"default\":45,\"min\":0,\"max\":255,\"step\":1,\"label\":\"Hue High\"},{\"name\":\"sat_min\",\"type_key\":\"int\",\"default\":80,\"min\":0,\"max\":255,\"step\":1,\"label\":\"Sat Floor\"}],",
        "\"outputs\":[{\"name\":\"detections\",\"type_key\":\"eidos.detections\"}]},",
        "{\"id\":\"styx:filter.sobel_edges\",\"plugin\":\"styx\",\"label\":\"Sobel Edge Filter\",\"summary\":\"Pure-integer 3x3 Sobel gradient magnitude filter\",\"category\":\"filter\",",
        "\"inputs\":[{\"name\":\"frame\",\"type_key\":\"styx.frame\"},{\"name\":\"edge_thresh\",\"type_key\":\"int\",\"default\":32,\"min\":1,\"max\":255,\"step\":1,\"label\":\"Edge Threshold\"}],",
        "\"outputs\":[{\"name\":\"frame\",\"type_key\":\"styx.frame\"}]},",
        "{\"id\":\"styx:overlay.ar_cube_3d\",\"plugin\":\"styx\",\"label\":\"3D AR Cube Overlay\",\"summary\":\"Clipped 3D wireframe cube overlay on LCD/preview\",\"category\":\"overlay\",",
        "\"inputs\":[{\"name\":\"frame\",\"type_key\":\"styx.frame\"},{\"name\":\"detections\",\"type_key\":\"eidos.detections\",\"optional\":true},{\"name\":\"poses\",\"type_key\":\"eidos.poses\",\"optional\":true},{\"name\":\"enabled\",\"type_key\":\"bool\",\"default\":true,\"label\":\"Enabled\"}],",
        "\"outputs\":[{\"name\":\"frame\",\"type_key\":\"styx.frame\"}]},",
        "{\"id\":\"styx:overlay.tag_hud\",\"plugin\":\"styx\",\"label\":\"2D Tag HUD Overlay\",\"summary\":\"Zero-alloc 2D corner boxes and ID badges\",\"category\":\"overlay\",",
        "\"inputs\":[{\"name\":\"frame\",\"type_key\":\"styx.frame\"},{\"name\":\"detections\",\"type_key\":\"eidos.detections\"},{\"name\":\"enabled\",\"type_key\":\"bool\",\"default\":true,\"label\":\"Enabled\"}],",
        "\"outputs\":[{\"name\":\"frame\",\"type_key\":\"styx.frame\"}]}",
        "]}"
    ));
}

/// Serializes a `McuGraph` into a `daedalus.graph` v1 JSON document.
pub fn write_daedalus_graph_json(title: &str, graph: &McuGraph, w: &mut BufWriter<'_>) {
    w.push_str("{\"format\":\"daedalus.graph\",\"schema_version\":1,\"requires\":[{\"id\":\"eidos\"},{\"id\":\"styx\"}],\"metadata\":{\"title\":");
    w.push_json_str(title);
    w.push_str("},\"graph\":{\"nodes\":[");
    for (i, node) in graph.nodes_slice().iter().enumerate() {
        if i > 0 {
            w.push_byte(b',');
        }
        w.push_str("{\"id\":");
        w.push_json_str(node.kind.id());
        w.push_str(",\"bundle\":null,\"label\":");
        w.push_json_str(node.label.as_str());
        w.push_str(",\"inputs\":[");
        for (pi, port) in node.kind.inputs().iter().enumerate() {
            if pi > 0 {
                w.push_byte(b',');
            }
            w.push_json_str(port);
        }
        w.push_str("],\"outputs\":[");
        for (pi, port) in node.kind.outputs().iter().enumerate() {
            if pi > 0 {
                w.push_byte(b',');
            }
            w.push_json_str(port);
        }
        w.push_str("],\"compute\":\"CpuOnly\",\"const_inputs\":[");
        match node.kind {
            McuNodeKind::AprilTagTracked | McuNodeKind::ArucoTracked => {
                w.push_str("[\"dictionary\",{\"type\":\"String\",\"value\":");
                w.push_json_str(node.dictionary.as_str());
                w.push_str("}],[\"full_search_every\",{\"type\":\"Int\",\"value\":");
                w.push_u32(u32::from(node.full_search_every));
                w.push_str("}]");
            }
            McuNodeKind::PoseSolveTag => {
                w.push_str("[\"tag_size_mm\",{\"type\":\"Int\",\"value\":");
                w.push_u32(u32::from(node.tag_size_mm));
                w.push_str("}]");
            }
            McuNodeKind::ColorMaskBlobs => {
                w.push_str("[\"hue_min\",{\"type\":\"Int\",\"value\":");
                w.push_u32(u32::from(node.hue_min));
                w.push_str("}],[\"hue_max\",{\"type\":\"Int\",\"value\":");
                w.push_u32(u32::from(node.hue_max));
                w.push_str("}],[\"sat_min\",{\"type\":\"Int\",\"value\":");
                w.push_u32(u32::from(node.sat_min));
                w.push_str("}]");
            }
            McuNodeKind::SobelEdges => {
                w.push_str("[\"edge_thresh\",{\"type\":\"Int\",\"value\":");
                w.push_u32(u32::from(node.edge_thresh));
                w.push_str("}]");
            }
            McuNodeKind::OverlayArCube3d | McuNodeKind::OverlayTagHud => {
                w.push_str("[\"enabled\",{\"type\":\"Bool\",\"value\":");
                w.push_bool(node.overlay_enabled);
                w.push_str("}]");
            }
            McuNodeKind::HostBridge => {}
        }
        w.push_str("],\"metadata\":{}}");
    }
    w.push_str("],\"edges\":[");
    for (i, e) in graph.edges_slice().iter().enumerate() {
        if i > 0 {
            w.push_byte(b',');
        }
        w.push_str("{\"from\":{\"node\":");
        w.push_u32(u32::from(e.from_node));
        w.push_str(",\"port\":");
        w.push_json_str(e.from_port.as_str());
        w.push_str("},\"to\":{\"node\":");
        w.push_u32(u32::from(e.to_node));
        w.push_str(",\"port\":");
        w.push_json_str(e.to_port.as_str());
        w.push_str("}}");
    }
    w.push_str("]}}");
}

struct TemplateSpec<'a> {
    id: &'a str,
    family: &'a str,
    caps: &'a str,
    title: &'a str,
    summary: &'a str,
    dict: Option<&'a str>,
    graph: McuGraph,
}

/// Serializes `GET /v1/pipelines/templates` (deployable bare-metal MCU graph templates).
pub fn write_templates_json(w: &mut BufWriter<'_>) {
    w.push_byte(b'[');
    let specs = [
        TemplateSpec {
            id: "mcu-apriltag-ar-3d",
            family: "apriltag",
            caps: "[\"tags\",\"tag_pose\"]",
            title: "AprilTag + 3D AR Pose",
            summary: "Bare-metal AprilTag tracker with 6-DOF IPPE pose and 3D AR cubes",
            dict: Some("apriltag_16h5"),
            graph: McuGraph::template_apriltag_ar_3d("apriltag_16h5", 100),
        },
        TemplateSpec {
            id: "mcu-apriltag-fast",
            family: "apriltag",
            caps: "[\"tags\"]",
            title: "AprilTag Fast Tracker",
            summary: "High-FPS AprilTag tracking with 2D HUD only (no 3D pose)",
            dict: Some("apriltag_16h5"),
            graph: McuGraph::template_apriltag_fast("apriltag_16h5"),
        },
        TemplateSpec {
            id: "mcu-aruco-4x4",
            family: "aruco",
            caps: "[\"tags\",\"tag_pose\"]",
            title: "ArUco 4x4 + 3D Pose",
            summary: "Bare-metal ArUco 4x4_50 detector with 6-DOF IPPE pose",
            dict: Some("aruco_4x4_50"),
            graph: McuGraph::template_aruco_4x4(100),
        },
        TemplateSpec {
            id: "mcu-color-blobs",
            family: "features",
            caps: "[\"features\"]",
            title: "Color Mask Blobs",
            summary: "Zero-alloc Styx color threshold and RLE blob tracker",
            dict: None,
            graph: McuGraph::template_color_blobs(),
        },
    ];

    for (i, t) in specs.iter().enumerate() {
        if i > 0 {
            w.push_byte(b',');
        }
        w.push_str("{\"id\":");
        w.push_json_str(t.id);
        w.push_str(",\"family\":");
        w.push_json_str(t.family);
        w.push_str(",\"capabilities\":");
        w.push_str(t.caps);
        w.push_str(",\"title\":");
        w.push_json_str(t.title);
        w.push_str(",\"summary\":");
        w.push_json_str(t.summary);
        w.push_str(",\"dictionary\":");
        if let Some(d) = t.dict {
            w.push_json_str(d);
        } else {
            w.push_str("null");
        }
        w.push_str(",\"camera_input\":\"frame\",\"pyramid\":1,\"graph\":");
        write_daedalus_graph_json(t.title, &t.graph, w);
        w.push_byte(b'}');
    }
    w.push_byte(b']');
}

/// Serializes `GET /v1/pipelines/{id}/plan` (`helios.engine.plan.v1`).
pub fn write_pipeline_plan_json(p: &StoredPipeline, w: &mut BufWriter<'_>) {
    let plan = p.graph.compile(p.revision, p.enabled);
    w.push_str("{\"format\":\"helios.engine.plan.v1\",\"plan\":{\"nodes\":[");
    match plan {
        Ok(compiled) => {
            for (step, &node_idx) in compiled.topo_order[..usize::from(compiled.topo_len)].iter().enumerate() {
                if step > 0 {
                    w.push_byte(b',');
                }
                let node = &p.graph.nodes[usize::from(node_idx)];
                w.push_str("{\"index\":");
                w.push_u32(u32::from(node_idx));
                w.push_str(",\"id\":");
                w.push_json_str(node.kind.id());
                w.push_str(",\"label\":");
                w.push_json_str(node.label.as_str());
                w.push_str(",\"compute\":\"CpuOnly\"}");
            }
            w.push_str("],\"edges\":[");
            for (ei, e) in p.graph.edges_slice().iter().enumerate() {
                if ei > 0 {
                    w.push_byte(b',');
                }
                let from_id = p.graph.nodes[usize::from(e.from_node)].kind.id();
                let to_id = p.graph.nodes[usize::from(e.to_node)].kind.id();
                w.push_str("{\"index\":");
                w.push_u32(ei as u32);
                w.push_str(",\"from_node_id\":");
                w.push_json_str(from_id);
                w.push_str(",\"from_port\":");
                w.push_json_str(e.from_port.as_str());
                w.push_str(",\"to_node_id\":");
                w.push_json_str(to_id);
                w.push_str(",\"to_port\":");
                w.push_json_str(e.to_port.as_str());
                w.push_str(",\"transport\":\"zero_copy_sram\",\"copies_frame\":false,\"crosses_residency\":false,\"adapter_steps\":[],\"handoff_reason\":null}");
            }
            w.push_str("]}}");
        }
        Err(_) => {
            w.push_str("],\"edges\":[]}}");
        }
    }
}

/// Serializes `GET /v1/pipelines/{id}/revisions`.
pub fn write_revisions_json(p: &StoredPipeline, w: &mut BufWriter<'_>) {
    w.push_byte(b'[');
    let mut first = true;
    for rev in p.revisions().iter().flatten() {
        if !first {
            w.push_byte(b',');
        }
        first = false;
        w.push_str("{\"revision\":");
        w.push_u32(rev.revision);
        w.push_str(",\"active\":");
        w.push_bool(rev.revision == p.revision);
        w.push_str(",\"nodes\":");
        w.push_u32(u32::from(rev.graph.node_count));
        w.push_str(",\"edges\":");
        w.push_u32(u32::from(rev.graph.edge_count));
        w.push_byte(b'}');
    }
    w.push_byte(b']');
}

/// Parsed payload from `POST /v1/pipelines` or `PUT /v1/pipelines/{id}` / `PATCH /v1/pipelines/{id}`.
#[derive(Clone, Copy, Debug, Default)]
pub struct ParsedPipelineSpec {
    pub id: Option<FixedStr<40>>,
    pub name: Option<FixedStr<40>>,
    pub enabled: Option<bool>,
    pub dictionary: Option<FixedStr<24>>,
    pub tag_size_mm: Option<u16>,
    pub search_mode: Option<SearchMode>,
    pub full_search_every: Option<u16>,
    pub template_id: Option<FixedStr<40>>,
    pub graph: Option<McuGraph>,
    pub graph_parse_error: Option<GraphValidationError>,
}

/// Zero-alloc `#![no_std]` JSON parser for HeliOS `PipelineSpec` + `DaedalusGraphDocument`.
pub fn parse_pipeline_spec(body: &[u8]) -> ParsedPipelineSpec {
    let Ok(s) = core::str::from_utf8(body) else {
        return ParsedPipelineSpec::default();
    };
    let mut out = ParsedPipelineSpec::default();
    if let Some(id) = find_top_str(s, "\"id\"") {
        out.id = Some(FixedStr::from_str_trunc(id));
    }
    if let Some(name) = find_top_str(s, "\"name\"") {
        out.name = Some(FixedStr::from_str_trunc(name));
    }
    if let Some(en) = find_top_bool(s, "\"enabled\"") {
        out.enabled = Some(en);
    }
    if let Some(dict) = find_top_str(s, "\"dictionary\"") {
        out.dictionary = Some(FixedStr::from_str_trunc(dict));
    }
    if let Some(mm) = find_top_u32(s, "\"tag_size_mm\"") {
        out.tag_size_mm = Some(mm.clamp(10, 5000) as u16);
    } else if let Some(mm) = find_top_millis(s, "\"tag_size_m\"") {
        out.tag_size_mm = Some(mm.clamp(10, 5000) as u16);
    }
    if let Some(sm) = find_top_str(s, "\"search_mode\"") {
        out.search_mode = match sm {
            "full" => Some(SearchMode::Full),
            "tracked" => Some(SearchMode::Tracked),
            _ => None,
        };
    }
    if let Some(fse) = find_top_u32(s, "\"full_search_every\"") {
        out.full_search_every = Some(fse.clamp(1, 240) as u16);
    }
    if let Some(tid) = find_top_str(s, "\"template_id\"") {
        out.template_id = Some(FixedStr::from_str_trunc(tid));
        if let Some(mut g) = McuGraph::from_template_id(tid) {
            if let Some(sm) = out.search_mode {
                g.search_mode = sm;
            }
            if let Some(fse) = out.full_search_every {
                g.full_search_every = fse;
            }
            if let Some(d) = out.dictionary {
                g.set_dictionary(d);
            }
            if let Some(mm) = out.tag_size_mm {
                g.set_tag_size_mm(mm);
            }
            out.graph = Some(g);
            return out;
        }
    }

    // Parse full `DaedalusGraphDocument` (`"nodes":[...]` and `"edges":[...]`) when present.
    if let Some(nodes_slice) = find_array_after(s, "\"nodes\"") {
        let mut g = McuGraph::empty();
        if let Some(sm) = out.search_mode {
            g.search_mode = sm;
        }
        if let Some(fse) = out.full_search_every {
            g.full_search_every = fse;
        }
        let mut pos = 0usize;
        while let Some((obj, next_pos)) = next_object_in_array(nodes_slice, pos) {
            pos = next_pos;
            let Some(kind_str) = find_any_str(obj, "\"id\"") else {
                out.graph_parse_error = Some(GraphValidationError::UnknownNodeKind);
                return out;
            };
            let Some(kind) = McuNodeKind::from_id(kind_str) else {
                out.graph_parse_error = Some(GraphValidationError::UnknownNodeKind);
                return out;
            };
            let mut node = McuGraphNode::new(kind);
            if let Some(lbl) = find_any_str(obj, "\"label\"") {
                node.label = FixedStr::from_str_trunc(lbl);
            }
            if let Some(d) = find_const_str(obj, "\"dictionary\"") {
                node.dictionary = FixedStr::from_str_trunc(d);
            }
            if let Some(mm) = find_const_u32(obj, "\"tag_size_mm\"") {
                node.tag_size_mm = mm.clamp(10, 5000) as u16;
            }
            if let Some(fse) = find_const_u32(obj, "\"full_search_every\"") {
                node.full_search_every = fse.clamp(1, 240) as u16;
            }
            if let Some(et) = find_const_u32(obj, "\"edge_thresh\"") {
                node.edge_thresh = et.min(255) as u8;
            }
            if let Some(v) = find_const_u32(obj, "\"hue_min\"") {
                node.hue_min = v.min(255) as u8;
            }
            if let Some(v) = find_const_u32(obj, "\"hue_max\"") {
                node.hue_max = v.min(255) as u8;
            }
            if let Some(v) = find_const_u32(obj, "\"sat_min\"") {
                node.sat_min = v.min(255) as u8;
            }
            if let Some(en) = find_const_bool(obj, "\"enabled\"") {
                node.overlay_enabled = en;
            }
            g.push_node(node);
        }

        if let Some(edges_slice) = find_array_after(s, "\"edges\"") {
            let mut epos = 0usize;
            while let Some((eobj, next_pos)) = next_object_in_array(edges_slice, epos) {
                epos = next_pos;
                if let (Some(from_obj), Some(to_obj)) = (find_object_after(eobj, "\"from\""), find_object_after(eobj, "\"to\""))
                    && let (Some(fn_idx), Some(fp), Some(tn_idx), Some(tp)) =
                        (find_any_u32(from_obj, "\"node\""), find_any_str(from_obj, "\"port\""), find_any_u32(to_obj, "\"node\""), find_any_str(to_obj, "\"port\""))
                {
                    g.push_edge(McuGraphEdge::new(fn_idx.min(255) as u8, fp, tn_idx.min(255) as u8, tp));
                }
            }
        }

        if let Some(d) = out.dictionary {
            g.set_dictionary(d);
        }
        if let Some(mm) = out.tag_size_mm {
            g.set_tag_size_mm(mm);
        }
        out.graph = Some(g);
    }

    out
}

/// Parses `resource_id` from `PUT /v1/pipelines/{id}/bindings/{input}`.
pub fn parse_binding_resource_id(body: &[u8]) -> Option<FixedStr<48>> {
    let s = core::str::from_utf8(body).ok()?;
    find_any_str(s, "\"resource_id\"").map(FixedStr::from_str_trunc)
}

// --- Minimal zero-alloc JSON scanning helpers (respecting nesting depth & strings) ---

fn skip_ws(b: &[u8], mut i: usize) -> usize {
    while i < b.len() && matches!(b[i], b' ' | b'\t' | b'\r' | b'\n') {
        i += 1;
    }
    i
}

fn find_top_key_val<'a>(s: &'a str, key: &str) -> Option<&'a str> {
    let b = s.as_bytes();
    let kb = key.as_bytes();
    let mut depth = 0i32;
    let mut in_str = false;
    let mut i = 0usize;
    while i < b.len() {
        let c = b[i];
        if in_str {
            if c == b'\\' {
                i += 2;
                continue;
            }
            if c == b'"' {
                in_str = false;
            }
            i += 1;
            continue;
        }
        match c {
            b'{' | b'[' => {
                depth += 1;
                i += 1;
            }
            b'}' | b']' => {
                depth -= 1;
                i += 1;
            }
            b'"' => {
                if depth == 1 && i + kb.len() <= b.len() && &b[i..i + kb.len()] == kb {
                    let after = skip_ws(b, i + kb.len());
                    if after < b.len() && b[after] == b':' {
                        let vstart = skip_ws(b, after + 1);
                        return Some(&s[vstart..]);
                    }
                }
                in_str = true;
                i += 1;
            }
            _ => i += 1,
        }
    }
    None
}

fn parse_quoted_str(s: &str) -> Option<&str> {
    let rest = s.strip_prefix('"')?;
    let b = rest.as_bytes();
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'\\' {
            i += 2;
            continue;
        }
        if b[i] == b'"' {
            return Some(&rest[..i]);
        }
        i += 1;
    }
    None
}

fn parse_u32_prefix(s: &str) -> Option<u32> {
    let mut acc = 0u32;
    let mut any = false;
    for ch in s.bytes() {
        if ch.is_ascii_digit() {
            any = true;
            acc = acc.saturating_mul(10).saturating_add(u32::from(ch - b'0'));
        } else {
            break;
        }
    }
    any.then_some(acc)
}

fn find_top_str<'a>(s: &'a str, key: &str) -> Option<&'a str> {
    parse_quoted_str(find_top_key_val(s, key)?)
}

fn find_top_bool(s: &str, key: &str) -> Option<bool> {
    let v = find_top_key_val(s, key)?;
    if v.starts_with("true") {
        Some(true)
    } else if v.starts_with("false") {
        Some(false)
    } else {
        None
    }
}

fn find_top_u32(s: &str, key: &str) -> Option<u32> {
    parse_u32_prefix(find_top_key_val(s, key)?)
}

fn find_top_millis(s: &str, key: &str) -> Option<u32> {
    let val = find_top_key_val(s, key)?;
    let mut whole = 0u32;
    let mut frac = 0u32;
    let mut frac_digits = 0u32;
    let mut any = false;
    let mut in_frac = false;
    for b in val.bytes() {
        if b.is_ascii_digit() {
            any = true;
            let d = u32::from(b - b'0');
            if !in_frac {
                whole = whole.saturating_mul(10).saturating_add(d);
            } else if frac_digits < 3 {
                frac = frac * 10 + d;
                frac_digits += 1;
            }
        } else if b == b'.' && !in_frac {
            in_frac = true;
        } else {
            break;
        }
    }
    if !any {
        return None;
    }
    while frac_digits < 3 {
        frac *= 10;
        frac_digits += 1;
    }
    Some(whole.saturating_mul(1000).saturating_add(frac))
}

fn find_any_key_val<'a>(s: &'a str, key: &str) -> Option<&'a str> {
    let idx = s.find(key)?;
    let rest = s[idx + key.len()..].trim_start();
    let rest = rest.strip_prefix(':')?.trim_start();
    Some(rest)
}

fn find_any_str<'a>(s: &'a str, key: &str) -> Option<&'a str> {
    parse_quoted_str(find_any_key_val(s, key)?)
}

fn find_any_u32(s: &str, key: &str) -> Option<u32> {
    parse_u32_prefix(find_any_key_val(s, key)?)
}

fn find_const_val<'a>(node_obj: &'a str, param_name: &str) -> Option<&'a str> {
    let idx = node_obj.find(param_name)?;
    let after = &node_obj[idx + param_name.len()..];
    find_any_key_val(after, "\"value\"")
}

fn find_const_str<'a>(node_obj: &'a str, param_name: &str) -> Option<&'a str> {
    let val = find_const_val(node_obj, param_name)?;
    if let Some(direct) = parse_quoted_str(val) {
        return Some(direct);
    }
    // Support Enum form `{"type":"Enum","value":{"name":"apriltag_16h5","value":null}}`
    find_any_str(val, "\"name\"")
}

fn find_const_u32(node_obj: &str, param_name: &str) -> Option<u32> {
    parse_u32_prefix(find_const_val(node_obj, param_name)?)
}

fn find_const_bool(node_obj: &str, param_name: &str) -> Option<bool> {
    let v = find_const_val(node_obj, param_name)?;
    if v.starts_with("true") {
        Some(true)
    } else if v.starts_with("false") {
        Some(false)
    } else {
        None
    }
}

fn extract_balanced(s: &str, open: u8, close: u8) -> Option<&str> {
    let b = s.as_bytes();
    if b.first().copied() != Some(open) {
        return None;
    }
    let mut depth = 0i32;
    let mut in_str = false;
    let mut i = 0;
    while i < b.len() {
        let c = b[i];
        if in_str {
            if c == b'\\' {
                i += 2;
                continue;
            }
            if c == b'"' {
                in_str = false;
            }
            i += 1;
            continue;
        }
        if c == b'"' {
            in_str = true;
        } else if c == open {
            depth += 1;
        } else if c == close {
            depth -= 1;
            if depth == 0 {
                return Some(&s[..=i]);
            }
        }
        i += 1;
    }
    None
}

fn find_array_after<'a>(s: &'a str, key: &str) -> Option<&'a str> {
    let val = find_any_key_val(s, key)?;
    let arr = extract_balanced(val, b'[', b']')?;
    Some(&arr[1..arr.len() - 1])
}

fn find_object_after<'a>(s: &'a str, key: &str) -> Option<&'a str> {
    let val = find_any_key_val(s, key)?;
    extract_balanced(val, b'{', b'}')
}

fn next_object_in_array(arr_inner: &str, mut pos: usize) -> Option<(&str, usize)> {
    let b = arr_inner.as_bytes();
    while pos < b.len() && b[pos] != b'{' {
        pos += 1;
    }
    if pos >= b.len() {
        return None;
    }
    let obj = extract_balanced(&arr_inner[pos..], b'{', b'}')?;
    Some((obj, pos + obj.len()))
}
