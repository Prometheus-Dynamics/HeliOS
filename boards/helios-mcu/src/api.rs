//! The HeliOS board API, as `api/board.toml` describes it: the calls, update topics and result shapes.
//! Written by scripts/api-gen; do not edit. Change api/board.toml and run scripts/api-gen. The same file is
//! crates/helios-api/src/api.rs and boards/helios-mcu/src/api.rs: plain data, with or without `std`.
#![allow(dead_code)]

/// The description's format version.
pub const API_VERSION: u32 = 1;

/// The board API's interface version (`major.minor`), as add-ons name it.
pub const INTERFACE: &str = "1.0";

/// What a board must have to serve a call or a topic.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Module {
    Core,
    Board,
    Files,
    Camera,
    Vision,
    Calibration,
    Nt4,
    Hostname,
    Slots,
    Hardware,
    Imu,
    Addons,
    Diagnostics,
}

impl Module {
    /// Every module, in the description's order.
    pub const ALL: &'static [Module] = &[
        Module::Core,
        Module::Board,
        Module::Files,
        Module::Camera,
        Module::Vision,
        Module::Calibration,
        Module::Nt4,
        Module::Hostname,
        Module::Slots,
        Module::Hardware,
        Module::Imu,
        Module::Addons,
        Module::Diagnostics,
    ];

    /// The module's name, as `/v1/info` and `board.toml` spell it.
    pub const fn name(self) -> &'static str {
        match self {
            Module::Core => "core",
            Module::Board => "board",
            Module::Files => "files",
            Module::Camera => "camera",
            Module::Vision => "vision",
            Module::Calibration => "calibration",
            Module::Nt4 => "nt4",
            Module::Hostname => "hostname",
            Module::Slots => "slots",
            Module::Hardware => "hardware",
            Module::Imu => "imu",
            Module::Addons => "addons",
            Module::Diagnostics => "diagnostics",
        }
    }
}

/// An argument of a call. `default` is JSON text; an argument with none is required.
#[derive(Clone, Copy, Debug)]
pub struct Arg {
    pub name: &'static str,
    pub ty: &'static str,
    pub default: Option<&'static str>,
}

/// A call `POST /call` takes.
#[derive(Clone, Copy, Debug)]
pub struct Call {
    pub name: &'static str,
    pub module: Module,
    pub summary: &'static str,
    pub args: &'static [Arg],
    pub ok: &'static str,
}

impl Call {
    /// The arguments the caller must give.
    pub fn required(&self) -> impl Iterator<Item = &'static Arg> {
        self.args.iter().filter(|a| a.default.is_none())
    }
}

/// An update topic (`GET /updates`); a `*` in the name is the board id.
#[derive(Clone, Copy, Debug)]
pub struct Topic {
    pub name: &'static str,
    pub module: Module,
    pub data: &'static str,
}

/// A field of a result shape; a type `?T` may be null or absent.
#[derive(Clone, Copy, Debug)]
pub struct Field {
    pub name: &'static str,
    pub ty: &'static str,
}

/// A named result object.
#[derive(Clone, Copy, Debug)]
pub struct Shape {
    pub name: &'static str,
    pub fields: &'static [Field],
}

/// Every call of the modules this program serves, in the description's order.
pub const CALLS: &[Call] = &[
    Call {
        name: "snapshot",
        module: Module::Core,
        summary: "Every update topic's last data, with the API's version; a board entry (`board:*`) leaves out its `hardware`, which `board.hardware` gives a page at a time",
        args: &[],
        ok: "snapshot",
    },
    Call {
        name: "scan.now",
        module: Module::Core,
        summary: "Read every board again now",
        args: &[],
        ok: "null",
    },
    Call {
        name: "scan.pause",
        module: Module::Core,
        summary: "Accepted for the UI; does nothing",
        args: &[],
        ok: "null",
    },
    Call {
        name: "scan.resume",
        module: Module::Core,
        summary: "Accepted for the UI; does nothing",
        args: &[],
        ok: "null",
    },
    Call {
        name: "log.first_paint",
        module: Module::Core,
        summary: "The UI's first paint; does nothing",
        args: &[],
        ok: "null",
    },
    Call {
        name: "log.ui_error",
        module: Module::Core,
        summary: "Logs an error the UI met",
        args: &[
            Arg {
                name: "place",
                ty: "string",
                default: Some("ui"),
            },
            Arg {
                name: "message",
                ty: "string",
                default: Some(""),
            },
        ],
        ok: "null",
    },
    Call {
        name: "log.breadcrumb",
        module: Module::Core,
        summary: "Logs a step the UI took",
        args: &[Arg {
            name: "message",
            ty: "string",
            default: Some(""),
        }],
        ok: "null",
    },
    Call {
        name: "support.logs",
        module: Module::Core,
        summary: "The API's own log, for a support report",
        args: &[],
        ok: "support_logs",
    },
    Call {
        name: "settings.set",
        module: Module::Core,
        summary: "Takes the arguments (an object) as the user's choice of UI settings, a null going back to the default, and publishes them on `settings`",
        args: &[],
        ok: "null",
    },
    Call {
        name: "board.hardware",
        module: Module::Board,
        summary: "The board's hardware entries (as its `board:*` topic carries them, readings and their history included), a page at a time: ask again `after` `next` until it is null; `id` names the board (none: this one)",
        args: &[
            Arg {
                name: "id",
                ty: "string",
                default: Some(""),
            },
            Arg {
                name: "after",
                ty: "string",
                default: Some(""),
            },
        ],
        ok: "hardware_page",
    },
    Call {
        name: "controller.status",
        module: Module::Core,
        summary: "The board's Orion state and hardware readings",
        args: &[Arg {
            name: "id",
            ty: "string",
            default: Some(""),
        }],
        ok: "controller_status",
    },
    Call {
        name: "board.open",
        module: Module::Board,
        summary: "Reads the board again now",
        args: &[Arg {
            name: "id",
            ty: "string",
            default: Some(""),
        }],
        ok: "null",
    },
    Call {
        name: "board.close",
        module: Module::Board,
        summary: "Accepted for the UI; does nothing",
        args: &[],
        ok: "null",
    },
    Call {
        name: "board.busy.stop",
        module: Module::Board,
        summary: "Accepted for the UI; does nothing",
        args: &[],
        ok: "null",
    },
    Call {
        name: "board.action",
        module: Module::Board,
        summary: "Runs an action a resource of the board offers (`styx.*`, or `<contract>.<method>`); its output as text",
        args: &[
            Arg {
                name: "action",
                ty: "string",
                default: None,
            },
            Arg {
                name: "args",
                ty: "json",
                default: Some("null"),
            },
            Arg {
                name: "id",
                ty: "string",
                default: Some(""),
            },
        ],
        ok: "string",
    },
    Call {
        name: "board.locate",
        module: Module::Board,
        summary: "Flashes the board's lights so a person can find it",
        args: &[Arg {
            name: "id",
            ty: "string",
            default: Some(""),
        }],
        ok: "string",
    },
    Call {
        name: "board.logs.fetch",
        module: Module::Board,
        summary: "The board's recent log lines, newest last, a page at a time: `older` asked as `before` gives the page before, `next` asked as `after` the lines after, not both (`limit` lines at most, fewer when the page is cut to fit an answer, which `truncated` says)",
        args: &[
            Arg {
                name: "limit",
                ty: "u64",
                default: Some("300"),
            },
            Arg {
                name: "after",
                ty: "string",
                default: Some(""),
            },
            Arg {
                name: "before",
                ty: "string",
                default: Some(""),
            },
        ],
        ok: "logs",
    },
    Call {
        name: "board.journal",
        module: Module::Board,
        summary: "The board's journal: the newest lines of one unit or of all, oldest first; with `after`, the oldest lines after that cursor (follow mode asks again with `next`); with `before`, the newest lines before it (`older` pages back); not both. A page is cut to fit an answer, which `truncated` says",
        args: &[
            Arg {
                name: "unit",
                ty: "string",
                default: Some(""),
            },
            Arg {
                name: "lines",
                ty: "u64",
                default: Some("300"),
            },
            Arg {
                name: "after",
                ty: "string",
                default: Some(""),
            },
            Arg {
                name: "before",
                ty: "string",
                default: Some(""),
            },
        ],
        ok: "journal",
    },
    Call {
        name: "board.software.restart",
        module: Module::Board,
        summary: "Restarts the board's applications (helios-api among them) and leaves Orion, Lemnos and the OS running; the answer goes out before the restart, and a board that cannot restart them alone says the call is not on it",
        args: &[],
        ok: "null",
    },
    Call {
        name: "board.journal.units",
        module: Module::Board,
        summary: "The units the board's journal has lines of, sorted",
        args: &[],
        ok: "journal_units",
    },
    Call {
        name: "board.camera.frame",
        module: Module::Camera,
        summary: "The camera's latest preview frame; null before the first",
        args: &[
            Arg {
                name: "topic",
                ty: "string",
                default: Some(""),
            },
            Arg {
                name: "field",
                ty: "string",
                default: Some(""),
            },
            Arg {
                name: "id",
                ty: "string",
                default: Some(""),
            },
        ],
        ok: "?frame",
    },
    Call {
        name: "board.slots.install",
        module: Module::Slots,
        summary: "Writes a chunk of a firmware image into the slot not running; the last one sets it to boot on trial and restarts (an MCU board's install)",
        args: &[
            Arg {
                name: "offset",
                ty: "u64",
                default: None,
            },
            Arg {
                name: "total",
                ty: "u64",
                default: None,
            },
            Arg {
                name: "sha256",
                ty: "string",
                default: None,
            },
            Arg {
                name: "data",
                ty: "string",
                default: None,
            },
            Arg {
                name: "id",
                ty: "string",
                default: Some(""),
            },
        ],
        ok: "slot_install",
    },
    Call {
        name: "board.slots.default",
        module: Module::Slots,
        summary: "Makes a slot the one the board starts",
        args: &[
            Arg {
                name: "slot",
                ty: "string",
                default: Some(""),
            },
            Arg {
                name: "id",
                ty: "string",
                default: Some(""),
            },
        ],
        ok: "string",
    },
    Call {
        name: "board.slots.remove",
        module: Module::Slots,
        summary: "Removes a slot",
        args: &[
            Arg {
                name: "slot",
                ty: "string",
                default: Some(""),
            },
            Arg {
                name: "id",
                ty: "string",
                default: Some(""),
            },
        ],
        ok: "string",
    },
    Call {
        name: "board.slots.pin",
        module: Module::Slots,
        summary: "Keeps a slot from being removed to make room",
        args: &[
            Arg {
                name: "slot",
                ty: "string",
                default: Some(""),
            },
            Arg {
                name: "id",
                ty: "string",
                default: Some(""),
            },
        ],
        ok: "string",
    },
    Call {
        name: "board.slots.unpin",
        module: Module::Slots,
        summary: "Lets a slot be removed to make room again",
        args: &[
            Arg {
                name: "slot",
                ty: "string",
                default: Some(""),
            },
            Arg {
                name: "id",
                ty: "string",
                default: Some(""),
            },
        ],
        ok: "string",
    },
    Call {
        name: "board.slots.confirm",
        module: Module::Slots,
        summary: "Keeps the slot on trial",
        args: &[Arg {
            name: "id",
            ty: "string",
            default: Some(""),
        }],
        ok: "string",
    },
    Call {
        name: "board.slots.rollback",
        module: Module::Slots,
        summary: "Goes back to the slot before the one on trial",
        args: &[Arg {
            name: "id",
            ty: "string",
            default: Some(""),
        }],
        ok: "string",
    },
    Call {
        name: "board.slots.keep",
        module: Module::Slots,
        summary: "How many slots the board keeps",
        args: &[
            Arg {
                name: "keep",
                ty: "u64",
                default: Some("3"),
            },
            Arg {
                name: "id",
                ty: "string",
                default: Some(""),
            },
        ],
        ok: "string",
    },
    Call {
        name: "board.pipeline.list",
        module: Module::Vision,
        summary: "The pipelines, the runs and the active one",
        args: &[],
        ok: "pipeline_list",
    },
    Call {
        name: "board.pipeline.catalog",
        module: Module::Vision,
        summary: "The nodes a pipeline can use, a page at a time: ask again after `next` until it is null",
        args: &[Arg {
            name: "after",
            ty: "string",
            default: Some(""),
        }],
        ok: "pipeline_catalog",
    },
    Call {
        name: "board.pipeline.activate",
        module: Module::Vision,
        summary: "Runs a pipeline on the camera, with the settings it last ran with unless they are named; set `additive = true` to run alongside other active pipelines. Two to four sockets in `cameras` make one pose of several cameras, the first setting the pace (a tag pipeline; each camera needs its mount). `layout` is where the tags are: `field` (the competition field, the default) or `none` (no known tags: a map starts in the frame of the first tags it sees, and nothing is placed on a field)",
        args: &[
            Arg {
                name: "name",
                ty: "string",
                default: Some("apriltag-live"),
            },
            Arg {
                name: "graph",
                ty: "string",
                default: Some(""),
            },
            Arg {
                name: "family",
                ty: "string",
                default: Some("apriltag_36h11"),
            },
            Arg {
                name: "tracked",
                ty: "bool",
                default: Some("true"),
            },
            Arg {
                name: "pyramid_level",
                ty: "u8",
                default: Some("1"),
            },
            Arg {
                name: "tag_size_m",
                ty: "f64",
                default: Some("0.1651"),
            },
            Arg {
                name: "socket",
                ty: "string",
                default: Some(""),
            },
            Arg {
                name: "left_socket",
                ty: "string",
                default: Some(""),
            },
            Arg {
                name: "right_socket",
                ty: "string",
                default: Some(""),
            },
            Arg {
                name: "depth_mode",
                ty: "string",
                default: Some(""),
            },
            Arg {
                name: "stereo_algorithm",
                ty: "string",
                default: Some(""),
            },
            Arg {
                name: "upstream_pipeline",
                ty: "string",
                default: Some(""),
            },
            Arg {
                name: "cameras",
                ty: "[string]",
                default: Some("[]"),
            },
            Arg {
                name: "model_path",
                ty: "string",
                default: Some(""),
            },
            Arg {
                name: "labels_path",
                ty: "string",
                default: Some(""),
            },
            Arg {
                name: "confidence",
                ty: "f64",
                default: Some("0.25"),
            },
            Arg {
                name: "top_k",
                ty: "u32",
                default: Some("5"),
            },
            Arg {
                name: "accelerator",
                ty: "string",
                default: Some("auto"),
            },
            Arg {
                name: "additive",
                ty: "bool",
                default: Some("false"),
            },
            Arg {
                name: "swap_eyes",
                ty: "bool",
                default: Some("true"),
            },
            Arg {
                name: "layout",
                ty: "string",
                default: Some(""),
            },
        ],
        ok: "pipeline_active",
    },
    Call {
        name: "board.pipeline.stop",
        module: Module::Vision,
        summary: "Stops the named active pipeline, or all active pipelines when `name` is empty",
        args: &[
            Arg {
                name: "name",
                ty: "string",
                default: Some(""),
            },
            Arg {
                name: "graph",
                ty: "string",
                default: Some(""),
            },
        ],
        ok: "pipeline_stopped",
    },
    Call {
        name: "board.pipeline.deploy",
        module: Module::Vision,
        summary: "Stores a graph document (`graph_json`) and runs it unless `activate` is false; without one, as activate",
        args: &[
            Arg {
                name: "graph_json",
                ty: "string",
                default: Some(""),
            },
            Arg {
                name: "name",
                ty: "string",
                default: Some("apriltag-live"),
            },
            Arg {
                name: "activate",
                ty: "bool",
                default: Some("true"),
            },
            Arg {
                name: "family",
                ty: "string",
                default: Some("apriltag_36h11"),
            },
            Arg {
                name: "tracked",
                ty: "bool",
                default: Some("true"),
            },
            Arg {
                name: "pyramid_level",
                ty: "u8",
                default: Some("1"),
            },
            Arg {
                name: "tag_size_m",
                ty: "f64",
                default: Some("0.1651"),
            },
            Arg {
                name: "socket",
                ty: "string",
                default: Some(""),
            },
            Arg {
                name: "model_path",
                ty: "string",
                default: Some(""),
            },
            Arg {
                name: "labels_path",
                ty: "string",
                default: Some(""),
            },
            Arg {
                name: "confidence",
                ty: "f64",
                default: Some("0.25"),
            },
            Arg {
                name: "top_k",
                ty: "u32",
                default: Some("5"),
            },
            Arg {
                name: "accelerator",
                ty: "string",
                default: Some("auto"),
            },
            Arg {
                name: "additive",
                ty: "bool",
                default: Some("false"),
            },
            Arg {
                name: "swap_eyes",
                ty: "bool",
                default: Some("true"),
            },
        ],
        ok: "pipeline_deployed",
    },
    Call {
        name: "board.pipeline.patch",
        module: Module::Vision,
        summary: "Changes the active pipeline's settings; one left out keeps its value",
        args: &[
            Arg {
                name: "name",
                ty: "string",
                default: Some(""),
            },
            Arg {
                name: "family",
                ty: "string",
                default: Some(""),
            },
            Arg {
                name: "tracked",
                ty: "bool",
                default: Some("true"),
            },
            Arg {
                name: "pyramid_level",
                ty: "u8",
                default: Some("1"),
            },
            Arg {
                name: "tag_size_m",
                ty: "f64",
                default: Some("0.1651"),
            },
            Arg {
                name: "model_path",
                ty: "string",
                default: Some(""),
            },
            Arg {
                name: "labels_path",
                ty: "string",
                default: Some(""),
            },
            Arg {
                name: "confidence",
                ty: "f64",
                default: Some("0.25"),
            },
            Arg {
                name: "top_k",
                ty: "u32",
                default: Some("5"),
            },
            Arg {
                name: "accelerator",
                ty: "string",
                default: Some("auto"),
            },
            Arg {
                name: "swap_eyes",
                ty: "bool",
                default: Some("true"),
            },
            Arg {
                name: "left_socket",
                ty: "string",
                default: Some(""),
            },
            Arg {
                name: "right_socket",
                ty: "string",
                default: Some(""),
            },
            Arg {
                name: "depth_mode",
                ty: "string",
                default: Some(""),
            },
            Arg {
                name: "stereo_algorithm",
                ty: "string",
                default: Some(""),
            },
            Arg {
                name: "upstream_pipeline",
                ty: "string",
                default: Some(""),
            },
        ],
        ok: "pipeline_patched",
    },
    Call {
        name: "board.pipeline.tags",
        module: Module::Vision,
        summary: "Holds a pipeline's field solve to these `tags` (empty: all of the field's) until the board's software restarts; the pipeline (empty: the active one) runs on. Every tag is still detected",
        args: &[
            Arg {
                name: "name",
                ty: "string",
                default: Some(""),
            },
            Arg {
                name: "tags",
                ty: "[u32]",
                default: None,
            },
        ],
        ok: "pipeline_tags",
    },
    Call {
        name: "board.pipeline.tag_map",
        module: Module::Vision,
        summary: "Reads, selects, saves, or deletes AprilTag field/world maps published onto Orion (`field.tag_map`) for localization and 3D mapping",
        args: &[
            Arg {
                name: "action",
                ty: "string",
                default: Some(""),
            },
            Arg {
                name: "preset",
                ty: "string",
                default: Some(""),
            },
            Arg {
                name: "name",
                ty: "string",
                default: Some(""),
            },
            Arg {
                name: "save",
                ty: "bool",
                default: Some("false"),
            },
            Arg {
                name: "tag_size_m",
                ty: "f64",
                default: Some("0"),
            },
            Arg {
                name: "field_length_m",
                ty: "f64",
                default: Some("0"),
            },
            Arg {
                name: "field_width_m",
                ty: "f64",
                default: Some("0"),
            },
            Arg {
                name: "tags",
                ty: "[json]",
                default: Some("[]"),
            },
        ],
        ok: "pipeline_tag_map",
    },
    Call {
        name: "board.pipeline.rename",
        module: Module::Vision,
        summary: "Renames a stored pipeline",
        args: &[
            Arg {
                name: "from",
                ty: "string",
                default: None,
            },
            Arg {
                name: "to",
                ty: "string",
                default: None,
            },
        ],
        ok: "pipeline_renamed",
    },
    Call {
        name: "board.pipeline.delete",
        module: Module::Vision,
        summary: "Stops a pipeline and deletes it; a preset stays, with its first settings",
        args: &[Arg {
            name: "name",
            ty: "string",
            default: None,
        }],
        ok: "pipeline_deleted",
    },
    Call {
        name: "board.pipeline.heatmap",
        module: Module::Vision,
        summary: "Per-node timing of the named or primary active pipeline",
        args: &[
            Arg {
                name: "name",
                ty: "string",
                default: Some(""),
            },
            Arg {
                name: "graph",
                ty: "string",
                default: Some(""),
            },
        ],
        ok: "pipeline_heatmap",
    },
    Call {
        name: "board.pipeline.graph",
        module: Module::Vision,
        summary: "A pipeline's graph document as the board holds it, `requires` filled: one of the user's own as stored, a preset as it runs or as made now from its settings and camera; no name: the active one",
        args: &[Arg {
            name: "name",
            ty: "string",
            default: Some(""),
        }],
        ok: "pipeline_graph",
    },
    Call {
        name: "board.pipeline.detections",
        module: Module::Vision,
        summary: "The active pipeline's newest result: what the detections topic carried last, its live map whole (the last snapshot with every delta's points since). `parts` names the fields wanted, comma-separated, of detections, poses, robot_pose, map, depth, ml, mesh, cameras and runs (empty: all); one not named comes empty ([] or null), so a caller over a small link asks for what fits. A board whose whole answer is small may send it all",
        args: &[Arg {
            name: "parts",
            ty: "string",
            default: Some(""),
        }],
        ok: "pipeline_detections",
    },
    Call {
        name: "board.pipeline.mesh",
        module: Module::Vision,
        summary: "The live map's mesh pieces and submap poses that came after `since`, oldest first, up to about `max_bytes` of pieces: each piece is `{submap, revision, part, parts, vertices, indices}` in its submap's frame and replaces the one with the same submap and part, each pose `{submap, revision, translation, quat}` replaces its submap's. Ask again with `next` while `more`; drop what you hold when `epoch` changes. A result's `mesh` says the newest `seq`",
        args: &[
            Arg {
                name: "since",
                ty: "u64",
                default: Some("0"),
            },
            Arg {
                name: "max_bytes",
                ty: "u64",
                default: Some("1048576"),
            },
        ],
        ok: "pipeline_mesh",
    },
    Call {
        name: "board.pipeline.channels",
        module: Module::Vision,
        summary: "All currently published inter-pipeline bus channels in daedalusd (each `{graph, channel, full_name, type_name, seq, age_ms, rate_hz}`)",
        args: &[],
        ok: "pipeline_channels",
    },
    Call {
        name: "board.pipeline.tap",
        module: Module::Vision,
        summary: "Attach a zero-overhead-when-untapped stage tap to `(node, port)` of a running pipeline (`name` or `run_id`) and return any immediately available sample",
        args: &[
            Arg {
                name: "name",
                ty: "string",
                default: Some(""),
            },
            Arg {
                name: "run_id",
                ty: "u64",
                default: Some("0"),
            },
            Arg {
                name: "node",
                ty: "u32",
                default: None,
            },
            Arg {
                name: "port",
                ty: "string",
                default: None,
            },
        ],
        ok: "pipeline_tap",
    },
    Call {
        name: "board.pipeline.untap",
        module: Module::Vision,
        summary: "Detach a stage tap from `(node, port)` of a running pipeline",
        args: &[
            Arg {
                name: "name",
                ty: "string",
                default: Some(""),
            },
            Arg {
                name: "run_id",
                ty: "u64",
                default: Some("0"),
            },
            Arg {
                name: "node",
                ty: "u32",
                default: None,
            },
            Arg {
                name: "port",
                ty: "string",
                default: None,
            },
        ],
        ok: "pipeline_untap",
    },
    Call {
        name: "board.pipeline.tap_read",
        module: Module::Vision,
        summary: "Read the latest captured JSON or preview image sample from a tapped `(node, port)` of a running pipeline",
        args: &[
            Arg {
                name: "name",
                ty: "string",
                default: Some(""),
            },
            Arg {
                name: "run_id",
                ty: "u64",
                default: Some("0"),
            },
            Arg {
                name: "node",
                ty: "u32",
                default: None,
            },
            Arg {
                name: "port",
                ty: "string",
                default: None,
            },
        ],
        ok: "pipeline_tap",
    },
    Call {
        name: "imu.stream.start",
        module: Module::Imu,
        summary: "Starts the IMU's sample stream (topic `imu:*`), or renews it: it stops by itself `lease_ms` after the last start",
        args: &[
            Arg {
                name: "lease_ms",
                ty: "u64",
                default: Some("3000"),
            },
            Arg {
                name: "id",
                ty: "string",
                default: Some(""),
            },
        ],
        ok: "imu_stream",
    },
    Call {
        name: "imu.stream.stop",
        module: Module::Imu,
        summary: "Stops the IMU's sample stream",
        args: &[Arg {
            name: "id",
            ty: "string",
            default: Some(""),
        }],
        ok: "null",
    },
    Call {
        name: "imu.calibration.get",
        module: Module::Imu,
        summary: "The IMU's sensors, each with whether it is present, its part and the calibration it applies",
        args: &[Arg {
            name: "id",
            ty: "string",
            default: Some(""),
        }],
        ok: "imu_calibration",
    },
    Call {
        name: "imu.calibration.set",
        module: Module::Imu,
        summary: "Stores a sensor's calibration (`settings`: its <sensor>_cal_* keys, as the fit gives them) and applies it",
        args: &[
            Arg {
                name: "sensor",
                ty: "string",
                default: None,
            },
            Arg {
                name: "settings",
                ty: "json",
                default: None,
            },
            Arg {
                name: "id",
                ty: "string",
                default: Some(""),
            },
        ],
        ok: "imu_calibration",
    },
    Call {
        name: "imu.calibration.clear",
        module: Module::Imu,
        summary: "Removes a sensor's calibration: it reads uncalibrated again",
        args: &[
            Arg {
                name: "sensor",
                ty: "string",
                default: None,
            },
            Arg {
                name: "id",
                ty: "string",
                default: Some(""),
            },
        ],
        ok: "imu_calibration",
    },
];

/// Every update topic of the modules this program serves.
pub const TOPICS: &[Topic] = &[
    Topic {
        name: "inventory",
        module: Module::Core,
        data: "inventory",
    },
    Topic {
        name: "settings",
        module: Module::Core,
        data: "settings",
    },
    Topic {
        name: "board:*",
        module: Module::Board,
        data: "board",
    },
    Topic {
        name: "board_fast:*",
        module: Module::Board,
        data: "board_fast",
    },
    Topic {
        name: "detections:*",
        module: Module::Vision,
        data: "pipeline_detections",
    },
    Topic {
        name: "imu:*",
        module: Module::Imu,
        data: "imu_batch",
    },
    Topic {
        name: "pipelines",
        module: Module::Vision,
        data: "pipelines",
    },
];

/// Every result shape, by name.
pub const SHAPES: &[Shape] = &[
    Shape {
        name: "addon_icon",
        fields: &[
            Field {
                name: "type",
                ty: "string",
            },
            Field {
                name: "sha256",
                ty: "string",
            },
            Field {
                name: "data_base64",
                ty: "string",
            },
        ],
    },
    Shape {
        name: "board",
        fields: &[
            Field {
                name: "id",
                ty: "string",
            },
            Field {
                name: "shown",
                ty: "string",
            },
            Field {
                name: "version",
                ty: "string",
            },
            Field {
                name: "api",
                ty: "u32",
            },
            Field {
                name: "modules",
                ty: "[string]",
            },
            Field {
                name: "board",
                ty: "?string",
            },
            Field {
                name: "chip",
                ty: "?string",
            },
            Field {
                name: "reach",
                ty: "?string",
            },
            Field {
                name: "read_ms",
                ty: "?u64",
            },
            Field {
                name: "said",
                ty: "?json",
            },
            Field {
                name: "connection",
                ty: "?json",
            },
            Field {
                name: "hardware",
                ty: "?[json]",
            },
            Field {
                name: "health",
                ty: "?board_health",
            },
            Field {
                name: "cameras",
                ty: "?[json]",
            },
            Field {
                name: "units",
                ty: "?[string]",
            },
            Field {
                name: "ring",
                ty: "?json",
            },
            Field {
                name: "can_locate",
                ty: "?bool",
            },
            Field {
                name: "logs",
                ty: "?[board_log_line]",
            },
            Field {
                name: "logs_missed",
                ty: "?u64",
            },
            Field {
                name: "actions",
                ty: "?[json]",
            },
            Field {
                name: "slots",
                ty: "?json",
            },
            Field {
                name: "last_panic",
                ty: "?string",
            },
        ],
    },
    Shape {
        name: "board_fast",
        fields: &[
            Field {
                name: "ts_ms",
                ty: "u64",
            },
            Field {
                name: "live",
                ty: "bool",
            },
            Field {
                name: "imu",
                ty: "imu",
            },
            Field {
                name: "scalars",
                ty: "json",
            },
            Field {
                name: "pipeline",
                ty: "json",
            },
        ],
    },
    Shape {
        name: "board_health",
        fields: &[
            Field {
                name: "status",
                ty: "string",
            },
            Field {
                name: "ok_count",
                ty: "u64",
            },
            Field {
                name: "total_count",
                ty: "u64",
            },
            Field {
                name: "issues",
                ty: "[json]",
            },
            Field {
                name: "held",
                ty: "?[json]",
            },
        ],
    },
    Shape {
        name: "board_log_line",
        fields: &[
            Field {
                name: "wall_ms",
                ty: "?u64",
            },
            Field {
                name: "boot_ms",
                ty: "u64",
            },
            Field {
                name: "text",
                ty: "string",
            },
        ],
    },
    Shape {
        name: "calibration_dropped",
        fields: &[Field {
            name: "dropped",
            ty: "[u32]",
        }],
    },
    Shape {
        name: "calibration_file",
        fields: &[
            Field {
                name: "camera",
                ty: "string",
            },
            Field {
                name: "width",
                ty: "u32",
            },
            Field {
                name: "height",
                ty: "u32",
            },
            Field {
                name: "calibration",
                ty: "json",
            },
            Field {
                name: "report",
                ty: "?json",
            },
            Field {
                name: "saved_sizes",
                ty: "?[string]",
            },
            Field {
                name: "uncertainty_from",
                ty: "string",
            },
            Field {
                name: "nominal",
                ty: "bool",
            },
            Field {
                name: "nominal_from",
                ty: "?string",
            },
        ],
    },
    Shape {
        name: "calibration_frames",
        fields: &[
            Field {
                name: "session",
                ty: "string",
            },
            Field {
                name: "frame",
                ty: "json",
            },
            Field {
                name: "result",
                ty: "json",
            },
        ],
    },
    Shape {
        name: "calibration_image",
        fields: &[
            Field {
                name: "mime",
                ty: "string",
            },
            Field {
                name: "data_base64",
                ty: "string",
            },
            Field {
                name: "bytes",
                ty: "u64",
            },
            Field {
                name: "timestamp_ns",
                ty: "?u64",
            },
            Field {
                name: "width",
                ty: "?u32",
            },
            Field {
                name: "height",
                ty: "?u32",
            },
        ],
    },
    Shape {
        name: "calibration_saved",
        fields: &[
            Field {
                name: "camera",
                ty: "string",
            },
            Field {
                name: "path",
                ty: "string",
            },
            Field {
                name: "tag_graph",
                ty: "string",
            },
        ],
    },
    Shape {
        name: "calibration_session",
        fields: &[
            Field {
                name: "session",
                ty: "string",
            },
            Field {
                name: "width",
                ty: "?u32",
            },
            Field {
                name: "height",
                ty: "?u32",
            },
            Field {
                name: "camera",
                ty: "string",
            },
            Field {
                name: "socket",
                ty: "string",
            },
            Field {
                name: "lens",
                ty: "string",
            },
            Field {
                name: "capture",
                ty: "string",
            },
        ],
    },
    Shape {
        name: "calibration_stopped",
        fields: &[
            Field {
                name: "stopped",
                ty: "string",
            },
            Field {
                name: "camera",
                ty: "string",
            },
            Field {
                name: "socket",
                ty: "string",
            },
        ],
    },
    Shape {
        name: "calibration_update",
        fields: &[
            Field {
                name: "session",
                ty: "string",
            },
            Field {
                name: "camera",
                ty: "string",
            },
            Field {
                name: "timestamp_ns",
                ty: "?u64",
            },
            Field {
                name: "sequence",
                ty: "?u64",
            },
            Field {
                name: "frame",
                ty: "?json",
            },
            Field {
                name: "result",
                ty: "?json",
            },
        ],
    },
    Shape {
        name: "calibration_view",
        fields: &[
            Field {
                name: "session",
                ty: "string",
            },
            Field {
                name: "view_id",
                ty: "u32",
            },
            Field {
                name: "tag",
                ty: "?u32",
            },
            Field {
                name: "timestamp_ns",
                ty: "?u64",
            },
            Field {
                name: "detected",
                ty: "[json]",
            },
            Field {
                name: "reprojected",
                ty: "[json]",
            },
            Field {
                name: "rms_px",
                ty: "?f64",
            },
            Field {
                name: "error",
                ty: "?string",
            },
            Field {
                name: "image",
                ty: "?calibration_image",
            },
        ],
    },
    Shape {
        name: "camera_alias",
        fields: &[
            Field {
                name: "name",
                ty: "string",
            },
            Field {
                name: "camera",
                ty: "string",
            },
        ],
    },
    Shape {
        name: "camera_mount",
        fields: &[
            Field {
                name: "camera",
                ty: "string",
            },
            Field {
                name: "transform",
                ty: "?json",
            },
            Field {
                name: "for_now",
                ty: "?json",
            },
            Field {
                name: "path",
                ty: "?string",
            },
            Field {
                name: "tag_graph",
                ty: "?string",
            },
        ],
    },
    Shape {
        name: "clock_method",
        fields: &[
            Field {
                name: "method",
                ty: "string",
            },
            Field {
                name: "accepted",
                ty: "u64",
            },
            Field {
                name: "refused",
                ty: "u64",
            },
        ],
    },
    Shape {
        name: "clock_peer",
        fields: &[
            Field {
                name: "node",
                ty: "string",
            },
            Field {
                name: "at_ns",
                ty: "u64",
            },
            Field {
                name: "offset_ns",
                ty: "f64",
            },
            Field {
                name: "sigma_ns",
                ty: "f64",
            },
            Field {
                name: "drift_ppb",
                ty: "f64",
            },
            Field {
                name: "drift_sigma_ppb",
                ty: "f64",
            },
            Field {
                name: "using",
                ty: "?string",
            },
            Field {
                name: "methods",
                ty: "[clock_method]",
            },
        ],
    },
    Shape {
        name: "controller_status",
        fields: &[
            Field {
                name: "orion_live",
                ty: "bool",
            },
            Field {
                name: "orion_version",
                ty: "string",
            },
            Field {
                name: "node_name",
                ty: "string",
            },
            Field {
                name: "resources",
                ty: "[json]",
            },
            Field {
                name: "boards_behind",
                ty: "[json]",
            },
            Field {
                name: "hardware",
                ty: "[hardware]",
            },
            Field {
                name: "packages",
                ty: "[json]",
            },
        ],
    },
    Shape {
        name: "diagnostics_capture",
        fields: &[
            Field {
                name: "name",
                ty: "string",
            },
            Field {
                name: "bytes",
                ty: "u64",
            },
            Field {
                name: "sha256",
                ty: "string",
            },
            Field {
                name: "parts",
                ty: "[json]",
            },
        ],
    },
    Shape {
        name: "diagnostics_piece",
        fields: &[
            Field {
                name: "offset",
                ty: "u64",
            },
            Field {
                name: "size",
                ty: "u64",
            },
            Field {
                name: "sha256",
                ty: "string",
            },
            Field {
                name: "data_base64",
                ty: "string",
            },
        ],
    },
    Shape {
        name: "file_entry",
        fields: &[
            Field {
                name: "name",
                ty: "string",
            },
            Field {
                name: "kind",
                ty: "string",
            },
            Field {
                name: "size",
                ty: "u64",
            },
            Field {
                name: "mtime",
                ty: "u64",
            },
            Field {
                name: "too_long",
                ty: "bool",
            },
        ],
    },
    Shape {
        name: "file_list",
        fields: &[
            Field {
                name: "root",
                ty: "string",
            },
            Field {
                name: "path",
                ty: "string",
            },
            Field {
                name: "entries",
                ty: "[file_entry]",
            },
        ],
    },
    Shape {
        name: "file_root",
        fields: &[
            Field {
                name: "name",
                ty: "string",
            },
            Field {
                name: "writable",
                ty: "bool",
            },
        ],
    },
    Shape {
        name: "file_roots",
        fields: &[
            Field {
                name: "offered",
                ty: "bool",
            },
            Field {
                name: "roots",
                ty: "[file_root]",
            },
        ],
    },
    Shape {
        name: "file_text",
        fields: &[
            Field {
                name: "root",
                ty: "string",
            },
            Field {
                name: "path",
                ty: "string",
            },
            Field {
                name: "text",
                ty: "string",
            },
        ],
    },
    Shape {
        name: "file_written",
        fields: &[
            Field {
                name: "root",
                ty: "string",
            },
            Field {
                name: "path",
                ty: "string",
            },
            Field {
                name: "bytes",
                ty: "u64",
            },
        ],
    },
    Shape {
        name: "frame",
        fields: &[
            Field {
                name: "mime",
                ty: "string",
            },
            Field {
                name: "data_base64",
                ty: "string",
            },
            Field {
                name: "bytes",
                ty: "u64",
            },
            Field {
                name: "at_ms",
                ty: "u64",
            },
            Field {
                name: "timestamp_ns",
                ty: "?u64",
            },
            Field {
                name: "captured_ms",
                ty: "?u64",
            },
            Field {
                name: "fps",
                ty: "?f64",
            },
            Field {
                name: "exposure_us",
                ty: "?u64",
            },
            Field {
                name: "gain",
                ty: "?f64",
            },
        ],
    },
    Shape {
        name: "hardware",
        fields: &[
            Field {
                name: "name",
                ty: "string",
            },
            Field {
                name: "shown",
                ty: "string",
            },
            Field {
                name: "kind",
                ty: "json",
            },
            Field {
                name: "health",
                ty: "json",
            },
            Field {
                name: "readings",
                ty: "[reading]",
            },
        ],
    },
    Shape {
        name: "hardware_page",
        fields: &[
            Field {
                name: "hardware",
                ty: "[json]",
            },
            Field {
                name: "next",
                ty: "?string",
            },
        ],
    },
    Shape {
        name: "hostname",
        fields: &[
            Field {
                name: "supported",
                ty: "bool",
            },
            Field {
                name: "hostname",
                ty: "string",
            },
            Field {
                name: "default_hostname",
                ty: "string",
            },
            Field {
                name: "said",
                ty: "string",
            },
        ],
    },
    Shape {
        name: "imu",
        fields: &[
            Field {
                name: "quat",
                ty: "?[f64]",
            },
            Field {
                name: "accel",
                ty: "?[f64]",
            },
            Field {
                name: "gyro",
                ty: "?[f64]",
            },
            Field {
                name: "mag",
                ty: "?[f64]",
            },
            Field {
                name: "euler",
                ty: "?[f64]",
            },
            Field {
                name: "euler_fused",
                ty: "bool",
            },
            Field {
                name: "rate_hz",
                ty: "?f64",
            },
        ],
    },
    Shape {
        name: "imu_batch",
        fields: &[
            Field {
                name: "seq",
                ty: "u64",
            },
            Field {
                name: "sensor",
                ty: "string",
            },
            Field {
                name: "cal_id",
                ty: "u32",
            },
            Field {
                name: "t_ns",
                ty: "[u64]",
            },
            Field {
                name: "x",
                ty: "[f64]",
            },
            Field {
                name: "y",
                ty: "[f64]",
            },
            Field {
                name: "z",
                ty: "[f64]",
            },
        ],
    },
    Shape {
        name: "imu_cal_sensor",
        fields: &[
            Field {
                name: "present",
                ty: "bool",
            },
            Field {
                name: "part",
                ty: "?string",
            },
            Field {
                name: "cal_id",
                ty: "u32",
            },
            Field {
                name: "keys",
                ty: "json",
            },
        ],
    },
    Shape {
        name: "imu_cal_sensors",
        fields: &[
            Field {
                name: "accel",
                ty: "imu_cal_sensor",
            },
            Field {
                name: "gyro",
                ty: "imu_cal_sensor",
            },
            Field {
                name: "mag",
                ty: "imu_cal_sensor",
            },
        ],
    },
    Shape {
        name: "imu_calibration",
        fields: &[
            Field {
                name: "sensors",
                ty: "imu_cal_sensors",
            },
            Field {
                name: "mode",
                ty: "?string",
            },
            Field {
                name: "file",
                ty: "?string",
            },
            Field {
                name: "health",
                ty: "?string",
            },
        ],
    },
    Shape {
        name: "imu_stream",
        fields: &[
            Field {
                name: "lease_ms",
                ty: "u64",
            },
            Field {
                name: "sensors",
                ty: "imu_stream_sensors",
            },
        ],
    },
    Shape {
        name: "imu_stream_sensor",
        fields: &[
            Field {
                name: "hz",
                ty: "f64",
            },
            Field {
                name: "unit",
                ty: "string",
            },
            Field {
                name: "cal_id",
                ty: "u32",
            },
        ],
    },
    Shape {
        name: "imu_stream_sensors",
        fields: &[
            Field {
                name: "accel",
                ty: "?imu_stream_sensor",
            },
            Field {
                name: "gyro",
                ty: "?imu_stream_sensor",
            },
            Field {
                name: "mag",
                ty: "?imu_stream_sensor",
            },
        ],
    },
    Shape {
        name: "inventory",
        fields: &[
            Field {
                name: "devices",
                ty: "[json]",
            },
            Field {
                name: "robots",
                ty: "[json]",
            },
            Field {
                name: "activity",
                ty: "[json]",
            },
        ],
    },
    Shape {
        name: "journal",
        fields: &[
            Field {
                name: "entries",
                ty: "[journal_entry]",
            },
            Field {
                name: "cursor",
                ty: "?string",
            },
            Field {
                name: "older",
                ty: "?string",
            },
            Field {
                name: "next",
                ty: "?string",
            },
            Field {
                name: "truncated",
                ty: "bool",
            },
        ],
    },
    Shape {
        name: "journal_entry",
        fields: &[
            Field {
                name: "source",
                ty: "string",
            },
            Field {
                name: "ts_ms",
                ty: "u64",
            },
            Field {
                name: "unit",
                ty: "string",
            },
            Field {
                name: "ident",
                ty: "?string",
            },
            Field {
                name: "level",
                ty: "string",
            },
            Field {
                name: "text",
                ty: "string",
            },
        ],
    },
    Shape {
        name: "journal_units",
        fields: &[Field {
            name: "units",
            ty: "[string]",
        }],
    },
    Shape {
        name: "led_ask",
        fields: &[
            Field {
                name: "state",
                ty: "string",
            },
            Field {
                name: "source",
                ty: "string",
            },
            Field {
                name: "class",
                ty: "string",
            },
            Field {
                name: "priority",
                ty: "?u8",
            },
        ],
    },
    Shape {
        name: "led_queue_item",
        fields: &[
            Field {
                name: "animation",
                ty: "string",
            },
            Field {
                name: "source",
                ty: "string",
            },
            Field {
                name: "class",
                ty: "string",
            },
            Field {
                name: "priority",
                ty: "u8",
            },
            Field {
                name: "duration_ms",
                ty: "u64",
            },
        ],
    },
    Shape {
        name: "led_release",
        fields: &[Field {
            name: "released",
            ty: "bool",
        }],
    },
    Shape {
        name: "led_request",
        fields: &[
            Field {
                name: "showing",
                ty: "bool",
            },
            Field {
                name: "because",
                ty: "?string",
            },
        ],
    },
    Shape {
        name: "led_state",
        fields: &[
            Field {
                name: "name",
                ty: "string",
            },
            Field {
                name: "look",
                ty: "string",
            },
            Field {
                name: "shipped",
                ty: "string",
            },
            Field {
                name: "default",
                ty: "bool",
            },
        ],
    },
    Shape {
        name: "led_status",
        fields: &[
            Field {
                name: "state",
                ty: "string",
            },
            Field {
                name: "source",
                ty: "string",
            },
            Field {
                name: "class",
                ty: "string",
            },
            Field {
                name: "covered",
                ty: "?string",
            },
            Field {
                name: "waiting",
                ty: "[led_ask]",
            },
            Field {
                name: "queue",
                ty: "?[led_queue_item]",
            },
            Field {
                name: "brightness_pct",
                ty: "?u8",
            },
            Field {
                name: "leds",
                ty: "u64",
            },
            Field {
                name: "ceiling",
                ty: "?u64",
            },
            Field {
                name: "pixels",
                ty: "?[[u8]]",
            },
            Field {
                name: "animating",
                ty: "?bool",
            },
        ],
    },
    Shape {
        name: "log_entry",
        fields: &[
            Field {
                name: "source",
                ty: "string",
            },
            Field {
                name: "unit",
                ty: "string",
            },
            Field {
                name: "level",
                ty: "string",
            },
            Field {
                name: "text",
                ty: "string",
            },
        ],
    },
    Shape {
        name: "logs",
        fields: &[
            Field {
                name: "entries",
                ty: "[log_entry]",
            },
            Field {
                name: "roots_checked",
                ty: "[string]",
            },
            Field {
                name: "files_read",
                ty: "[string]",
            },
            Field {
                name: "older",
                ty: "?string",
            },
            Field {
                name: "next",
                ty: "?string",
            },
            Field {
                name: "truncated",
                ty: "bool",
            },
        ],
    },
    Shape {
        name: "nt4",
        fields: &[
            Field {
                name: "supported",
                ty: "bool",
            },
            Field {
                name: "mode",
                ty: "string",
            },
            Field {
                name: "server",
                ty: "?string",
            },
            Field {
                name: "connected_server",
                ty: "?string",
            },
            Field {
                name: "name",
                ty: "string",
            },
            Field {
                name: "period_ms",
                ty: "u32",
            },
            Field {
                name: "max_payload",
                ty: "u32",
            },
            Field {
                name: "connected",
                ty: "bool",
            },
            Field {
                name: "overridden",
                ty: "bool",
            },
            Field {
                name: "publish",
                ty: "[string]",
            },
            Field {
                name: "accept",
                ty: "[string]",
            },
            Field {
                name: "sent",
                ty: "?u64",
            },
            Field {
                name: "taken",
                ty: "?u64",
            },
            Field {
                name: "expired",
                ty: "?u64",
            },
            Field {
                name: "refused",
                ty: "?u64",
            },
            Field {
                name: "status",
                ty: "string",
            },
            Field {
                name: "reason",
                ty: "?string",
            },
        ],
    },
    Shape {
        name: "pipeline",
        fields: &[
            Field {
                name: "id",
                ty: "u32",
            },
            Field {
                name: "name",
                ty: "string",
            },
            Field {
                name: "preset",
                ty: "?string",
            },
            Field {
                name: "running",
                ty: "bool",
            },
            Field {
                name: "nodes",
                ty: "?u32",
            },
            Field {
                name: "socket",
                ty: "?string",
            },
            Field {
                name: "left_socket",
                ty: "?string",
            },
            Field {
                name: "right_socket",
                ty: "?string",
            },
            Field {
                name: "depth_mode",
                ty: "?string",
            },
            Field {
                name: "stereo_algorithm",
                ty: "?string",
            },
            Field {
                name: "upstream_pipeline",
                ty: "?string",
            },
        ],
    },
    Shape {
        name: "pipeline_active",
        fields: &[
            Field {
                name: "ok",
                ty: "?bool",
            },
            Field {
                name: "graph",
                ty: "string",
            },
            Field {
                name: "run_id",
                ty: "u64",
            },
            Field {
                name: "family",
                ty: "string",
            },
            Field {
                name: "tracked",
                ty: "bool",
            },
            Field {
                name: "pyramid_level",
                ty: "u8",
            },
            Field {
                name: "tag_size_m",
                ty: "f64",
            },
            Field {
                name: "socket",
                ty: "?string",
            },
            Field {
                name: "cameras",
                ty: "?[string]",
            },
            Field {
                name: "model_path",
                ty: "?string",
            },
            Field {
                name: "labels_path",
                ty: "?string",
            },
            Field {
                name: "confidence",
                ty: "?f64",
            },
            Field {
                name: "top_k",
                ty: "?u32",
            },
            Field {
                name: "accelerator",
                ty: "?string",
            },
            Field {
                name: "upstream_pipeline",
                ty: "?string",
            },
            Field {
                name: "depth_status",
                ty: "?string",
            },
        ],
    },
    Shape {
        name: "pipeline_catalog",
        fields: &[
            Field {
                name: "available",
                ty: "bool",
            },
            Field {
                name: "reason",
                ty: "?string",
            },
            Field {
                name: "count",
                ty: "?u64",
            },
            Field {
                name: "nodes",
                ty: "[json]",
            },
            Field {
                name: "next",
                ty: "?string",
            },
        ],
    },
    Shape {
        name: "pipeline_channels",
        fields: &[Field {
            name: "channels",
            ty: "[json]",
        }],
    },
    Shape {
        name: "pipeline_deleted",
        fields: &[
            Field {
                name: "ok",
                ty: "bool",
            },
            Field {
                name: "deleted",
                ty: "string",
            },
        ],
    },
    Shape {
        name: "pipeline_deployed",
        fields: &[
            Field {
                name: "ok",
                ty: "bool",
            },
            Field {
                name: "stored",
                ty: "?bool",
            },
            Field {
                name: "reason",
                ty: "?string",
            },
            Field {
                name: "diagnostics",
                ty: "?json",
            },
            Field {
                name: "graph",
                ty: "?string",
            },
            Field {
                name: "run_id",
                ty: "?u64",
            },
            Field {
                name: "family",
                ty: "?string",
            },
            Field {
                name: "tracked",
                ty: "?bool",
            },
            Field {
                name: "pyramid_level",
                ty: "?u8",
            },
            Field {
                name: "tag_size_m",
                ty: "?f64",
            },
            Field {
                name: "socket",
                ty: "?string",
            },
            Field {
                name: "model_path",
                ty: "?string",
            },
            Field {
                name: "labels_path",
                ty: "?string",
            },
            Field {
                name: "confidence",
                ty: "?f64",
            },
            Field {
                name: "top_k",
                ty: "?u32",
            },
            Field {
                name: "accelerator",
                ty: "?string",
            },
        ],
    },
    Shape {
        name: "pipeline_detections",
        fields: &[
            Field {
                name: "active",
                ty: "bool",
            },
            Field {
                name: "graph",
                ty: "?string",
            },
            Field {
                name: "run_id",
                ty: "?u64",
            },
            Field {
                name: "camera",
                ty: "?string",
            },
            Field {
                name: "apriltag_camera",
                ty: "?string",
            },
            Field {
                name: "family",
                ty: "?string",
            },
            Field {
                name: "tracked",
                ty: "?bool",
            },
            Field {
                name: "sequence",
                ty: "?u64",
            },
            Field {
                name: "timestamp_ns",
                ty: "?u64",
            },
            Field {
                name: "capture_ns",
                ty: "?u64",
            },
            Field {
                name: "ready_ns",
                ty: "?u64",
            },
            Field {
                name: "frame_width",
                ty: "?u64",
            },
            Field {
                name: "frame_height",
                ty: "?u64",
            },
            Field {
                name: "rate_hz",
                ty: "?f64",
            },
            Field {
                name: "pipeline_fps",
                ty: "?f64",
            },
            Field {
                name: "camera_fps",
                ty: "?f64",
            },
            Field {
                name: "latency_ms",
                ty: "?f64",
            },
            Field {
                name: "depth_status",
                ty: "?string",
            },
            Field {
                name: "at_ms",
                ty: "?u64",
            },
            Field {
                name: "detections",
                ty: "[json]",
            },
            Field {
                name: "poses",
                ty: "[json]",
            },
            Field {
                name: "robot_pose",
                ty: "?json",
            },
            Field {
                name: "map",
                ty: "?json",
            },
            Field {
                name: "depth",
                ty: "?json",
            },
            Field {
                name: "ml",
                ty: "?json",
            },
            Field {
                name: "features",
                ty: "?json",
            },
            Field {
                name: "mesh",
                ty: "?json",
            },
            Field {
                name: "cameras",
                ty: "?[json]",
            },
            Field {
                name: "runs",
                ty: "?[json]",
            },
        ],
    },
    Shape {
        name: "pipeline_graph",
        fields: &[
            Field {
                name: "name",
                ty: "string",
            },
            Field {
                name: "preset",
                ty: "?string",
            },
            Field {
                name: "document",
                ty: "json",
            },
        ],
    },
    Shape {
        name: "pipeline_heatmap",
        fields: &[
            Field {
                name: "active",
                ty: "bool",
            },
            Field {
                name: "graph",
                ty: "?string",
            },
            Field {
                name: "run_id",
                ty: "?u64",
            },
            Field {
                name: "family",
                ty: "?string",
            },
            Field {
                name: "heatmap",
                ty: "[json]",
            },
            Field {
                name: "run",
                ty: "?json",
            },
            Field {
                name: "telemetry",
                ty: "?json",
            },
            Field {
                name: "plan_explain",
                ty: "?json",
            },
        ],
    },
    Shape {
        name: "pipeline_list",
        fields: &[
            Field {
                name: "available",
                ty: "bool",
            },
            Field {
                name: "reason",
                ty: "?string",
            },
            Field {
                name: "pipelines",
                ty: "[pipeline]",
            },
            Field {
                name: "plugins",
                ty: "?[json]",
            },
            Field {
                name: "graphs",
                ty: "?[json]",
            },
            Field {
                name: "runs",
                ty: "?[json]",
            },
            Field {
                name: "active",
                ty: "?pipeline_active",
            },
            Field {
                name: "active_runs",
                ty: "?[pipeline_active]",
            },
            Field {
                name: "camera_socket",
                ty: "?string",
            },
        ],
    },
    Shape {
        name: "pipeline_mesh",
        fields: &[
            Field {
                name: "epoch",
                ty: "?u64",
            },
            Field {
                name: "seq",
                ty: "u64",
            },
            Field {
                name: "next",
                ty: "u64",
            },
            Field {
                name: "more",
                ty: "bool",
            },
            Field {
                name: "pieces",
                ty: "[json]",
            },
            Field {
                name: "submaps",
                ty: "[json]",
            },
            Field {
                name: "dropped",
                ty: "u64",
            },
        ],
    },
    Shape {
        name: "pipeline_patched",
        fields: &[
            Field {
                name: "ok",
                ty: "bool",
            },
            Field {
                name: "graph",
                ty: "string",
            },
            Field {
                name: "run_id",
                ty: "u64",
            },
            Field {
                name: "family",
                ty: "string",
            },
            Field {
                name: "tracked",
                ty: "bool",
            },
            Field {
                name: "pyramid_level",
                ty: "u8",
            },
            Field {
                name: "tag_size_m",
                ty: "f64",
            },
            Field {
                name: "model_path",
                ty: "?string",
            },
            Field {
                name: "labels_path",
                ty: "?string",
            },
            Field {
                name: "confidence",
                ty: "?f64",
            },
            Field {
                name: "top_k",
                ty: "?u32",
            },
            Field {
                name: "accelerator",
                ty: "?string",
            },
        ],
    },
    Shape {
        name: "pipeline_renamed",
        fields: &[
            Field {
                name: "ok",
                ty: "bool",
            },
            Field {
                name: "from",
                ty: "string",
            },
            Field {
                name: "to",
                ty: "string",
            },
        ],
    },
    Shape {
        name: "pipeline_stopped",
        fields: &[
            Field {
                name: "ok",
                ty: "bool",
            },
            Field {
                name: "stopped",
                ty: "?string",
            },
            Field {
                name: "run_id",
                ty: "?u64",
            },
        ],
    },
    Shape {
        name: "pipeline_tag_map",
        fields: &[
            Field {
                name: "ok",
                ty: "bool",
            },
            Field {
                name: "id",
                ty: "string",
            },
            Field {
                name: "name",
                ty: "string",
            },
            Field {
                name: "tag_size_m",
                ty: "f64",
            },
            Field {
                name: "field_length_m",
                ty: "f64",
            },
            Field {
                name: "field_width_m",
                ty: "f64",
            },
            Field {
                name: "tag_count",
                ty: "u64",
            },
            Field {
                name: "tags",
                ty: "[json]",
            },
            Field {
                name: "presets",
                ty: "[json]",
            },
            Field {
                name: "saved_maps",
                ty: "[json]",
            },
        ],
    },
    Shape {
        name: "pipeline_tags",
        fields: &[
            Field {
                name: "ok",
                ty: "bool",
            },
            Field {
                name: "name",
                ty: "string",
            },
            Field {
                name: "tags",
                ty: "[u32]",
            },
        ],
    },
    Shape {
        name: "pipeline_tap",
        fields: &[
            Field {
                name: "ok",
                ty: "bool",
            },
            Field {
                name: "graph",
                ty: "string",
            },
            Field {
                name: "run_id",
                ty: "u64",
            },
            Field {
                name: "node",
                ty: "u32",
            },
            Field {
                name: "port",
                ty: "string",
            },
            Field {
                name: "sample",
                ty: "?json",
            },
        ],
    },
    Shape {
        name: "pipeline_untap",
        fields: &[
            Field {
                name: "ok",
                ty: "bool",
            },
            Field {
                name: "graph",
                ty: "string",
            },
            Field {
                name: "run_id",
                ty: "u64",
            },
            Field {
                name: "node",
                ty: "u32",
            },
            Field {
                name: "port",
                ty: "string",
            },
        ],
    },
    Shape {
        name: "pipelines",
        fields: &[Field {
            name: "pipelines",
            ty: "[pipeline]",
        }],
    },
    Shape {
        name: "reading",
        fields: &[
            Field {
                name: "name",
                ty: "string",
            },
            Field {
                name: "value",
                ty: "string",
            },
        ],
    },
    Shape {
        name: "ring_set",
        fields: &[
            Field {
                name: "ok",
                ty: "bool",
            },
            Field {
                name: "resource",
                ty: "string",
            },
            Field {
                name: "count",
                ty: "u64",
            },
        ],
    },
    Shape {
        name: "settings",
        fields: &[
            Field {
                name: "theme",
                ty: "string",
            },
            Field {
                name: "keep_last",
                ty: "u32",
            },
            Field {
                name: "security",
                ty: "bool",
            },
            Field {
                name: "channel",
                ty: "string",
            },
            Field {
                name: "brightness",
                ty: "?u8",
            },
        ],
    },
    Shape {
        name: "slot_install",
        fields: &[
            Field {
                name: "slot",
                ty: "string",
            },
            Field {
                name: "next",
                ty: "u64",
            },
            Field {
                name: "total",
                ty: "u64",
            },
            Field {
                name: "max_chunk",
                ty: "u64",
            },
            Field {
                name: "done",
                ty: "bool",
            },
            Field {
                name: "restarting",
                ty: "bool",
            },
        ],
    },
    Shape {
        name: "snapshot",
        fields: &[
            Field {
                name: "version",
                ty: "string",
            },
            Field {
                name: "mode",
                ty: "string",
            },
            Field {
                name: "topics",
                ty: "json",
            },
        ],
    },
    Shape {
        name: "support_logs",
        fields: &[
            Field {
                name: "path",
                ty: "string",
            },
            Field {
                name: "lines",
                ty: "[string]",
            },
            Field {
                name: "text",
                ty: "string",
            },
            Field {
                name: "truncated",
                ty: "?bool",
            },
        ],
    },
];

/// The call of this name, if the API has one.
pub fn call(name: &str) -> Option<&'static Call> {
    CALLS.iter().find(|c| c.name == name)
}

/// The shape of this name, if the API has one.
pub fn shape(name: &str) -> Option<&'static Shape> {
    SHAPES.iter().find(|s| s.name == name)
}
