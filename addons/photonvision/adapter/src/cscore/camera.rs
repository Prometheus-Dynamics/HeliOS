//! A Styx camera as cscore's `UsbCamera`.
//!
//! - **Which cameras:** the Styx camera service's list (its control socket, `PV_STYX_CONTROL` or
//!   `/run/styx/control.sock`), each camera with a frame socket. PhotonVision sees each as a USB
//!   camera: `path` and `otherPaths` are its Styx id (`styx:<id>`), the name a USB camera's own
//!   ([`title`]), else its id. (PhotonVision passes over a USB camera with no other paths on Linux.)
//! - **Frames:** read from the camera's processed socket (ISP output 0, then 1) when it has one,
//!   else its own socket, through styx-socket, and converted into the BGR or grey frame
//!   PhotonVision asks for (`convert`). The frame's time is its Styx timestamp
//!   (`CLOCK_MONOTONIC`) on `wpi::util::Now()`'s base, so PhotonVision's latency is from capture.
//! - **Modes** are the camera service's modes; a mode switch is the service's, and the socket
//!   ends as reconfigured and is read again. Formats PhotonVision knows (MJPEG, YUYV) keep their
//!   name; any other mode is offered as BGR, the frames PhotonVision gets (it passes over GRAY).
//! - **Properties** are the camera's controls under the names PhotonVision's USB settings look
//!   for (`raw_exposure_absolute`, `exposure_auto`, `gain`, `brightness`, ...), set through the
//!   control socket. A V4L2 camera's own controls are added under cscore's names for them.

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use styx_control_client::{ControlClient, Options};
use styx_format::MediaFormat;
use styx_service::control::{CameraLine, ControlLine, DeviceLine, ModeEntry, Shown};
use styx_socket::{ReadError, Reader, StreamEnd};

use crate::lazy::{Base, Held, Holds, Layout, Recipe, SocketFrame};

use super::rawframe::{BGR, MJPEG, WpiRawFrame, YUYV};
use super::{LOG_DEBUG, LOG_INFO, LOG_WARNING, Property, VideoMode, convert, log};

/// The camera service's control socket.
pub fn control_path() -> PathBuf {
    std::env::var_os("PV_STYX_CONTROL").map_or_else(|| PathBuf::from("/run/styx/control.sock"), PathBuf::from)
}

fn client() -> ControlClient {
    let options = Options { timeout: Duration::from_secs(1), ..Options::default() };
    ControlClient::with_options(control_path(), options)
}

/// The service's cameras that have a frame socket.
pub fn list() -> Vec<CameraLine> {
    match client().list() {
        Ok(listing) => listing.cameras.into_iter().filter(|c| c.socket.is_some()).collect(),
        Err(e) => {
            log(LOG_DEBUG, &format!("Styx camera list: {e}"));
            Vec::new()
        }
    }
}

/// A camera's name for people: a USB camera's as it gives it (its product string), a ribbon camera's its connector
/// (`cam0`, of the Styx id `lemnos:cam0-sensor`), else its Styx id.
pub fn title(id: &str) -> String {
    usb_product(id, Path::new("/sys/bus/usb/devices"))
        .or_else(|| id.strip_prefix("lemnos:")?.strip_suffix("-sensor").map(str::to_owned))
        .unwrap_or_else(|| id.to_owned())
}

/// The product string of the USB device that `id` (`usb:<controller>-<ports>`, as V4L2 gives a camera's bus) is.
fn usb_product(id: &str, devices: &Path) -> Option<String> {
    let plain = |s: &str| s.replace(|c: char| !c.is_ascii_alphanumeric(), "-");
    let want = plain(id.strip_prefix("usb:")?);
    std::fs::read_dir(devices).ok()?.flatten().find_map(|entry| {
        // `3-1.2`: bus 3, port 1, its hub's port 2. Its directory is below `<controller>/usb3/`.
        let name = entry.file_name().into_string().ok()?;
        let (_, ports) = name.split_once('-')?;
        let dir = entry.path().canonicalize().ok()?;
        let root = dir.ancestors().find(|d| d.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with("usb")))?;
        let controller = root.parent()?.file_name()?.to_str()?;
        if plain(&format!("{controller}-{ports}")) != want {
            return None;
        }
        let product = std::fs::read_to_string(dir.join("product")).ok()?;
        Some(product.trim().to_owned()).filter(|p| !p.is_empty())
    })
}

/// Whether one of the rates the service reports (asked for, achieved; milli-fps) is `fps`, the
/// whole rate cscore names it by.
fn runs_at(fps: i32, milli: &[Option<u32>]) -> bool {
    milli.iter().flatten().any(|&m| (m / 1000) as i32 == fps)
}

/// `PixelFormat` for a Styx mode's format name, as offered to PhotonVision.
fn mode_format(format: Option<&str>) -> i32 {
    match format.map(str::trim) {
        Some("MJPG") | Some("JPEG") => MJPEG,
        Some("YUYV") => YUYV,
        _ => BGR,
    }
}

/// The format to name in a switch to `mode`: the one the service lists it with. It is named where
/// the size alone does not say it: PhotonVision chose MJPEG or YUYV, or the camera is a V4L2 one,
/// whose service refuses a switch that leaves it out until one has named it. A sensor's other
/// modes are left to the service, which has several bit depths of a size to choose from.
fn format_named(listed: &[ModeEntry], v4l2: bool, mode: VideoMode) -> Option<&str> {
    if !v4l2 && mode.pixel_format == BGR {
        return None;
    }
    listed
        .iter()
        .filter(|m| (m.width as i32, m.height as i32) == (mode.width, mode.height))
        .filter_map(|m| m.format.as_deref())
        .find(|f| mode_format(Some(f)) == mode.pixel_format)
}

/// Whether the camera, at `current`, runs `mode` already: its size, its format where it is known
/// (BGR says nothing: an ISP's frames, or none yet), and the service's rates (`current.fps` is the
/// mode's top rate, not the one it runs at).
fn runs_already(current: VideoMode, mode: VideoMode, milli: &[Option<u32>]) -> bool {
    (current.width, current.height) == (mode.width, mode.height)
        && (current.pixel_format == mode.pixel_format || current.pixel_format == BGR || mode.pixel_format == BGR)
        && runs_at(mode.fps, milli)
}

/// How long after a switch a frame of the size before it is only passed over.
const SETTLE: Duration = Duration::from_secs(2);

/// What to do with a frame of size `got`.
#[derive(Debug, PartialEq, Eq)]
enum Fit {
    Take,
    /// A frame from before a switch: take the next.
    Pass,
    /// Something else changed the camera's size.
    Refuse,
}

/// PhotonVision reads the camera's size and picks its calibration when it sets a mode, and not
/// again: frames of another size than it was `told` then would give it wrong positions, so they do
/// not reach it. `since` is how long ago that was.
fn fits(told: Option<(i32, i32)>, since: Option<Duration>, got: (i32, i32)) -> Fit {
    match told {
        Some(t) if t != got && since.is_some_and(|s| s < SETTLE) => Fit::Pass,
        Some(t) if t != got => Fit::Refuse,
        _ => Fit::Take,
    }
}

/// Whether a change was refused because the board has not given the camera to PhotonVision.
fn not_given(why: &str) -> bool {
    why.contains("claimed by") || why.contains("control_users")
}

/// Why a change was refused, with what to do where the board gives cameras out.
fn refusal(why: &str) -> String {
    if not_given(why) {
        format!("{why} (PhotonVision can change this camera once it is given to it in Atlas)")
    } else {
        why.to_owned()
    }
}

struct Live {
    reader: Reader,
    socket: PathBuf,
}

struct Info {
    mode: VideoMode,
    modes: Vec<VideoMode>,
    last_frame: Option<Instant>,
    last_try: Option<Instant>,
    error: String,
    /// `mode`'s size is a frame's, not only the one a listing gave.
    sized: bool,
    /// The size PhotonVision was told when it last set a mode, and when that was ([`fits`]).
    told: Option<(i32, i32)>,
    set_at: Option<Instant>,
}

impl Info {
    /// A frame's size: the camera's, unless it is left over from before a switch.
    fn sees(&mut self, got: (i32, i32)) -> Fit {
        let fit = fits(self.told, self.set_at.map(|t| t.elapsed()), got);
        if fit != Fit::Pass {
            (self.mode.width, self.mode.height) = got;
            self.sized = true;
        }
        fit
    }

    /// PhotonVision set a mode, which did or did not take: it reads `mode`'s size next.
    fn tell(&mut self) {
        self.told = self.sized.then_some((self.mode.width, self.mode.height));
        self.set_at = Some(Instant::now());
    }
}

/// A `UsbCamera` over a Styx camera.
pub struct Camera {
    pub name: String,
    pub path: String,
    live: Mutex<Option<Live>>,
    info: Mutex<Info>,
    /// The frames this camera's grabs hold (at most `lazy::HOLD`).
    holds: Holds,
    waiting: Mutex<Waiting>,
}

/// The settings refused because PhotonVision did not have the camera: they are sent once another has it, since
/// PhotonVision does not send them again.
#[derive(Default)]
struct Waiting {
    /// The last of each control.
    sets: Vec<(Property, i32)>,
    /// Who had the camera at the last refusal, and when that was last looked at.
    holder: Option<String>,
    looked: Option<Instant>,
}

/// How often a camera with settings waiting is looked at.
const LOOK: Duration = Duration::from_secs(2);

/// Who the service says has camera `id` (its `claimed_by`).
fn holder(id: &str) -> Option<String> {
    let mut stream = UnixStream::connect(control_path()).ok()?;
    stream.set_read_timeout(Some(Duration::from_secs(1))).ok()?;
    stream.write_all(b"list\n").ok()?;
    let mut lines = BufReader::new(stream).lines();
    while let Some(Ok(line)) = lines.next() {
        let mut words = line.split_whitespace();
        match words.next() {
            Some("camera") if words.next() == Some(id) => {
                return words.find_map(|w| w.strip_prefix("claimed_by=")).map(str::to_owned);
            }
            Some("ok" | "err") => return None,
            _ => {}
        }
    }
    None
}

impl Camera {
    pub fn new(name: String, path: String) -> Self {
        Camera {
            name,
            path,
            live: Mutex::new(None),
            info: Mutex::new(Info {
                mode: VideoMode { pixel_format: BGR, width: 0, height: 0, fps: 0 },
                modes: Vec::new(),
                last_frame: None,
                last_try: None,
                error: String::new(),
                sized: false,
                told: None,
                set_at: None,
            }),
            holds: Holds::default(),
            waiting: Mutex::default(),
        }
    }

    /// The camera's Styx id, which its path (`styx:<id>`) gives.
    pub fn id(&self) -> Option<String> {
        self.path.strip_prefix("styx:").map(str::to_owned)
    }

    pub fn description(&self) -> String {
        match self.id() {
            Some(id) => format!("Styx camera {id}"),
            None => format!("Styx camera at {} (not listed)", self.path),
        }
    }

    pub fn error(&self) -> String {
        self.info.lock().unwrap().error.clone()
    }

    fn set_error(&self, why: String) {
        let mut info = self.info.lock().unwrap();
        if info.error != why {
            log(LOG_WARNING, &format!("{}: {why}", self.name));
            info.error = why;
        }
    }

    /// Connected: a frame arrived in the last two seconds, or a reader could be connected now.
    pub fn connected(&self) -> bool {
        if self.info.lock().unwrap().last_frame.is_some_and(|t| t.elapsed() < Duration::from_secs(2)) {
            return true;
        }
        let mut live = self.live.lock().unwrap();
        live.is_some() || self.connect(&mut live)
    }

    /// The sockets to read, best first: the processed outputs, then the camera's own. Output 0 is
    /// the picture at the mode's size; output 1 is a second, smaller one (a Raze's is 640 wide),
    /// which is not the size PhotonVision was told.
    fn sockets(&self, id: &str) -> Vec<PathBuf> {
        let Some(line) = list().into_iter().find(|c| c.id == id) else { return Vec::new() };
        let Some(raw) = line.socket else { return Vec::new() };
        let mut out = Vec::new();
        if let Some(dir) = raw.parent().and_then(Path::parent) {
            for k in [0, 1] {
                let p = styx_service::isp_socket(dir, id, k);
                if p.exists() {
                    out.push(p);
                }
            }
        }
        out.push(raw);
        out
    }

    /// Connects a reader to the first socket whose frames convert, at most twice a second.
    fn connect(&self, live: &mut Option<Live>) -> bool {
        {
            let mut info = self.info.lock().unwrap();
            if info.last_try.is_some_and(|t| t.elapsed() < Duration::from_millis(500)) {
                return false;
            }
            info.last_try = Some(Instant::now());
        }
        let Some(id) = self.id() else {
            self.set_error(format!("no Styx camera at {}", self.path));
            return false;
        };
        let mut why = format!("Styx camera {id} has no socket");
        for socket in self.sockets(&id) {
            match open(&socket) {
                Ok((reader, format)) if convert::convertible(format.code) => {
                    log(LOG_INFO, &format!("{}: reading {} ({} {}x{})", self.name, socket.display(), format.code, format.resolution.width, format.resolution.height));
                    let mut info = self.info.lock().unwrap();
                    info.sees((format.resolution.width.get() as i32, format.resolution.height.get() as i32));
                    match mode_format(Some(&format.code.to_string())) {
                        BGR => {}
                        known => info.mode.pixel_format = known,
                    }
                    info.error.clear();
                    *live = Some(Live { reader, socket });
                    return true;
                }
                Ok((_, format)) => why = format!("{}: {} frames are not converted", socket.display(), format.code),
                Err(e) => why = format!("{}: {e}", socket.display()),
            }
        }
        self.set_error(why);
        false
    }

    /// cscore's `GrabSinkFrameTimeout`: the newest frame whose time differs from `last_time`
    /// (any new frame when 0) into `frame`, as its preset pixel format, within `timeout`. The
    /// frame's time on `wpi::util::Now()`'s base (`offset_us` added to its monotonic µs), or 0.
    pub fn grab(&self, frame: &mut WpiRawFrame, timeout: Duration, last_time: i64, offset_us: i64) -> i64 {
        let time = self.grab_next(frame, timeout, last_time, offset_us);
        if time == 0 {
            self.holds.release();
        }
        time
    }

    fn grab_next(&self, frame: &mut WpiRawFrame, timeout: Duration, last_time: i64, offset_us: i64) -> i64 {
        let deadline = Instant::now() + timeout;
        self.send_waiting();
        let mut live = self.live.lock().unwrap();
        self.holds.before_grab(frame.data);
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            if live.is_none() && !self.connect(&mut live) {
                if left.is_zero() {
                    return 0;
                }
                std::thread::sleep(left.min(Duration::from_millis(50)));
                continue;
            }
            let l = live.as_mut().unwrap();
            // The last grab's frame goes when the next is there to take, so there are never both; not before, since
            // PhotonVision's stream thread has it for a little of that time, and it would be copied.
            if l.reader.pending() > 0 {
                self.holds.release();
            }
            let next = match l.reader.latest() {
                Ok(Some(f)) => f,
                Ok(None) => {
                    if left.is_zero() {
                        self.set_error("timed out waiting for a frame".into());
                        return 0;
                    }
                    let _ = l.reader.wait(Some(left));
                    continue;
                }
                Err(ReadError::Ended(end)) => {
                    // A cut-off is this adapter's fault (it kept a frame Styx needed), and costs frames.
                    let level = if end == StreamEnd::ConsumerFault { LOG_WARNING } else { LOG_INFO };
                    log(level, &format!("{}: {} ended ({end:?}); reading again", self.name, l.socket.display()));
                    self.holds.release();
                    *live = None;
                    self.info.lock().unwrap().last_try = None;
                    continue;
                }
                Err(e) => {
                    self.set_error(format!("{}: {e:?}", l.socket.display()));
                    self.holds.release();
                    *live = None;
                    continue;
                }
            };
            // The frame's identity only; its pixels stay in its buffer, held, until read.
            let Ok((format, time)) = next.read(|lease| (*lease.format(), (lease.timestamp_ns() / 1000) as i64 + offset_us)) else {
                // The buffer was reused while it was read: take the next frame.
                continue;
            };
            if last_time != 0 && time == last_time {
                if left.is_zero() {
                    return 0;
                }
                let _ = l.reader.wait(Some(left));
                continue;
            }
            let pf = if frame.pixel_format == super::rawframe::GRAY { super::rawframe::GRAY } else { BGR };
            let w = format.resolution.width.get() as usize;
            let h = format.resolution.height.get() as usize;
            let (fit, told) = {
                let mut info = self.info.lock().unwrap();
                (info.sees((w as i32, h as i32)), info.told.unwrap_or_default())
            };
            if fit != Fit::Take {
                if left.is_zero() {
                    if fit == Fit::Refuse {
                        self.set_error(format!(
                            "the camera now sends {w}x{h} and PhotonVision was set for {}x{}: something else changed it, and these frames would give wrong positions. Choose the camera's resolution again",
                            told.0, told.1
                        ));
                    }
                    return 0;
                }
                let _ = l.reader.wait(Some(left));
                continue;
            }
            let stride = if pf == BGR { w * 3 } else { w };
            if !frame.reserve(stride * h) {
                self.set_error("out of memory".to_owned());
                return 0;
            }
            // wpiutil frees the buffer through this, which forgets its recipe first.
            frame.free_func = Some(crate::lazy::free_frame_data);
            frame.pixel_format = pf;
            frame.width = w as i32;
            frame.height = h as i32;
            frame.stride = stride as i32;
            frame.size = stride * h;
            frame.timestamp = time;
            frame.timestamp_src = 0;
            let held = Held::new(format, Box::new(SocketFrame(next)));
            let layout = Layout { rows: h, cols: w, typ: super::rawframe::cv_type(pf), step: stride };
            crate::lazy::frame_storage(frame.data, stride * h).set_recipe(Recipe { base: Base::Camera { frame: held.clone(), grey: pf == super::rawframe::GRAY }, ops: Vec::new(), out: layout });
            self.holds.push(held);
            let mut info = self.info.lock().unwrap();
            info.last_frame = Some(Instant::now());
            info.error.clear();
            return time;
        }
    }

    /// The camera service's modes; for a camera it has none for (a replay), the frames' own size.
    pub fn modes(&self) -> Vec<VideoMode> {
        let Some(id) = self.id() else { return Vec::new() };
        let listed = client().modes(&id);
        let mut info = self.info.lock().unwrap();
        let mut out = match listed {
            Ok(modes) => {
                let mut out: Vec<VideoMode> = modes
                    .iter()
                    .map(|m| VideoMode {
                        pixel_format: mode_format(m.format.as_deref()),
                        width: m.width as i32,
                        height: m.height as i32,
                        fps: (m.max_fps_milli / 1000) as i32,
                    })
                    .collect();
                out.dedup();
                if let Some(cur) = modes.iter().find(|m| m.current) {
                    info.mode.fps = (cur.max_fps_milli / 1000) as i32;
                    info.mode.pixel_format = mode_format(cur.format.as_deref());
                    if info.mode.width == 0 {
                        info.mode.width = cur.width as i32;
                        info.mode.height = cur.height as i32;
                    }
                }
                out
            }
            Err(e) => {
                log(LOG_DEBUG, &format!("{}: modes: {e}", self.name));
                Vec::new()
            }
        };
        if out.is_empty() && info.mode.width > 0 {
            if info.mode.fps == 0 {
                info.mode.fps = 30;
            }
            out.push(VideoMode { pixel_format: BGR, ..info.mode });
        }
        info.modes = out.clone();
        out
    }

    pub fn mode(&self) -> VideoMode {
        if self.info.lock().unwrap().modes.is_empty() {
            self.modes();
        }
        self.info.lock().unwrap().mode
    }

    /// The size of the frames the camera gives, read from the socket a grab reads.
    fn frames_size(&self, id: &str) -> Option<(i32, i32)> {
        self.sockets(id).iter().filter_map(|s| open(s).ok()).find(|(_, f)| convert::convertible(f.code)).map(
            |(_, f)| (f.resolution.width.get() as i32, f.resolution.height.get() as i32),
        )
    }

    /// A mode switch through the camera service; the socket is read again in the new mode.
    /// PhotonVision reads the mode's size straight after, for its calibration, whether the switch
    /// was done or not: it is the size of the frames it will get.
    pub fn set_mode(&self, mode: VideoMode) -> bool {
        let Some(id) = self.id() else { return false };
        let current = self.mode();
        let line = list().into_iter().find(|c| c.id == id);
        if line.as_ref().is_some_and(|c| runs_already(current, mode, &[c.requested_milli, c.achieved_milli])) {
            let mut info = self.info.lock().unwrap();
            info.mode = mode;
            info.tell();
            return true;
        }
        let v4l2 = line.is_some_and(|c| c.owner.as_deref() == Some("v4l2"));
        let mut client = client();
        let listed = client.modes(&id).unwrap_or_default();
        let format = format_named(&listed, v4l2, mode);
        match client.switch_mode(&id, mode.width as u32, mode.height as u32, mode.fps.max(0) as u32 * 1000, format) {
            Ok(answer) => {
                // A sensor's mode and the picture its ISP makes of it may differ in size.
                let size = if answer.pending { None } else { self.frames_size(&id) };
                let mut info = self.info.lock().unwrap();
                info.mode = mode;
                info.sized = size.is_some();
                if let Some(size) = size {
                    (info.mode.width, info.mode.height) = size;
                }
                info.tell();
                true
            }
            Err(e) => {
                self.set_error(self.refused(&id, &format!("mode {}x{}@{}: {e}", mode.width, mode.height, mode.fps)));
                self.info.lock().unwrap().tell();
                false
            }
        }
    }

    /// The camera's controls as cscore properties.
    pub fn properties(&self) -> Vec<Property> {
        let Some(id) = self.id() else { return Vec::new() };
        match client().controls(&id) {
            Ok(answer) => {
                let gain = list().into_iter().find(|c| c.id == id).and_then(|c| c.gain_applied);
                properties(&answer.standard, &answer.device, gain)
            }
            Err(e) => {
                log(LOG_DEBUG, &format!("{}: controls: {e}", self.name));
                Vec::new()
            }
        }
    }

    /// Sets a property's control.
    pub fn set(&self, p: &Property, value: i32) -> Result<(), String> {
        let id = self.id().ok_or_else(|| format!("no Styx camera at {}", self.path))?;
        // PhotonVision's gain is 0 to 100 whatever the camera's is, and a driver takes a number past its range as its end.
        let value = if p.name == "gain" && p.min < p.max { value.clamp(p.min, p.max) } else { value };
        self.waiting.lock().unwrap().sets.retain(|(q, _)| q.target.control() != p.target.control());
        let mut c = client();
        let r = match &p.target {
            Target::None => return Err(format!("{} is not a control of this camera", p.name)),
            Target::SensorGain => c.set_named(&id, "gain", &sensor_gain(value).to_string(), 0),
            Target::Standard(name, units) => c.set_named(&id, name, &(i64::from(value.max(0)) * i64::from(*units)).to_string(), 0),
            // Auto on hands the control to the camera; auto off is the manual value set next.
            Target::Auto(name) if value != 0 => c.set_named(&id, name, "auto", 0),
            Target::Auto(_) => return Ok(()),
            // V4L2's exposure menu: 1 is manual (the value set next), the rest automatic.
            Target::ExposureMode(name) if value != 1 => c.set_named(&id, name, "auto", 0),
            Target::ExposureMode(_) => return Ok(()),
            Target::Device(dev) => c.set_device(&id, *dev, i64::from(value)),
        };
        r.map_err(|e| {
            let e = e.to_string();
            if not_given(&e) {
                let holder = holder(&id);
                let mut waiting = self.waiting.lock().unwrap();
                waiting.sets.push((p.clone(), value));
                waiting.holder = holder;
            }
            self.refused(&id, &format!("{} = {value}: {e}", p.name))
        })
    }

    /// Sends the settings that wait for the camera, once another has it than when they were refused.
    fn send_waiting(&self) {
        let mut waiting = self.waiting.lock().unwrap();
        if waiting.sets.is_empty() || waiting.looked.is_some_and(|t| t.elapsed() < LOOK) {
            return;
        }
        waiting.looked = Some(Instant::now());
        let Some(id) = self.id() else { return };
        if holder(&id) == waiting.holder {
            return;
        }
        let sets = std::mem::take(&mut waiting.sets);
        drop(waiting);
        for (p, value) in sets {
            match self.set(&p, value) {
                Ok(()) => log(LOG_INFO, &format!("{}: {} = {value}, refused before, is set", self.name, p.name)),
                Err(why) => log(LOG_WARNING, &format!("{}: {why}", self.name)),
            }
        }
    }

    /// [`refusal`], told on the page's pictures too when it is for PhotonVision not having the camera.
    fn refused(&self, id: &str, why: &str) -> String {
        if not_given(why) {
            super::mjpeg::tell(vec![
                format!("{} is not given to PhotonVision,", title(id)),
                "so its settings cannot be changed here.".to_owned(),
                "Give it to PhotonVision in Atlas.".to_owned(),
            ]);
        }
        refusal(why)
    }
}

fn open(socket: &Path) -> Result<(Reader, MediaFormat), String> {
    let stream = UnixStream::connect(socket).map_err(|e| e.to_string())?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(1)));
    let mut reader = Reader::connect(stream).map_err(|e| format!("{e:?}"))?;
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        match reader.latest() {
            Ok(Some(f)) => {
                let format = f.read(|l| *l.format()).map_err(|_| "the first frame was torn".to_owned())?;
                return Ok((reader, format));
            }
            Ok(None) if Instant::now() < deadline => {
                let _ = reader.wait(Some(deadline.saturating_duration_since(Instant::now())));
            }
            Ok(None) => return Err("no frame in 2 s".into()),
            Err(e) => return Err(format!("{e:?}")),
        }
    }
}

/// Where a property's value goes.
#[derive(Clone, Debug)]
pub enum Target {
    None,
    /// A standard control, set by its Styx name, and how many of its units one of the property's is.
    Standard(String, u32),
    /// A sensor's gain ([`sensor_gain`]).
    SensorGain,
    /// The automatic switch of a standard control (a cscore boolean).
    Auto(String),
    /// V4L2's `exposure_auto` menu over Styx's exposure.
    ExposureMode(String),
    /// A device control by its id (a V4L2 camera's own).
    Device(u32),
}

impl Target {
    /// The control it sets, whichever way.
    fn control(&self) -> Option<String> {
        match self {
            Target::None => None,
            Target::SensorGain => Some("gain".to_owned()),
            Target::Standard(name, _) | Target::Auto(name) | Target::ExposureMode(name) => Some(name.clone()),
            Target::Device(id) => Some(id.to_string()),
        }
    }
}

/// PhotonVision's gain, 0 to 100, as Styx counts a sensor's, in thousandths: from 1 to 10, as upstream takes a ribbon
/// camera's (LibcameraGpuSettables).
fn sensor_gain(value: i32) -> i32 {
    1000 + value.clamp(0, 100) * 90
}

/// [`sensor_gain`]'s other way, to the nearest.
fn from_sensor_gain(milli: u32) -> i32 {
    ((milli.clamp(1000, 10_000) - 1000 + 45) / 90) as i32
}

/// PhotonVision's own default gain, for a sensor whose gain now is not known.
const DEFAULT_GAIN: i32 = 75;

/// cscore's names for Styx's standard controls (the V4L2 names PhotonVision's settings look for),
/// and the name of each one's automatic switch.
const NAMES: [(&str, &str, Option<&str>); 10] = [
    ("exposure", "raw_exposure_absolute", None),
    ("gain", "gain", Some("gain_automatic")),
    ("white_balance", "white_balance_temperature", Some("white_balance_automatic")),
    ("focus", "focus_absolute", Some("focus_auto")),
    ("brightness", "brightness", None),
    ("contrast", "contrast", None),
    ("saturation", "saturation", None),
    ("hue", "hue", None),
    ("sharpness", "sharpness", None),
    ("gamma", "gamma", None),
];

fn shown(v: &Option<Shown>) -> i32 {
    match v {
        Some(Shown::Value(styx_controls::ControlValue::Manual(n))) => *n as i32,
        Some(Shown::Value(styx_controls::ControlValue::Flag(b))) => i32::from(*b),
        _ => 0,
    }
}

/// cscore's name for a V4L2 control: lower case, every other character `_`, runs folded.
pub fn cscore_name(name: &str) -> String {
    let mut out = String::new();
    for c in name.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_lowercase());
        } else if !out.ends_with('_') {
            out.push('_');
        }
    }
    out.trim_matches('_').to_owned()
}

/// Whether a control takes a value. One that is inactive does: a V4L2 camera's exposure or white
/// balance is, for as long as it is automatic, and setting it makes it manual.
fn settable(access: styx_select::Access) -> bool {
    matches!(access, styx_select::Access::ReadWrite | styx_select::Access::Inactive)
}

/// How many of Styx's units one of PhotonVision's is. Styx gives every exposure in µs; a camera's is in 100 µs to
/// cscore, V4L2's unit, and so in PhotonVision's settings. Its default, 20, is 2 ms on every camera: a ribbon camera
/// is one of cscore's here, and 20 µs is a black picture.
fn units(name: &str) -> u32 {
    if name == "exposure" { 100 } else { 1 }
}

/// A camera's controls as cscore properties. `gain` is what a sensor's is now, in thousandths. A gain's default is the one
/// the camera is at, where it is known: PhotonVision's starts there (start/java/.../Gain.java).
fn properties(standard: &[ControlLine], device: &[DeviceLine], gain: Option<u32>) -> Vec<Property> {
    use styx_select::Span;
    let mut out = Vec::new();
    for line in standard {
        let Some((_, name, auto)) = NAMES.iter().find(|(s, _, _)| *s == line.name) else { continue };
        if !settable(line.access) {
            continue;
        }
        if line.name == "gain" && line.unit.as_deref() == Some("milli") {
            out.push(Property {
                name: (*name).to_owned(),
                kind: super::KIND_INTEGER,
                min: 0,
                max: 100,
                step: 1,
                default: gain.map_or(DEFAULT_GAIN, from_sensor_gain),
                choices: Vec::new(),
                target: Target::SensorGain,
            });
        } else if let Some(Span::Manual { min, max }) = line.range {
            let units = units(&line.name);
            out.push(Property {
                name: (*name).to_owned(),
                kind: super::KIND_INTEGER,
                min: min.div_ceil(units) as i32,
                max: (max / units).min(i32::MAX as u32) as i32,
                step: (line.step.unwrap_or(1) / units).max(1) as i32,
                default: match line.value {
                    Shown::Value(styx_controls::ControlValue::Manual(now)) if line.name == "gain" => now as i32,
                    _ => shown(&line.default) / units as i32,
                },
                choices: Vec::new(),
                target: Target::Standard(line.name.clone(), units),
            });
        }
        if line.auto.is_some() {
            if line.name == "exposure" {
                out.push(Property {
                    name: "exposure_auto".into(),
                    kind: super::KIND_ENUM,
                    min: 0,
                    max: 3,
                    step: 1,
                    default: 3,
                    choices: ["Auto Mode", "Manual Mode", "Shutter Priority Mode", "Aperture Priority Mode"]
                        .map(String::from)
                        .to_vec(),
                    target: Target::ExposureMode(line.name.clone()),
                });
            } else if let Some(auto) = auto {
                out.push(Property {
                    name: (*auto).to_owned(),
                    kind: super::KIND_BOOLEAN,
                    min: 0,
                    max: 1,
                    step: 1,
                    default: 1,
                    choices: Vec::new(),
                    target: Target::Auto(line.name.clone()),
                });
            }
        }
    }
    for d in device {
        if d.standard.is_some() || !settable(d.access) {
            continue;
        }
        let name = cscore_name(&d.name);
        if name.is_empty() || out.iter().any(|p| p.name == name) {
            continue;
        }
        use styx_controls::DeviceKind;
        let (kind, choices) = match d.kind {
            DeviceKind::Integer => (super::KIND_INTEGER, Vec::new()),
            DeviceKind::Boolean => (super::KIND_BOOLEAN, Vec::new()),
            DeviceKind::Menu => {
                let max = d.max.unwrap_or(0).clamp(0, 255) as usize;
                let mut choices = vec![String::new(); max + 1];
                for e in &d.menu {
                    if let Some(c) = choices.get_mut(e.value as usize) {
                        *c = e.label.clone().unwrap_or_else(|| e.value.to_string());
                    }
                }
                (super::KIND_ENUM, choices)
            }
            _ => continue,
        };
        out.push(Property {
            kind,
            min: d.min.unwrap_or(0).clamp(i32::MIN as i64, i32::MAX as i64) as i32,
            max: d.max.unwrap_or(0).clamp(i32::MIN as i64, i32::MAX as i64) as i32,
            step: d.step.unwrap_or(1).min(i32::MAX as u64) as i32,
            default: d.value.filter(|_| name == "gain").or(d.default).unwrap_or(0).clamp(i32::MIN as i64, i32::MAX as i64) as i32,
            choices,
            name,
            target: Target::Device(d.id),
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_cameras_name() {
        let root = std::env::temp_dir().join(format!("pv-usb-{}", std::process::id()));
        let device = root.join("soc/xhci-hcd.1/usb3/3-1/3-1.2");
        std::fs::create_dir_all(&device).unwrap();
        std::fs::write(device.join("product"), "HD USB Camera\n").unwrap();
        let devices = root.join("bus");
        std::fs::create_dir(&devices).unwrap();
        std::os::unix::fs::symlink(&device, devices.join("3-1.2")).unwrap();
        std::os::unix::fs::symlink(device.parent().unwrap(), devices.join("3-1")).unwrap();
        for (id, name) in [
            ("usb:xhci-hcd.1-1.2", Some("HD USB Camera")),
            ("usb:xhci-hcd.0-1.2", None),
            ("usb:xhci-hcd.1-1", None),
            ("cam0", None),
        ] {
            assert_eq!(usb_product(id, &devices).as_deref(), name, "{id}");
        }
        for (id, name) in [("lemnos:cam0-sensor", "cam0"), ("usb:none-1", "usb:none-1"), ("cam1", "cam1")] {
            assert_eq!(title(id), name);
        }
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn cscore_names() {
        assert_eq!(cscore_name("Exposure Time, Absolute"), "exposure_time_absolute");
        assert_eq!(cscore_name("White Balance Temperature"), "white_balance_temperature");
        assert_eq!(cscore_name("Power Line Frequency"), "power_line_frequency");
    }

    /// A camera at 30 in a mode whose top rate is 60 is not at 60 (it was taken to be, and the
    /// switch to 60 never sent).
    #[test]
    fn the_rate_it_runs_at() {
        assert!(!runs_at(60, &[Some(30_000), Some(30_000)]));
        assert!(runs_at(30, &[Some(30_000), None]));
        assert!(runs_at(60, &[Some(60_000), Some(50_000)]), "asked for already, the driver grants less");
        assert!(runs_at(119, &[None, Some(119_990)]), "cscore's whole rate");
        assert!(!runs_at(60, &[None, None]), "unknown: ask");
    }

    /// Raze #1's USB camera (Styx 1277): a switch that named no format was refused.
    #[test]
    fn the_format_a_switch_names() {
        let listed: Vec<ModeEntry> = [
            "mode 0 640x480 max_fps=20.000 bits=8 format=YUYV",
            "mode 1 1280x720 max_fps=10.000 bits=8 format=YUYV",
            "mode 2 640x480 max_fps=30.000 bits=- format=MJPG",
            "mode 3 1280x720 max_fps=30.000 bits=- format=MJPG",
            "mode 4 1456x1088 max_fps=60.000 bits=10 format=RG10",
        ]
        .iter()
        .map(|l| styx_service::control::parse_mode_line(l).expect(l))
        .collect();
        let mode = |pixel_format, width, height| VideoMode { pixel_format, width, height, fps: 30 };
        assert_eq!(format_named(&listed, true, mode(MJPEG, 1280, 720)), Some("MJPG"));
        assert_eq!(format_named(&listed, true, mode(YUYV, 1280, 720)), Some("YUYV"));
        assert_eq!(format_named(&listed, true, mode(MJPEG, 1920, 1080)), None, "not listed");
        assert_eq!(format_named(&listed, true, mode(BGR, 1456, 1088)), Some("RG10"));
        assert_eq!(format_named(&listed, false, mode(BGR, 1456, 1088)), None, "a sensor's is the service's to choose");
    }

    /// 640x480 MJPEG at 30 is not 640x480 YUYV at 30.
    #[test]
    fn the_mode_it_runs() {
        let mode = |pixel_format| VideoMode { pixel_format, width: 640, height: 480, fps: 30 };
        let rates = [Some(30_000), None];
        assert!(runs_already(mode(YUYV), mode(YUYV), &rates));
        assert!(!runs_already(mode(YUYV), mode(MJPEG), &rates));
        assert!(!runs_already(mode(YUYV), VideoMode { fps: 60, ..mode(YUYV) }, &rates));
        assert!(!runs_already(mode(YUYV), VideoMode { width: 320, ..mode(YUYV) }, &rates));
        assert!(runs_already(mode(BGR), mode(YUYV), &rates), "not known");
        assert!(runs_already(mode(BGR), mode(BGR), &rates));
    }

    /// A frame of another size than PhotonVision was told does not reach it.
    #[test]
    fn a_frame_of_another_size() {
        let (told, long) = (Some((640, 480)), Some(Duration::from_secs(60)));
        assert_eq!(fits(None, None, (1280, 720)), Fit::Take, "no mode set yet");
        assert_eq!(fits(told, long, (640, 480)), Fit::Take);
        assert_eq!(fits(told, long, (1280, 720)), Fit::Refuse);
        assert_eq!(fits(told, long, (640, 400)), Fit::Refuse);
        assert_eq!(fits(told, Some(Duration::from_millis(100)), (1280, 720)), Fit::Pass, "from before the switch");

        let mode = VideoMode { pixel_format: BGR, width: 0, height: 0, fps: 0 };
        let mut info = Info { mode, modes: Vec::new(), last_frame: None, last_try: None, error: String::new(), sized: false, told: None, set_at: None };
        info.tell();
        assert_eq!(info.sees((640, 480)), Fit::Take, "set before any frame: its size is not known");
        info.tell();
        assert_eq!(info.sees((1280, 720)), Fit::Pass);
        assert_eq!((info.mode.width, info.mode.height), (640, 480), "PhotonVision reads what it set");
        info.set_at = Instant::now().checked_sub(SETTLE);
        assert_eq!(info.sees((1280, 720)), Fit::Refuse);
        info.tell();
        assert_eq!(info.sees((1280, 720)), Fit::Take, "its resolution chosen again, taken or refused");
    }

    #[test]
    fn a_refusal_says_what_to_do() {
        assert!(refusal("err camera cam0 is claimed by photonvision2").ends_with("in Atlas)"));
        assert!(refusal("err uid 960 may not change cameras (control_users)").ends_with("in Atlas)"));
        assert_eq!(refusal("no size 1x1 in YUYV"), "no size 1x1 in YUYV");
    }

    /// A USB camera on automatic: its exposure and white balance read inactive, and are offered.
    #[test]
    fn controls_on_automatic_are_offered() {
        let lines = [
            "control exposure unit=us range=100..500000 step=100 default=15600 effective=unknown auto=true access=inactive value=15600",
            "control white_balance unit=K range=2800..6500 step=1 default=4600 effective=unknown auto=true access=inactive value=4600",
            "control gain unit=- range=0..100 step=1 default=0 effective=unknown auto=unknown access=read_only value=0",
        ];
        let standard = styx_service::control::parse_controls(&lines);
        assert_eq!(standard.len(), 3, "{standard:?}");
        assert!(!settable(standard[2].access), "{:?}", standard[2].access);
        let names: Vec<String> = properties(&standard, &[], None).into_iter().map(|p| p.name).collect();
        assert_eq!(names, ["raw_exposure_absolute", "exposure_auto", "white_balance_temperature", "white_balance_automatic"]);
    }

    /// A sensor's gain, which Styx counts in thousandths, is PhotonVision's 0 to 100; a USB camera's is its own numbers.
    #[test]
    fn gains() {
        let of = |line: &str, now| {
            let standard = styx_service::control::parse_controls(&[line]);
            let p = properties(&standard, &[], now).into_iter().find(|p| p.name == "gain").unwrap();
            (p.max, p.default, matches!(p.target, Target::SensorGain))
        };
        let sensor = "control gain unit=milli range=1000..15938 step=- default=1000 effective=1000..15938 auto=true access=read_write value=auto";
        assert_eq!(of(sensor, Some(3_700)), (100, 30, true));
        assert_eq!(of(sensor, Some(15_938)), (100, 100, true));
        assert_eq!(of(sensor, None), (100, 75, true));
        assert_eq!(of("control gain unit=- range=0..255 step=1 default=64 effective=unknown auto=false access=read_write value=31", None), (255, 31, false));
        assert_eq!([-1, 0, 30, 75, 100, 200].map(sensor_gain), [1000, 1000, 3700, 7750, 10_000, 10_000]);
        assert!((0..=100).all(|v| from_sensor_gain(sensor_gain(v) as u32) == v));
    }

    /// PhotonVision's exposure is cscore's: a USB camera's in 100 µs, a sensor's in Styx's µs.
    #[test]
    fn every_cameras_exposure_is_in_hundreds_of_microseconds() {
        let usb = [
            "control exposure unit=us range=100..500000 step=100 default=15600 effective=unknown auto=true access=inactive value=15600",
            "device 10094850 kind=integer access=inactive min=1 max=5000 step=1 default=156 value=156 standard=exposure name=Exposure Time, Absolute",
        ];
        let ribbon = ["control exposure unit=us range=29..8260 step=1 default=unknown effective=unknown auto=true access=read_write value=auto"];
        let of = |lines: &[&str]| {
            let answer = styx_service::control::parse_controls_answer(lines);
            let p = properties(&answer.standard, &answer.device, None).into_iter().find(|p| p.name == "raw_exposure_absolute").unwrap();
            let Target::Standard(name, units) = p.target else { panic!("{:?}", p.target) };
            (name, units, p.min, p.max, p.step, p.default)
        };
        assert_eq!(of(&usb), ("exposure".into(), 100, 1, 5000, 1, 156));
        assert_eq!(of(&ribbon), ("exposure".into(), 100, 1, 82, 1, 0));
    }

    #[test]
    fn modes_offered() {
        assert_eq!(mode_format(Some("MJPG")), MJPEG);
        assert_eq!(mode_format(Some("YUYV")), YUYV);
        assert_eq!(mode_format(Some("GREY")), BGR);
        assert_eq!(mode_format(None), BGR);
    }
}
