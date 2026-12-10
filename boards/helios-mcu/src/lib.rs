//! Shared `#![no_std]` firmware core for all 5 Waveshare ESP32 boards (`ESP32-P4`,
//! `ESP32-S3-LCD-3.16`, `ESP32-S3-LCD-1.47B`, `ESP32-C5-LCD-1.47`, `ESP32-C3-LCD-1.47`).
//!
//! Default features stay 100% HAL-agnostic (`x86_64` host-testable):
//! - [`dashboard`]: responsive Device Stats (graphs + values), 3D AR pose overlays, and Eidos
//!   Stretch-Ladder UI supporting Compact (`172x320` BE), Tall (`320x820` LE), and Tablet
//!   (`800x1280` LE) screens.
//! - [`vision`]: shared `TrackedTagDetector::new_fast` Stretch-Ladder benchmark runner, live
//!   moving fiducial scene engine, BTC4 wire framing, and `TagObservation` conversion.
//! - [`esp`]: opt-in ESP-HAL board adapters (`EspClock`, `St7789DmaBlitter`, `St7789Screen`, `Ws2812Rmt`,
//!   `UsbSerialJtag`, `apply_waveshare_glass_tuning`) enabled per-board via Cargo features.
//! - [`board`] and [`run`]: what a board hands the core ([`Board`], [`Screen`]) and the main loop that drives
//!   it. A board crate brings its hardware up and calls [`run`].
//!
//! The optional modules are Cargo features a board crate turns on: `screen` (the dashboard on the board's
//! screen), `vision` (the pipeline) and `camera` (the board's camera, which the pipeline then runs on:
//! [`camera`]). [`MODULES`] is the board API's modules a build serves.
//! - [`orion`]: the board as an Orion device on its USB serial port, serving the board API's calls and topics;
//!   [`log`]: the board's log, kept in memory and served through those calls ([`log!`]).

#![no_std]

extern crate alloc;
#[cfg(test)]
extern crate std;

pub mod api;
pub mod board;
#[cfg(feature = "vision")]
pub mod camera;
pub mod dashboard;
pub mod imu;
pub mod esp;
pub mod json;
pub mod log;
pub mod node_proto;
pub mod orion;
pub mod panic_record;
pub mod run;
pub mod serial;
pub mod slots;
pub mod stored;
pub mod vision;

pub use board::{Attitude, Board, HardwareSpec, HeapUse, Screen};
#[cfg(feature = "vision")]
pub use camera::{Camera, FrameShape, Pixels};
pub use orion::{Identity, OrionLink, SerialPort};
#[cfg(feature = "vision")]
pub use run::Vision;
pub use run::{Executor, Memory, Modules, run};
pub use stored::SettingsStore;

/// The board API's modules this build serves, in the description's order: what `/v1/info` and the board's
/// Orion resource report.
#[cfg(feature = "vision")]
pub const MODULES: &[api::Module] = &[
    api::Module::Core,
    api::Module::Board,
    api::Module::Slots,
    api::Module::Camera,
    api::Module::Vision,
    api::Module::Imu,
];
#[cfg(not(feature = "vision"))]
pub const MODULES: &[api::Module] = &[
    api::Module::Core,
    api::Module::Board,
    api::Module::Slots,
    api::Module::Imu,
];

/// The most bytes of settings a board keeps ([`SettingsStore::store`]): a user's choices as JSON, with its IMU's
/// calibration (two sensors' twelve `<sensor>_cal_*` values take about 900).
pub const SETTINGS_STORED_MAX: usize = 1536;

/// The firmware modules this build has on, for the boot log (`screen,vision,camera`; `-` for none).
pub fn module_names() -> &'static str {
    match (
        cfg!(feature = "screen"),
        cfg!(feature = "vision"),
        cfg!(feature = "camera"),
    ) {
        (true, true, true) => "screen,vision,camera",
        (false, true, true) => "vision,camera",
        (true, true, false) => "screen,vision",
        (true, false, _) => "screen",
        (false, true, false) => "vision",
        (false, false, _) => "-",
    }
}

/// Active width of the 1.47" portrait ST7789 panels.
pub const PANEL_WIDTH: u16 = 172;

/// Active height of the 1.47" portrait ST7789 panels.
pub const PANEL_HEIGHT: u16 = 320;

/// Monotonic microsecond clock supplied by the board HAL.
pub trait Clock {
    /// Current monotonic timestamp in microseconds.
    fn now_us(&self) -> u64;
}

/// The firmware's version, by HeliOS's version rule (`<release>-dev.<count>+<commit>`), given at build time as
/// `HELIOS_VERSION`. A build that gives none says `unversioned`.
pub const FW_VERSION: &str = match option_env!("HELIOS_VERSION") {
    Some(version) => version,
    None => "unversioned",
};

/// The board's app descriptor (`esp_app_desc_t`), for its `main.rs` in place of `esp_app_desc!()`: the version is
/// the firmware's ([`FW_VERSION`]) rather than the crate's (`0.1.0`), so `board.slots` names what each slot holds;
/// the project name stays the board's crate, which an install checks ([`slots::Install`]). The field holds 32
/// bytes: a longer version (a bench build's) is cut there, and `board.slots` gives the running slot's in full.
#[macro_export]
macro_rules! app_desc {
    () => {
        esp_bootloader_esp_idf::esp_app_desc!(
            $crate::FW_VERSION,
            env!("CARGO_PKG_NAME"),
            esp_bootloader_esp_idf::BUILD_TIME,
            esp_bootloader_esp_idf::BUILD_DATE,
            esp_bootloader_esp_idf::ESP_IDF_COMPATIBLE_VERSION,
            esp_bootloader_esp_idf::MMU_PAGE_SIZE,
            0,
            u16::MAX,
            esp_bootloader_esp_idf::SECURE_VERSION
        );
    };
}

/// One second's telemetry: what the loop measured, published as the API's `board_fast` data
/// ([`Telemetry::board_fast_json`]) and listed as readings in `controller.status` ([`Telemetry::readings`]).
pub struct Telemetry<'a> {
    pub seq: u32,
    pub fps_x10: u32,
    pub avg_us: u32,
    pub p50_us: u32,
    pub p90_us: u32,
    pub p99_us: u32,
    pub max_us: u32,
    pub tags: usize,
    pub heap_used_kb: usize,
    pub heap_free_kb: usize,
    pub sram_free_kb: Option<usize>,
    pub psram_free_kb: Option<usize>,
    pub temp_c_x10: Option<i16>,
    /// Roll, pitch and yaw in tenths of a degree, from the IMU's fused readings.
    pub imu_euler_x10: Option<(i16, i16, i16)>,
    pub uptime_s: u32,
    /// The camera the pipeline reads (`virtual` for the rendered scene).
    pub camera: &'a str,
    /// Optional pipeline summary (`(active, graph_name, family, frame_w, frame_h)`).
    pub pipeline_info: Option<(bool, &'a str, &'a str, u16, u16)>,
}

#[inline]
fn push_u32_num(out: &mut alloc::string::String, v: u32) {
    let mut buf = core::fmt::NumBuffer::new();
    out.push_str(v.format_into(&mut buf));
}

#[inline]
fn push_usize_num(out: &mut alloc::string::String, v: usize) {
    let mut buf = core::fmt::NumBuffer::new();
    out.push_str(v.format_into(&mut buf));
}

#[inline]
fn push_u64_num(out: &mut alloc::string::String, v: u64) {
    let mut buf = core::fmt::NumBuffer::new();
    out.push_str(v.format_into(&mut buf));
}

/// `x10` tenths as a decimal (`-12.3`), formatted via stack `NumBuffer` with zero `core::fmt` dispatch.
pub(crate) fn push_tenths(out: &mut alloc::string::String, x10: i32) {
    if x10 < 0 {
        out.push('-');
    }
    let abs = x10.unsigned_abs();
    push_u32_num(out, abs / 10);
    out.push('.');
    out.push((b'0' + (abs % 10) as u8) as char);
}

/// `us` microseconds as milliseconds with two decimals.
pub(crate) fn push_ms(out: &mut alloc::string::String, us: u32) {
    push_u32_num(out, us / 1000);
    out.push('.');
    let frac = (us % 1000) / 10;
    out.push((b'0' + (frac / 10) as u8) as char);
    out.push((b'0' + (frac % 10) as u8) as char);
}

/// `milli` thousandths as a decimal number with three digits (e.g. `-1234` -> `-1.234`), without
/// pulling in `core::fmt::float` bloat on RV32IMC.
#[cfg(feature = "vision")]
pub(crate) fn push_milli(out: &mut alloc::string::String, milli: i32) {
    if milli < 0 {
        out.push('-');
    }
    let abs = milli.unsigned_abs();
    push_u32_num(out, abs / 1000);
    out.push('.');
    let frac = abs % 1000;
    out.push((b'0' + (frac / 100) as u8) as char);
    out.push((b'0' + ((frac / 10) % 10) as u8) as char);
    out.push((b'0' + (frac % 10) as u8) as char);
}

impl Telemetry<'_> {
    /// The API's `board_fast` shape: `ts_ms`, `live`, `imu`, `scalars` (the numbers), `pipeline`.
    pub fn board_fast_json(&self, ts_ms: u64) -> alloc::string::String {
        let mut out = alloc::string::String::with_capacity(512);
        out.push_str("{\"ts_ms\":");
        push_u64_num(&mut out, ts_ms);
        out.push_str(",\"live\":true,\"imu\":{\"quat\":null,\"accel\":null,\"gyro\":null,\"mag\":null,\"euler\":");
        match self.imu_euler_x10 {
            Some((roll, pitch, yaw)) => {
                out.push('[');
                push_tenths(&mut out, i32::from(roll));
                out.push(',');
                push_tenths(&mut out, i32::from(pitch));
                out.push(',');
                push_tenths(&mut out, i32::from(yaw));
                out.push_str("],\"euler_fused\":true,\"rate_hz\":20");
            }
            None => out.push_str("null,\"euler_fused\":false,\"rate_hz\":null"),
        }
        out.push_str("},\"scalars\":{\"fps\":");
        push_tenths(&mut out, self.fps_x10 as i32);
        for (key, us) in [
            ("avg_ms", self.avg_us),
            ("p50_ms", self.p50_us),
            ("p90_ms", self.p90_us),
            ("p99_ms", self.p99_us),
            ("max_ms", self.max_us),
        ] {
            out.push_str(",\"");
            out.push_str(key);
            out.push_str("\":");
            push_ms(&mut out, us);
        }
        out.push_str(",\"tags\":");
        push_usize_num(&mut out, self.tags);
        out.push_str(",\"heap_used_kb\":");
        push_usize_num(&mut out, self.heap_used_kb);
        out.push_str(",\"heap_free_kb\":");
        push_usize_num(&mut out, self.heap_free_kb);
        out.push_str(",\"uptime_s\":");
        push_u32_num(&mut out, self.uptime_s);
        out.push_str(",\"seq\":");
        push_u32_num(&mut out, self.seq);
        if let Some(kb) = self.sram_free_kb {
            out.push_str(",\"sram_free_kb\":");
            push_usize_num(&mut out, kb);
        }
        if let Some(kb) = self.psram_free_kb {
            out.push_str(",\"psram_free_kb\":");
            push_usize_num(&mut out, kb);
        }
        if let Some(t) = self.temp_c_x10 {
            out.push_str(",\"temp_c\":");
            push_tenths(&mut out, i32::from(t));
        }
        out.push_str("},\"pipeline\":{\"camera\":");
        json::push_str(&mut out, self.camera);
        if let Some((active, graph, family, fw, fh)) = self.pipeline_info {
            out.push_str(if active {
                ",\"active\":true,\"graph\":"
            } else {
                ",\"active\":false,\"graph\":"
            });
            json::push_str(&mut out, graph);
            out.push_str(",\"family\":");
            json::push_str(&mut out, family);
            out.push_str(",\"frame_width\":");
            push_u32_num(&mut out, u32::from(fw));
            out.push_str(",\"frame_height\":");
            push_u32_num(&mut out, u32::from(fh));
            out.push_str(",\"rate_hz\":");
            push_tenths(&mut out, self.fps_x10 as i32);
            out.push_str(",\"tracked\":true,\"sequence\":");
            push_u32_num(&mut out, self.seq);
            out.push_str(",\"run_id\":1");
        }
        out.push_str("}}");
        out
    }

    /// The readings `controller.status` lists for the board.
    pub fn readings(&self) -> alloc::vec::Vec<(&'static str, alloc::string::String)> {
        use alloc::format;
        let mut readings = alloc::vec![
            (
                "fps",
                format!("{}.{}", self.fps_x10 / 10, self.fps_x10 % 10)
            ),
            (
                "p99",
                format!("{}.{:02} ms", self.p99_us / 1000, (self.p99_us % 1000) / 10)
            ),
            ("tags", format!("{}", self.tags)),
            ("heap free", format!("{} KiB", self.heap_free_kb)),
            ("uptime", format!("{} s", self.uptime_s)),
        ];
        if let Some(t) = self.temp_c_x10 {
            let mut value = alloc::string::String::new();
            push_tenths(&mut value, i32::from(t));
            value.push_str(" C");
            readings.push(("temperature", value));
        }
        readings
    }
}

/// Fast `#![no_std]` pure-`f32` square root (~1e-7 accuracy, zero `libm`/`f64`).
#[inline]
pub(crate) fn fast_sqrt_f32(x: f32) -> f32 {
    if x <= 0.0 || !x.is_finite() {
        return 0.0;
    }
    let mut y = f32::from_bits((x.to_bits() >> 1) + 0x1fc0_0000);
    y = 0.5 * (y + x / y);
    y = 0.5 * (y + x / y);
    y = 0.5 * (y + x / y);
    y
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every module this build serves has its calls in the generated table: scripts/api-gen writes only the modules
    /// api-modules.toml names, so a module served here and missing there would have no calls.
    #[test]
    fn every_served_module_is_in_the_generated_table() {
        let listed = include_str!("../api-modules.toml");
        for m in MODULES {
            let name = m.name();
            assert!(
                listed.split('"').any(|word| word == name),
                "{name} is served but api-modules.toml does not name it"
            );
            assert!(
                api::CALLS.iter().any(|c| c.module == *m),
                "{name} is served and has no call in api.rs"
            );
        }
    }

    #[test]
    fn telemetry_is_board_fast_json() {
        let tel = Telemetry {
            seq: 3,
            fps_x10: 305,
            avg_us: 12_340,
            p50_us: 12_000,
            p90_us: 15_000,
            p99_us: 20_500,
            max_us: 31_000,
            tags: 2,
            heap_used_kb: 100,
            heap_free_kb: 50,
            sram_free_kb: Some(40),
            psram_free_kb: None,
            temp_c_x10: Some(-15),
            imu_euler_x10: Some((12, -3, 1800)),
            uptime_s: 9,
            camera: "virtual",
            pipeline_info: None,
        };
        let fast = tel.board_fast_json(1234);
        assert!(fast.starts_with(r#"{"ts_ms":1234,"live":true,"imu":{"quat":null"#));
        assert!(fast.contains(r#""euler":[1.2,-0.3,180.0],"euler_fused":true"#));
        assert!(fast.contains(r#""fps":30.5,"avg_ms":12.34"#));
        assert!(fast.contains(r#""temp_c":-1.5"#));
        assert!(fast.ends_with(r#""pipeline":{"camera":"virtual"}}"#));
        assert!(json::for_each_member(&fast, |_, _| {}));
        assert!(tel.readings().contains(&("temperature", "-1.5 C".into())));
    }
}
