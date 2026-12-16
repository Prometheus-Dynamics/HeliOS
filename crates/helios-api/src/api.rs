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

/// Every call, in the description's order.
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
        name: "calibration.start",
        module: Module::Calibration,
        summary: "Starts a calibration session on `camera` (a stream like `cam0.isp1`, or a camera, whose stream the tag graph uses is taken; empty: the first camera) for `target` (eidos:calibration_target: kind chessboard, charuco or tags, and its sizes); lens auto, pinhole or fisheye; capture manual or auto. Stops the session before. Answers the camera's frame size (a calibration is for one size). Eidos docs/calibration-session.md has the payloads",
        args: &[
            Arg {
                name: "camera",
                ty: "string",
                default: Some(""),
            },
            Arg {
                name: "target",
                ty: "json",
                default: None,
            },
            Arg {
                name: "lens",
                ty: "string",
                default: Some("auto"),
            },
            Arg {
                name: "capture",
                ty: "string",
                default: Some("manual"),
            },
            Arg {
                name: "preview",
                ty: "bool",
                default: Some("false"),
            },
        ],
        ok: "calibration_session",
    },
    Call {
        name: "calibration.frames",
        module: Module::Calibration,
        summary: "The newest frame's state (timestamp, corners, detected, acceptable, accepted, reason, views, coverage, tilt spread, solving, and `kept`: every kept view's id, tag, corner count, tilt and frame timestamp_ns) and the last solve's result; ask again for the next. The calibration topic carries each one as it comes",
        args: &[Arg {
            name: "session",
            ty: "string",
            default: Some(""),
        }],
        ok: "calibration_frames",
    },
    Call {
        name: "calibration.capture",
        module: Module::Calibration,
        summary: "Keeps the next frame's views (capture manual); the answer is that frame's message, as calibration.frames gives it: `accepted` with its `view_id`, or the `reason` none was kept",
        args: &[Arg {
            name: "session",
            ty: "string",
            default: Some(""),
        }],
        ok: "json",
    },
    Call {
        name: "calibration.drop_views",
        module: Module::Calibration,
        summary: "Drops the kept views `views` (their ids)",
        args: &[
            Arg {
                name: "session",
                ty: "string",
                default: Some(""),
            },
            Arg {
                name: "views",
                ty: "[u32]",
                default: None,
            },
        ],
        ok: "calibration_dropped",
    },
    Call {
        name: "calibration.view",
        module: Module::Calibration,
        summary: "One kept view's corners as it was kept and reprojected through the last solve that fitted it, with the preview image of its frame, paired by `timestamp_ns`",
        args: &[
            Arg {
                name: "session",
                ty: "string",
                default: Some(""),
            },
            Arg {
                name: "view_id",
                ty: "u32",
                default: None,
            },
        ],
        ok: "calibration_view",
    },
    Call {
        name: "calibration.reset",
        module: Module::Calibration,
        summary: "Drops every kept view",
        args: &[Arg {
            name: "session",
            ty: "string",
            default: Some(""),
        }],
        ok: "null",
    },
    Call {
        name: "calibration.solve",
        module: Module::Calibration,
        summary: "Solves the kept views and gives the result: the report (pass, reasons, lens, intrinsics, errors, coverage, tilt) and the calibration when it fitted",
        args: &[Arg {
            name: "session",
            ty: "string",
            default: Some(""),
        }],
        ok: "json",
    },
    Call {
        name: "calibration.save",
        module: Module::Calibration,
        summary: "Saves the last solve's calibration (eidos:camera_calibration) on /data for its stream and resolution, and runs the tag graph again with it when it reads that stream; a solve that failed its checks only with `force`",
        args: &[
            Arg {
                name: "session",
                ty: "string",
                default: Some(""),
            },
            Arg {
                name: "force",
                ty: "bool",
                default: Some("false"),
            },
        ],
        ok: "calibration_saved",
    },
    Call {
        name: "calibration.get",
        module: Module::Calibration,
        summary: "A saved calibration (eidos:camera_calibration) of `camera` (a stream or a camera) at `width` x `height` (0 and 0: the newest); with none saved, the board's nominal lens for that camera, `nominal` true, at its size or scaled to one of the same aspect",
        args: &[
            Arg {
                name: "camera",
                ty: "string",
                default: Some(""),
            },
            Arg {
                name: "width",
                ty: "u32",
                default: Some("0"),
            },
            Arg {
                name: "height",
                ty: "u32",
                default: Some("0"),
            },
        ],
        ok: "calibration_file",
    },
    Call {
        name: "calibration.put",
        module: Module::Calibration,
        summary: "Imports a calibration (eidos:camera_calibration: `lens` pinhole or fisheye, `fx`, `fy`, `cx`, `cy`, `skew`, `k1` to `k6`, `p1`, `p2`, and `uncertainty` and `prior` as a solve gives them) of `camera` (a stream or a camera) for `width` x `height`: checked (focal lengths over 0, the principal point inside the image, no other field), stored as calibration.save stores a solve's, and the tag graph runs again with it when it reads that stream",
        args: &[
            Arg {
                name: "camera",
                ty: "string",
                default: Some(""),
            },
            Arg {
                name: "width",
                ty: "u32",
                default: None,
            },
            Arg {
                name: "height",
                ty: "u32",
                default: None,
            },
            Arg {
                name: "calibration",
                ty: "json",
                default: None,
            },
        ],
        ok: "calibration_saved",
    },
    Call {
        name: "camera.mount.get",
        module: Module::Calibration,
        summary: "Where `camera` (a stream or a camera; empty: the first) sits on the robot, as camera.mount.set keeps it; `transform` null before one is set; `for_now` the one set with `keep` false, which is over it",
        args: &[Arg {
            name: "camera",
            ty: "string",
            default: Some(""),
        }],
        ok: "camera_mount",
    },
    Call {
        name: "camera.mount.set",
        module: Module::Calibration,
        summary: "Keeps where `camera` sits on the robot, on /data beside its calibrations: `transform` is rig_from_camera (eidos:camera_extrinsics), the camera's optical frame (x right, y down, z forward) in the robot's frame, as {translation: {x, y, z} in metres, rotation: {w, x, y, z} a quaternion, made unit length}. The tag graph that reads that stream takes it as its extrinsics at once. With `keep` false it holds until the board's software restarts and nothing is written; without a `transform` the kept one is back",
        args: &[
            Arg {
                name: "camera",
                ty: "string",
                default: Some(""),
            },
            Arg {
                name: "transform",
                ty: "json",
                default: Some("{}"),
            },
            Arg {
                name: "keep",
                ty: "bool",
                default: Some("true"),
            },
        ],
        ok: "camera_mount",
    },
    Call {
        name: "calibration.stop",
        module: Module::Calibration,
        summary: "Ends the calibration session",
        args: &[Arg {
            name: "session",
            ty: "string",
            default: Some(""),
        }],
        ok: "calibration_stopped",
    },
    Call {
        name: "board.ring.set",
        module: Module::Hardware,
        summary: "Sets the board's light ring, one [r, g, b, w] per pixel (1 to 256 pixels): the LED state `custom`, for `hold_s` seconds (0: until led.release)",
        args: &[
            Arg {
                name: "pixels",
                ty: "[[u8]]",
                default: None,
            },
            Arg {
                name: "resource",
                ty: "string",
                default: Some(""),
            },
            Arg {
                name: "hold_s",
                ty: "u32",
                default: Some("60"),
            },
            Arg {
                name: "id",
                ty: "string",
                default: Some(""),
            },
        ],
        ok: "ring_set",
    },
    Call {
        name: "led.states",
        module: Module::Hardware,
        summary: "Every LED state: its look, as it is and as the image ships it",
        args: &[],
        ok: "[led_state]",
    },
    Call {
        name: "led.state.set",
        module: Module::Hardware,
        summary: "Changes a state's look and keeps it. A look is Lemnos's pattern text: a shape (solid, blink, chase, breathe, fade, bloom, comet, halves, off), its #rrggbb colours, then period=MS, brightness=0..255, tail=LEDS",
        args: &[
            Arg {
                name: "name",
                ty: "string",
                default: None,
            },
            Arg {
                name: "look",
                ty: "string",
                default: None,
            },
        ],
        ok: "led_state",
    },
    Call {
        name: "led.state.restore",
        module: Module::Hardware,
        summary: "Gives a state back the look the image ships",
        args: &[Arg {
            name: "name",
            ty: "string",
            default: None,
        }],
        ok: "led_state",
    },
    Call {
        name: "led.request",
        module: Module::Hardware,
        summary: "Shows a state over the board's own for `hold_s` seconds (0: until led.release); `level` is how bright `illuminate` is, in percent",
        args: &[
            Arg {
                name: "state",
                ty: "string",
                default: None,
            },
            Arg {
                name: "level",
                ty: "f64",
                default: Some("100"),
            },
            Arg {
                name: "hold_s",
                ty: "u32",
                default: Some("60"),
            },
        ],
        ok: "led_request",
    },
    Call {
        name: "led.release",
        module: Module::Hardware,
        summary: "Ends what led.request or board.ring.set asked for",
        args: &[],
        ok: "led_release",
    },
    Call {
        name: "led.status",
        module: Module::Hardware,
        summary: "What the light ring shows, who asked for it, what covers it and what waits",
        args: &[],
        ok: "led_status",
    },
    Call {
        name: "board.power_switch.set",
        module: Module::Hardware,
        summary: "Turns a power switch of the board on or off",
        args: &[
            Arg {
                name: "resource",
                ty: "string",
                default: None,
            },
            Arg {
                name: "on",
                ty: "bool",
                default: None,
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
        name: "camera.publisher.alias",
        module: Module::Nt4,
        summary: "A second /CameraPublisher/<name> entry for a camera (`camera`: its Styx id, or its device such as cam0), with the board entry's fields and its streams on that camera's preview; an empty `camera` drops it. While it stands, the stream port also serves that camera's stream at its root to a request whose Host is <name>.local. Kept across a restart. Answers every alias",
        args: &[
            Arg {
                name: "name",
                ty: "string",
                default: None,
            },
            Arg {
                name: "camera",
                ty: "string",
                default: Some(""),
            },
        ],
        ok: "[camera_alias]",
    },
    Call {
        name: "board.nt4.get",
        module: Module::Nt4,
        summary: "The board's NetworkTables 4 link",
        args: &[Arg {
            name: "id",
            ty: "string",
            default: Some(""),
        }],
        ok: "nt4",
    },
    Call {
        name: "board.nt4.set",
        module: Module::Nt4,
        summary: "Changes the NetworkTables 4 link; an argument left out (empty or 0) is left as it is, `team` (1 to 25599) gives the server when `server` is left out, `off` switches client mode off (not with a server or team), and a set that changes nothing is refused",
        args: &[
            Arg {
                name: "server",
                ty: "string",
                default: Some(""),
            },
            Arg {
                name: "team",
                ty: "u64",
                default: Some("0"),
            },
            Arg {
                name: "name",
                ty: "string",
                default: Some(""),
            },
            Arg {
                name: "period_ms",
                ty: "u32",
                default: Some("0"),
            },
            Arg {
                name: "max_payload",
                ty: "u32",
                default: Some("0"),
            },
            Arg {
                name: "publish",
                ty: "[string]",
                default: Some("[]"),
            },
            Arg {
                name: "accept",
                ty: "[string]",
                default: Some("[]"),
            },
            Arg {
                name: "off",
                ty: "bool",
                default: Some("false"),
            },
            Arg {
                name: "id",
                ty: "string",
                default: Some(""),
            },
        ],
        ok: "nt4",
    },
    Call {
        name: "board.nt4.reset",
        module: Module::Nt4,
        summary: "Puts the NetworkTables 4 link back to the image's settings",
        args: &[Arg {
            name: "id",
            ty: "string",
            default: Some(""),
        }],
        ok: "nt4",
    },
    Call {
        name: "board.hostname.get",
        module: Module::Hostname,
        summary: "The board's network name",
        args: &[Arg {
            name: "id",
            ty: "string",
            default: Some(""),
        }],
        ok: "hostname",
    },
    Call {
        name: "board.hostname.set",
        module: Module::Hostname,
        summary: "Changes the board's network name (one DNS label); an empty name gives back the name it had from its image",
        args: &[
            Arg {
                name: "name",
                ty: "string",
                default: Some(""),
            },
            Arg {
                name: "id",
                ty: "string",
                default: Some(""),
            },
        ],
        ok: "hostname",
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
        name: "board.files.roots",
        module: Module::Files,
        summary: "The file roots the board offers",
        args: &[],
        ok: "file_roots",
    },
    Call {
        name: "board.files.list",
        module: Module::Files,
        summary: "A directory's entries, directories first",
        args: &[
            Arg {
                name: "root",
                ty: "string",
                default: None,
            },
            Arg {
                name: "path",
                ty: "string",
                default: Some(""),
            },
        ],
        ok: "file_list",
    },
    Call {
        name: "board.files.read",
        module: Module::Files,
        summary: "A text file (up to 256 KiB)",
        args: &[
            Arg {
                name: "root",
                ty: "string",
                default: None,
            },
            Arg {
                name: "path",
                ty: "string",
                default: None,
            },
        ],
        ok: "file_text",
    },
    Call {
        name: "board.files.write",
        module: Module::Files,
        summary: "Writes a text file (up to 256 KiB) under a writable root",
        args: &[
            Arg {
                name: "root",
                ty: "string",
                default: None,
            },
            Arg {
                name: "path",
                ty: "string",
                default: None,
            },
            Arg {
                name: "text",
                ty: "string",
                default: None,
            },
        ],
        ok: "file_written",
    },
    Call {
        name: "board.files.mkdir",
        module: Module::Files,
        summary: "Makes a directory and its parents",
        args: &[
            Arg {
                name: "root",
                ty: "string",
                default: None,
            },
            Arg {
                name: "path",
                ty: "string",
                default: None,
            },
        ],
        ok: "null",
    },
    Call {
        name: "board.files.remove",
        module: Module::Files,
        summary: "Removes a file or a directory with what it holds (never the root)",
        args: &[
            Arg {
                name: "root",
                ty: "string",
                default: None,
            },
            Arg {
                name: "path",
                ty: "string",
                default: None,
            },
        ],
        ok: "null",
    },
    Call {
        name: "board.files.rename",
        module: Module::Files,
        summary: "Renames or moves an entry within a root",
        args: &[
            Arg {
                name: "root",
                ty: "string",
                default: None,
            },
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
        ok: "null",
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
        name: "board.clock.peers",
        module: Module::Hardware,
        summary: "This board's clock against each peer it hears (docs/two-board-sync.md): at `at_ns` on this board's CLOCK_MONOTONIC, `offset_ns` (this board's clock less the peer's) with its sigma, the drift in ppb with its sigma, the method it leans on (ptp, orion_exchange, gyro, visual; null when none is fresh), and each method's accepted and refused measurements",
        args: &[],
        ok: "[clock_peer]",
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
    Call {
        name: "board.diagnostics.capture",
        module: Module::Diagnostics,
        summary: "Captures the board's state now, read only (each part within its own time limit, secrets scrubbed) into one archive with a manifest and SHA-256 sums; `journal_seconds` is how far back the journal goes. Answers the archive's name, size and hash and each part's outcome; the newest few captures are kept",
        args: &[Arg {
            name: "journal_seconds",
            ty: "u64",
            default: Some("600"),
        }],
        ok: "diagnostics_capture",
    },
    Call {
        name: "board.diagnostics.fetch",
        module: Module::Diagnostics,
        summary: "A piece of a capture's archive: `length` bytes (at most 48000) from `offset`, as base64, with the archive's size and SHA-256 so the client checks the whole",
        args: &[
            Arg {
                name: "name",
                ty: "string",
                default: None,
            },
            Arg {
                name: "offset",
                ty: "u64",
                default: Some("0"),
            },
            Arg {
                name: "length",
                ty: "u64",
                default: Some("48000"),
            },
        ],
        ok: "diagnostics_piece",
    },
    Call {
        name: "addon.list",
        module: Module::Addons,
        summary: "Every installed add-on: name, title, version, previous, state (running, starting, starting_late, stopped, failed, needs_update) and why, page (described, web, none), url, page_sha256, interfaces met, claims assigned, content, signed_by (the owner of the key that signed it), account, takes_cameras, cameras, sizes, warnings",
        args: &[],
        ok: "json",
    },
    Call {
        name: "addon.keys",
        module: Module::Addons,
        summary: "The keys this board trusts for add-ons: {keys: [{id, public_key, owner, added}]}, `added` those its users added and the rest the image's. With the security switch on the board takes only a package one of them signed; off, any",
        args: &[],
        ok: "json",
    },
    Call {
        name: "addon.keys.add",
        module: Module::Addons,
        summary: "Has the board trust a key for add-ons: an Ed25519 public key as 64 hex digits, and whose it is. Answers addon.keys. With the security switch on, an operator's alone",
        args: &[
            Arg {
                name: "public_key",
                ty: "string",
                default: None,
            },
            Arg {
                name: "owner",
                ty: "string",
                default: None,
            },
        ],
        ok: "json",
    },
    Call {
        name: "addon.keys.remove",
        module: Module::Addons,
        summary: "Takes back a key addon.keys.add gave. Answers addon.keys. With the security switch on, an operator's alone; an add-on that key alone vouched for stops",
        args: &[Arg {
            name: "public_key",
            ty: "string",
            default: None,
        }],
        ok: "json",
    },
    Call {
        name: "addon.upload",
        module: Module::Addons,
        summary: "One chunk (at most 40,000 bytes decoded) of a package, at `offset` of `total` bytes, into staging under its sha256: {next, total, done}; an offset that is not `next` answers `next` without writing",
        args: &[
            Arg {
                name: "sha256",
                ty: "string",
                default: None,
            },
            Arg {
                name: "offset",
                ty: "u64",
                default: Some("0"),
            },
            Arg {
                name: "total",
                ty: "u64",
                default: None,
            },
            Arg {
                name: "data_base64",
                ty: "string",
                default: None,
            },
        ],
        ok: "json",
    },
    Call {
        name: "addon.install",
        module: Module::Addons,
        summary: "Checks the uploaded package whole (signature, hashes, manifest, interfaces) and installs it, keeping the add-on's state, settings and claims; a new add-on is enabled. A refusal changes nothing and says why",
        args: &[Arg {
            name: "sha256",
            ty: "string",
            default: None,
        }],
        ok: "json",
    },
    Call {
        name: "addon.enable",
        module: Module::Addons,
        summary: "Starts an add-on, now and at every boot",
        args: &[Arg {
            name: "name",
            ty: "string",
            default: None,
        }],
        ok: "json",
    },
    Call {
        name: "addon.disable",
        module: Module::Addons,
        summary: "Stops an add-on, now and at every boot",
        args: &[Arg {
            name: "name",
            ty: "string",
            default: None,
        }],
        ok: "json",
    },
    Call {
        name: "addon.remove",
        module: Module::Addons,
        summary: "Stops and removes an add-on, its names, content and claims; its state is kept unless `keep_state` is false",
        args: &[
            Arg {
                name: "name",
                ty: "string",
                default: None,
            },
            Arg {
                name: "keep_state",
                ty: "bool",
                default: Some("true"),
            },
        ],
        ok: "json",
    },
    Call {
        name: "addon.rollback",
        module: Module::Addons,
        summary: "Returns an add-on to its previous version (the one kept), and keeps the other as previous",
        args: &[Arg {
            name: "name",
            ty: "string",
            default: None,
        }],
        ok: "json",
    },
    Call {
        name: "addon.verify",
        module: Module::Addons,
        summary: "Checks the installed tree against its signed hashes and the kept signature: {ok, bad: [path]}",
        args: &[Arg {
            name: "name",
            ty: "string",
            default: None,
        }],
        ok: "json",
    },
    Call {
        name: "addon.logs",
        module: Module::Addons,
        summary: "The newest journal lines of an add-on's processes (one `instance`, or all): {text}",
        args: &[
            Arg {
                name: "name",
                ty: "string",
                default: None,
            },
            Arg {
                name: "instance",
                ty: "string",
                default: Some(""),
            },
            Arg {
                name: "lines",
                ty: "u32",
                default: Some("200"),
            },
        ],
        ok: "json",
    },
    Call {
        name: "addon.describe",
        module: Module::Addons,
        summary: "An add-on's page (page.toml as JSON), page_sha256, the calls it offers with their policy, its settings' declarations and its URL, from the installed tree, running or not",
        args: &[Arg {
            name: "name",
            ty: "string",
            default: None,
        }],
        ok: "json",
    },
    Call {
        name: "addon.call",
        module: Module::Addons,
        summary: "Runs one of an add-on's own calls (`call`, as its page declares it, with `args` of its arguments by name) and answers its JSON, null for none: for a client that cannot reach the add-on's own Orion resource",
        args: &[
            Arg {
                name: "name",
                ty: "string",
                default: None,
            },
            Arg {
                name: "call",
                ty: "string",
                default: None,
            },
            Arg {
                name: "args",
                ty: "json",
                default: Some("{}"),
            },
        ],
        ok: "json",
    },
    Call {
        name: "addon.icon",
        module: Module::Addons,
        summary: "The installed version's icon (`variant` light, or dark for `icon-dark`): `{type, sha256, data_base64}`, type svg or png; addon.list gives each add-on's `icon` and `icon_dark` as `{type, sha256}` or null, so a client fetches only when the hash changes",
        args: &[
            Arg {
                name: "name",
                ty: "string",
                default: None,
            },
            Arg {
                name: "variant",
                ty: "string",
                default: Some("light"),
            },
        ],
        ok: "addon_icon",
    },
    Call {
        name: "addon.settings.get",
        module: Module::Addons,
        summary: "An add-on's settings: each declaration and its value",
        args: &[Arg {
            name: "name",
            ty: "string",
            default: None,
        }],
        ok: "json",
    },
    Call {
        name: "addon.settings.set",
        module: Module::Addons,
        summary: "Sets settings (`values`: key to value), each checked against its declaration; one bad value refuses the whole set",
        args: &[
            Arg {
                name: "name",
                ty: "string",
                default: None,
            },
            Arg {
                name: "values",
                ty: "json",
                default: None,
            },
        ],
        ok: "json",
    },
    Call {
        name: "addon.claims.get",
        module: Module::Addons,
        summary: "The claims of one add-on (or all): add-on, name, kind, prefer, exact, needed, value, met, holder",
        args: &[Arg {
            name: "name",
            ty: "string",
            default: Some(""),
        }],
        ok: "json",
    },
    Call {
        name: "addon.claims.set",
        module: Module::Addons,
        summary: "The user's choice for a claim: a new `value` (null: its preferred one), or `take` it from the add-on holding it, whose claim becomes unmet",
        args: &[
            Arg {
                name: "name",
                ty: "string",
                default: None,
            },
            Arg {
                name: "claim",
                ty: "string",
                default: None,
            },
            Arg {
                name: "value",
                ty: "json",
                default: Some("null"),
            },
            Arg {
                name: "take",
                ty: "bool",
                default: Some("false"),
            },
        ],
        ok: "json",
    },
    Call {
        name: "addon.cameras.set",
        module: Module::Addons,
        summary: "The cameras an add-on holds, all of them (`cameras`: ids as Styx's list gives them): while it is enabled, only it may change their mode and controls, and everyone still reads their frames. One that another add-on held moves to this one; an empty list gives them back",
        args: &[
            Arg {
                name: "name",
                ty: "string",
                default: None,
            },
            Arg {
                name: "cameras",
                ty: "[string]",
                default: None,
            },
        ],
        ok: "json",
    },
    Call {
        name: "addon.nt4.set",
        module: Module::Addons,
        summary: "An add-on's NetworkTables rules (`publish`, `accept`, as nt4.publish and nt4.accept write them), each under a table it holds by claim; a publish rule not marked `*` (sent as it changes) waits for the gateway's period, so `on_period` names its `topic:field` with the reason",
        args: &[
            Arg {
                name: "name",
                ty: "string",
                default: None,
            },
            Arg {
                name: "publish",
                ty: "[string]",
                default: Some("[]"),
            },
            Arg {
                name: "accept",
                ty: "[string]",
                default: Some("[]"),
            },
            Arg {
                name: "on_period",
                ty: "json",
                default: Some("{}"),
            },
        ],
        ok: "json",
    },
];

/// Every update topic.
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
        name: "calibration:*",
        module: Module::Calibration,
        data: "calibration_update",
    },
    Topic {
        name: "imu:*",
        module: Module::Imu,
        data: "imu_batch",
    },
    Topic {
        name: "led",
        module: Module::Hardware,
        data: "led_status",
    },
    Topic {
        name: "pipelines",
        module: Module::Vision,
        data: "pipelines",
    },
    Topic {
        name: "addons",
        module: Module::Addons,
        data: "json",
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
