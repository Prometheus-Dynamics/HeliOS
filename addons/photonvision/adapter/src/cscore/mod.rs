//! WPILib's cscore (`CameraServerJNI`), and PhotonVision's `CscoreExtras`, over Styx.
//!
//! What PhotonVision reaches of cscore, and how each is met:
//! - **USB cameras** are the Styx camera service's cameras ([`camera`]): listed, read from their
//!   frame sockets, their controls as properties, their modes the service's.
//! - **Raw sinks** (`CvSink`, and `CscoreExtras.grabRawSinkFrameTimeoutLastTime`) take a camera's
//!   newest frame, converted into the packed BGR or grey `WPI_RawFrame` PhotonVision asks for
//!   ([`rawframe`]); `wrapRawFrame` puts the adapter's Mat over that frame's memory, no copy.
//! - **Raw sources and MJPEG servers** (`CvSource`, `MjpegServer`: PhotonVision's input and output
//!   streams) are [`mjpeg`]'s, encoded by styx-jpeg only while someone watches.
//! - **Logging** goes to the logger PhotonVision sets (`setLogger`), from any thread.
//! - **Host:** `getHostname` (the kernel's), `getNetworkInterfaces` (every IPv4 address).
//!
//! Handles are cscore's: the kind in the top byte (source 0x41, sink 0x42, property 0x40, sink
//! property 0x44), the index below. A property asked for by a name the source does not have is a
//! handle of kind none, as cscore gives (PhotonVision checks the kind).

pub mod camera;
pub mod convert;
pub mod mjpeg;
pub mod rawframe;

use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use jni::objects::{GlobalRef, JObject, JString, JValue};
use jni::sys::{jboolean, jdouble, jint, jlong, jobject};
use jni::{JNIEnv, JavaVM};

use crate::{Error, Result};
use camera::Camera;
use mjpeg::{RawSource, Server};
use rawframe::WpiRawFrame;

pub const LOG_ERROR: i32 = 40;
pub const LOG_WARNING: i32 = 30;
pub const LOG_INFO: i32 = 20;
pub const LOG_DEBUG: i32 = 10;

pub const KIND_NONE: i32 = 0;
pub const KIND_BOOLEAN: i32 = 1;
pub const KIND_INTEGER: i32 = 2;
pub const KIND_ENUM: i32 = 8;

const H_PROPERTY: i32 = 0x40;
const H_SOURCE: i32 = 0x41;
const H_SINK: i32 = 0x42;
const H_SINK_PROPERTY: i32 = 0x44;

// cscore's source and sink kinds.
const SOURCE_USB: i32 = 1;
const SOURCE_CV: i32 = 4;
const SOURCE_RAW: i32 = 8;
const SINK_MJPEG: i32 = 2;
const SINK_CV: i32 = 4;
const SINK_RAW: i32 = 8;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VideoMode {
    pub pixel_format: i32,
    pub width: i32,
    pub height: i32,
    pub fps: i32,
}

/// A source's or sink's property.
#[derive(Clone, Debug)]
pub struct Property {
    pub name: String,
    pub kind: i32,
    pub min: i32,
    pub max: i32,
    pub step: i32,
    pub default: i32,
    pub choices: Vec<String>,
    pub target: camera::Target,
}

impl Property {
    fn none(name: &str) -> Self {
        Property {
            name: name.to_owned(),
            kind: KIND_NONE,
            min: 0,
            max: 0,
            step: 0,
            default: 0,
            choices: Vec::new(),
            target: camera::Target::None,
        }
    }
}

enum SourceKind {
    Usb(Arc<Camera>),
    Raw(Arc<RawSource>),
}

struct Source {
    kind: SourceKind,
    properties: Mutex<Vec<Property>>,
}

enum SinkKind {
    Raw { is_cv: bool },
    Mjpeg(Arc<Server>),
}

struct Sink {
    name: String,
    kind: SinkKind,
    source: Mutex<i32>,
    properties: Mutex<Vec<Property>>,
}

#[derive(Default)]
struct Registry {
    sources: Vec<Option<Arc<Source>>>,
    sinks: Vec<Option<Arc<Sink>>>,
}

fn registry() -> &'static Mutex<Registry> {
    static R: OnceLock<Mutex<Registry>> = OnceLock::new();
    R.get_or_init(|| Mutex::new(Registry::default()))
}

fn add<T>(list: &mut Vec<Option<Arc<T>>>, item: T) -> i32 {
    let i = match list.iter().position(Option::is_none) {
        Some(i) => {
            list[i] = Some(Arc::new(item));
            i
        }
        None => {
            list.push(Some(Arc::new(item)));
            list.len() - 1
        }
    };
    i as i32
}

fn source(h: jint) -> Result<Arc<Source>> {
    if h >> 24 != H_SOURCE {
        return Err(Error::Arg(format!("not a source handle: {h:#x}")));
    }
    let r = registry().lock().unwrap();
    r.sources.get((h & 0xFFFF) as usize).cloned().flatten().ok_or_else(|| Error::Arg(format!("no source {h:#x}")))
}

fn sink(h: jint) -> Result<Arc<Sink>> {
    if h >> 24 != H_SINK {
        return Err(Error::Arg(format!("not a sink handle: {h:#x}")));
    }
    let r = registry().lock().unwrap();
    r.sinks.get((h & 0xFFFF) as usize).cloned().flatten().ok_or_else(|| Error::Arg(format!("no sink {h:#x}")))
}

fn source_name(s: &Source) -> String {
    match &s.kind {
        SourceKind::Usb(c) => c.name.clone(),
        SourceKind::Raw(r) => r.name.clone(),
    }
}

// ----------------------------------------------------------------------------------- logging

struct Logger {
    vm: JavaVM,
    func: GlobalRef,
    min_level: i32,
}

fn logger() -> &'static Mutex<Option<Logger>> {
    static L: OnceLock<Mutex<Option<Logger>>> = OnceLock::new();
    L.get_or_init(|| Mutex::new(None))
}

/// A message to PhotonVision's cscore logger (`LoggerFunction.apply(level, file, line, msg)`), or
/// standard error before it sets one.
pub fn log(level: i32, msg: &str) {
    let guard = logger().lock().unwrap();
    let Some(l) = guard.as_ref() else {
        if level >= LOG_INFO {
            eprintln!("cscore: {msg}");
        }
        return;
    };
    if level < l.min_level {
        return;
    }
    let Ok(mut env) = l.vm.attach_current_thread_as_daemon() else { return };
    let (Ok(file), Ok(text)) = (env.new_string("cscore"), env.new_string(msg)) else { return };
    let args = [JValue::Int(level), JValue::Object(&file), JValue::Int(0), JValue::Object(&text)];
    if env.call_method(l.func.as_obj(), "apply", "(ILjava/lang/String;ILjava/lang/String;)V", &args).is_err() {
        let _ = env.exception_clear();
    }
    let _ = env.delete_local_ref(file);
    let _ = env.delete_local_ref(text);
}

pub fn set_logger(env: &mut JNIEnv, func: jobject, min_level: jint) -> Result<()> {
    // SAFETY: Java passes a CameraServerJNI.LoggerFunction (or null).
    let func = unsafe { JObject::from_raw(func) };
    let new = if func.is_null() {
        None
    } else {
        Some(Logger { vm: env.get_java_vm()?, func: env.new_global_ref(&func)?, min_level })
    };
    *logger().lock().unwrap() = new;
    Ok(())
}

// ----------------------------------------------------------------------------------- helpers

pub(crate) fn jstring(env: &mut JNIEnv, s: jobject) -> Result<String> {
    // SAFETY: the caller's argument is a java.lang.String (or null).
    let s = unsafe { JString::from_raw(s) };
    if s.is_null() {
        return Ok(String::new());
    }
    Ok(env.get_string(&s)?.into())
}

fn new_string(env: &mut JNIEnv, s: &str) -> Result<jobject> {
    Ok(env.new_string(s)?.into_raw())
}

fn string_array(env: &mut JNIEnv, items: &[String]) -> Result<jobject> {
    let array = env.new_object_array(items.len() as i32, "java/lang/String", JObject::null())?;
    for (i, s) in items.iter().enumerate() {
        let js = env.new_string(s)?;
        env.set_object_array_element(&array, i as i32, &js)?;
        env.delete_local_ref(js)?;
    }
    Ok(array.into_raw())
}

fn video_mode(env: &mut JNIEnv, m: VideoMode) -> Result<jobject> {
    let args = [m.pixel_format, m.width, m.height, m.fps].map(JValue::Int);
    Ok(env.new_object("org/wpilib/vision/camera/VideoMode", "(IIII)V", &args)?.into_raw())
}

/// `wpi::util::Now()` minus `CLOCK_MONOTONIC`, in µs.
fn now_offset_us(env: &mut JNIEnv) -> Result<i64> {
    let now = env.call_static_method("org/wpilib/util/WPIUtilJNI", "now", "()J", &[])?.j()?;
    Ok(now - (styx_socket::clock_ns() / 1000) as i64)
}

// ----------------------------------------------------------------------------------- host

pub fn get_hostname(env: &mut JNIEnv) -> Result<jobject> {
    let name = std::fs::read_to_string("/proc/sys/kernel/hostname").unwrap_or_default();
    new_string(env, name.trim())
}

pub fn get_network_interfaces(env: &mut JNIEnv) -> Result<jobject> {
    let mut out = Vec::new();
    let mut head: *mut libc::ifaddrs = std::ptr::null_mut();
    // SAFETY: getifaddrs fills `head` with a list freed below by freeifaddrs.
    if unsafe { libc::getifaddrs(&mut head) } == 0 {
        let mut p = head;
        while !p.is_null() {
            // SAFETY: a node of the list getifaddrs returned.
            let ifa = unsafe { &*p };
            if !ifa.ifa_addr.is_null() && i32::from(unsafe { (*ifa.ifa_addr).sa_family }) == libc::AF_INET {
                // SAFETY: an AF_INET address is a sockaddr_in.
                let sin = unsafe { &*(ifa.ifa_addr as *const libc::sockaddr_in) };
                let ip = std::net::Ipv4Addr::from(u32::from_be(sin.sin_addr.s_addr));
                let ip = ip.to_string();
                if !out.contains(&ip) {
                    out.push(ip);
                }
            }
            p = ifa.ifa_next;
        }
        // SAFETY: the list from getifaddrs above.
        unsafe { libc::freeifaddrs(head) };
    }
    string_array(env, &out)
}

// ----------------------------------------------------------------------------------- USB cameras

pub fn enumerate_usb_cameras(env: &mut JNIEnv) -> Result<jobject> {
    let cameras = camera::list();
    let array = env.new_object_array(cameras.len() as i32, "org/wpilib/vision/camera/UsbCameraInfo", JObject::null())?;
    for (i, c) in cameras.iter().enumerate() {
        let path = env.new_string(format!("styx:{}", c.id))?;
        let name = env.new_string(camera::title(&c.id))?;
        let other = env.new_object_array(1, "java/lang/String", JObject::null())?;
        let id = env.new_string(format!("styx:{}", c.id))?;
        env.set_object_array_element(&other, 0, &id)?;
        let args = [
            JValue::Int(i as i32),
            JValue::Object(&path),
            JValue::Object(&name),
            JValue::Object(&other),
            JValue::Int(0),
            JValue::Int(0),
        ];
        let info = env.new_object(
            "org/wpilib/vision/camera/UsbCameraInfo",
            "(ILjava/lang/String;Ljava/lang/String;[Ljava/lang/String;II)V",
            &args,
        )?;
        env.set_object_array_element(&array, i as i32, &info)?;
        for o in [JObject::from(path), JObject::from(name), JObject::from(other), JObject::from(id), info] {
            env.delete_local_ref(o)?;
        }
    }
    Ok(array.into_raw())
}

pub fn create_usb_camera_path(env: &mut JNIEnv, name: jobject, path: jobject) -> Result<jint> {
    let (name, path) = (jstring(env, name)?, jstring(env, path)?);
    let cam = Arc::new(Camera::new(name, path));
    let i = add(
        &mut registry().lock().unwrap().sources,
        Source { kind: SourceKind::Usb(cam), properties: Mutex::new(Vec::new()) },
    );
    Ok(H_SOURCE << 24 | i)
}

fn usb(h: jint) -> Result<Arc<Camera>> {
    match &source(h)?.kind {
        SourceKind::Usb(c) => Ok(c.clone()),
        SourceKind::Raw(r) => Err(Error::Arg(format!("{} is not a USB camera", r.name))),
    }
}

pub fn get_usb_camera_path(env: &mut JNIEnv, h: jint) -> Result<jobject> {
    let path = usb(h)?.path.clone();
    new_string(env, &path)
}

pub fn is_source_connected(_: &mut JNIEnv, h: jint) -> Result<jboolean> {
    Ok(match &source(h)?.kind {
        SourceKind::Usb(c) => u8::from(c.connected()),
        SourceKind::Raw(_) => 1,
    })
}

pub fn enumerate_source_video_modes(env: &mut JNIEnv, h: jint) -> Result<jobject> {
    let modes = match &source(h)?.kind {
        SourceKind::Usb(c) => c.modes(),
        SourceKind::Raw(r) => vec![*r.mode.lock().unwrap()],
    };
    let array = env.new_object_array(modes.len() as i32, "org/wpilib/vision/camera/VideoMode", JObject::null())?;
    for (i, m) in modes.into_iter().enumerate() {
        // SAFETY: a VideoMode just made.
        let o = unsafe { JObject::from_raw(video_mode(env, m)?) };
        env.set_object_array_element(&array, i as i32, &o)?;
        env.delete_local_ref(o)?;
    }
    Ok(array.into_raw())
}

pub fn get_source_video_mode(env: &mut JNIEnv, h: jint) -> Result<jobject> {
    let m = match &source(h)?.kind {
        SourceKind::Usb(c) => c.mode(),
        SourceKind::Raw(r) => *r.mode.lock().unwrap(),
    };
    video_mode(env, m)
}

pub fn set_source_video_mode(_: &mut JNIEnv, h: jint, pf: jint, width: jint, height: jint, fps: jint) -> Result<jboolean> {
    let mode = VideoMode { pixel_format: pf, width, height, fps };
    Ok(match &source(h)?.kind {
        SourceKind::Usb(c) => u8::from(c.set_mode(mode)),
        SourceKind::Raw(r) => {
            *r.mode.lock().unwrap() = mode;
            1
        }
    })
}

pub fn get_source_kind(_: &mut JNIEnv, h: jint) -> Result<jint> {
    Ok(match &source(h)?.kind {
        SourceKind::Usb(_) => SOURCE_USB,
        SourceKind::Raw(r) if r.is_cv => SOURCE_CV,
        SourceKind::Raw(_) => SOURCE_RAW,
    })
}

pub fn get_source_name(env: &mut JNIEnv, h: jint) -> Result<jobject> {
    let name = source_name(&*source(h)?);

    new_string(env, &name)
}

pub fn get_source_description(env: &mut JNIEnv, h: jint) -> Result<jobject> {
    let d = match &source(h)?.kind {
        SourceKind::Usb(c) => c.description(),
        SourceKind::Raw(_) => String::new(),
    };
    new_string(env, &d)
}

pub fn get_http_camera_urls(env: &mut JNIEnv, h: jint) -> Result<jobject> {
    source(h)?;
    string_array(env, &[])
}

pub fn release_source(_: &mut JNIEnv, h: jint) -> Result<()> {
    if h >> 24 == H_SOURCE
        && let Some(slot) = registry().lock().unwrap().sources.get_mut((h & 0xFFFF) as usize)
    {
        *slot = None;
    }
    Ok(())
}

// ----------------------------------------------------------------------------------- properties

/// The source's properties, read from the camera the first time they are asked for.
fn source_properties(s: &Source) -> std::sync::MutexGuard<'_, Vec<Property>> {
    let mut props = s.properties.lock().unwrap();
    if let SourceKind::Usb(c) = &s.kind
        && !props.iter().any(|p| p.kind != KIND_NONE)
    {
        let fresh = c.properties();
        if !fresh.is_empty() {
            // Names asked for before keep their handles.
            for p in fresh {
                match props.iter_mut().find(|q| q.name == p.name) {
                    Some(q) => *q = p,
                    None => props.push(p),
                }
            }
        }
    }
    props
}

pub fn enumerate_source_properties(env: &mut JNIEnv, h: jint) -> Result<jobject> {
    let s = source(h)?;
    let handles: Vec<i32> = source_properties(&s)
        .iter()
        .enumerate()
        .filter(|(_, p)| p.kind != KIND_NONE)
        .map(|(i, _)| H_PROPERTY << 24 | (h & 0xFF) << 16 | i as i32)
        .collect();
    let array = env.new_int_array(handles.len() as i32)?;
    env.set_int_array_region(&array, 0, &handles)?;
    Ok(array.into_raw())
}

pub fn get_source_property(env: &mut JNIEnv, h: jint, name: jobject) -> Result<jint> {
    let name = jstring(env, name)?;
    let s = source(h)?;
    let mut props = source_properties(&s);
    let i = match props.iter().position(|p| p.name == name) {
        Some(i) => i,
        None => {
            props.push(Property::none(&name));
            props.len() - 1
        }
    };
    Ok(H_PROPERTY << 24 | (h & 0xFF) << 16 | i as i32)
}

pub fn get_sink_property(env: &mut JNIEnv, h: jint, name: jobject) -> Result<jint> {
    let name = jstring(env, name)?;
    let k = sink(h)?;
    let mut props = k.properties.lock().unwrap();
    let i = match props.iter().position(|p| p.name == name) {
        Some(i) => i,
        None => {
            props.push(Property::none(&name));
            props.len() - 1
        }
    };
    Ok(H_SINK_PROPERTY << 24 | (h & 0xFF) << 16 | i as i32)
}

/// A property handle's property, and where it lives.
fn property(h: jint) -> Result<(Property, Owner)> {
    let (kind, owner, index) = (h >> 24, (h >> 16) & 0xFF, (h & 0xFFFF) as usize);
    match kind {
        H_PROPERTY => {
            let s = source(H_SOURCE << 24 | owner)?;
            let p = s.properties.lock().unwrap().get(index).cloned();
            p.map(|p| (p, Owner::Source(s))).ok_or_else(|| Error::Arg(format!("no property {h:#x}")))
        }
        H_SINK_PROPERTY => {
            let k = sink(H_SINK << 24 | owner)?;
            let p = k.properties.lock().unwrap().get(index).cloned();
            p.map(|p| (p, Owner::Sink(k))).ok_or_else(|| Error::Arg(format!("no property {h:#x}")))
        }
        _ => Err(Error::Arg(format!("not a property handle: {h:#x}"))),
    }
}

enum Owner {
    Source(Arc<Source>),
    Sink(Arc<Sink>),
}

pub fn get_property_kind(_: &mut JNIEnv, h: jint) -> Result<jint> {
    Ok(property(h)?.0.kind)
}
pub fn get_property_name(env: &mut JNIEnv, h: jint) -> Result<jobject> {
    let name = property(h)?.0.name;
    new_string(env, &name)
}
pub fn get_property_min(_: &mut JNIEnv, h: jint) -> Result<jint> {
    Ok(property(h)?.0.min)
}
pub fn get_property_max(_: &mut JNIEnv, h: jint) -> Result<jint> {
    Ok(property(h)?.0.max)
}
pub fn get_property_step(_: &mut JNIEnv, h: jint) -> Result<jint> {
    Ok(property(h)?.0.step)
}
pub fn get_property_default(_: &mut JNIEnv, h: jint) -> Result<jint> {
    Ok(property(h)?.0.default)
}
pub fn get_enum_property_choices(env: &mut JNIEnv, h: jint) -> Result<jobject> {
    let choices = property(h)?.0.choices;
    string_array(env, &choices)
}

pub fn set_property(_: &mut JNIEnv, h: jint, value: jint) -> Result<()> {
    let (p, owner) = property(h)?;
    match owner {
        Owner::Source(s) => match &s.kind {
            SourceKind::Usb(c) => c.set(&p, value).map_err(|why| {
                log(LOG_WARNING, &format!("{}: {why}", c.name));
                Error::Cv(why)
            }),
            SourceKind::Raw(_) => Ok(()),
        },
        Owner::Sink(k) => {
            if let SinkKind::Mjpeg(server) = &k.kind {
                match p.name.as_str() {
                    "compression" => server.compression.store(value, std::sync::atomic::Ordering::Relaxed),
                    "default_compression" => server.default_compression.store(value, std::sync::atomic::Ordering::Relaxed),
                    _ => {}
                }
            }
            Ok(())
        }
    }
}

/// A property's value as a percentage of its range (cscore's `SetCameraBrightness` and the like).
fn set_percent(h: jint, name: &str, percent: jint) -> Result<()> {
    let c = usb(h)?;
    let s = source(h)?;
    let p = source_properties(&s).iter().find(|p| p.name == name).cloned();
    let Some(p) = p else {
        log(LOG_DEBUG, &format!("{}: no {name} to set", c.name));
        return Ok(());
    };
    let value = p.min + ((p.max - p.min) as i64 * i64::from(percent.clamp(0, 100)) / 100) as i32;
    c.set(&p, value).map_err(Error::Cv)
}

pub fn set_camera_brightness(_: &mut JNIEnv, h: jint, brightness: jint) -> Result<()> {
    set_percent(h, "brightness", brightness)
}

pub fn set_camera_exposure_auto(_: &mut JNIEnv, h: jint) -> Result<()> {
    let c = usb(h)?;
    let s = source(h)?;
    let p = source_properties(&s).iter().find(|p| p.name == "exposure_auto").cloned();
    match p {
        Some(p) => c.set(&p, 3).map_err(Error::Cv),
        None => Ok(()),
    }
}

pub fn set_camera_exposure_manual(_: &mut JNIEnv, h: jint, value: jint) -> Result<()> {
    set_percent(h, "raw_exposure_absolute", value)
}

// ----------------------------------------------------------------------------------- sinks

pub fn create_raw_sink(env: &mut JNIEnv, name: jobject, is_cv: jboolean) -> Result<jint> {
    let name = jstring(env, name)?;
    let i = add(
        &mut registry().lock().unwrap().sinks,
        Sink { name, kind: SinkKind::Raw { is_cv: is_cv != 0 }, source: Mutex::new(0), properties: Mutex::new(Vec::new()) },
    );
    Ok(H_SINK << 24 | i)
}

pub fn create_mjpeg_server(env: &mut JNIEnv, name: jobject, address: jobject, port: jint) -> Result<jint> {
    let (name, address) = (jstring(env, name)?, jstring(env, address)?);
    let server = Server::start(name.clone(), address, port);
    let compression = |n: &str, min: i32, default: i32| Property {
        name: n.to_owned(),
        kind: KIND_INTEGER,
        min,
        max: 100,
        step: 1,
        default,
        choices: Vec::new(),
        target: camera::Target::None,
    };
    let props = vec![compression("compression", -1, -1), compression("default_compression", 0, 80)];
    let i = add(
        &mut registry().lock().unwrap().sinks,
        Sink { name, kind: SinkKind::Mjpeg(server), source: Mutex::new(0), properties: Mutex::new(props) },
    );
    Ok(H_SINK << 24 | i)
}

pub fn get_sink_kind(_: &mut JNIEnv, h: jint) -> Result<jint> {
    Ok(match &sink(h)?.kind {
        SinkKind::Mjpeg(_) => SINK_MJPEG,
        SinkKind::Raw { is_cv: true } => SINK_CV,
        SinkKind::Raw { is_cv: false } => SINK_RAW,
    })
}

pub fn get_sink_name(env: &mut JNIEnv, h: jint) -> Result<jobject> {
    let name = sink(h)?.name.clone();
    new_string(env, &name)
}

pub fn get_sink_source(_: &mut JNIEnv, h: jint) -> Result<jint> {
    Ok(*sink(h)?.source.lock().unwrap())
}

pub fn set_sink_source(_: &mut JNIEnv, h: jint, src: jint) -> Result<()> {
    let k = sink(h)?;
    if let SinkKind::Mjpeg(server) = &k.kind {
        let raw = match src {
            0 => None,
            _ => match &source(src)?.kind {
                SourceKind::Raw(r) => Some(r.clone()),
                SourceKind::Usb(c) => {
                    return Err(Error::Unsupported(format!(
                        "HeliOS adapter: an MJPEG server streams a CvSource, not the camera {} directly",
                        c.name
                    )));
                }
            },
        };
        *server.source.lock().unwrap() = raw;
    }
    *k.source.lock().unwrap() = src;
    Ok(())
}

pub fn set_sink_enabled(_: &mut JNIEnv, h: jint, _enabled: jboolean) -> Result<()> {
    sink(h)?;
    Ok(())
}

pub fn get_sink_error(env: &mut JNIEnv, h: jint) -> Result<jobject> {
    let src = *sink(h)?.source.lock().unwrap();
    let e = match source(src).map(|s| match &s.kind {
        SourceKind::Usb(c) => c.error(),
        SourceKind::Raw(_) => String::new(),
    }) {
        Ok(e) => e,
        Err(_) => "no source".into(),
    };
    new_string(env, &e)
}

pub fn get_mjpeg_server_listen_address(env: &mut JNIEnv, h: jint) -> Result<jobject> {
    let a = match &sink(h)?.kind {
        SinkKind::Mjpeg(s) => s.address.clone(),
        SinkKind::Raw { .. } => return Err(Error::Arg("not an MJPEG server".into())),
    };
    new_string(env, &a)
}

pub fn get_mjpeg_server_port(_: &mut JNIEnv, h: jint) -> Result<jint> {
    match &sink(h)?.kind {
        SinkKind::Mjpeg(s) => Ok(s.port),
        SinkKind::Raw { .. } => Err(Error::Arg("not an MJPEG server".into())),
    }
}

pub fn release_sink(_: &mut JNIEnv, h: jint) -> Result<()> {
    if h >> 24 != H_SINK {
        return Ok(());
    }
    let released = registry().lock().unwrap().sinks.get_mut((h & 0xFFFF) as usize).and_then(Option::take);
    if let Some(k) = released
        && let SinkKind::Mjpeg(s) = &k.kind
    {
        s.stop();
    }
    Ok(())
}

/// The camera a raw sink reads.
fn sink_camera(h: jint) -> Result<Arc<Camera>> {
    let src = *sink(h)?.source.lock().unwrap();
    if src == 0 {
        return Err(Error::Cv("the sink has no source".into()));
    }
    usb(src)
}

/// `grabRawSinkFrameTimeout(sink, RawFrame, framePtr, timeout)`: the frame filled, the Java
/// `RawFrame` told (`setDataJNI` when its memory moved, else `setInfoJNI`), its time returned.
pub fn grab_raw_sink_frame_timeout(env: &mut JNIEnv, h: jint, frame_obj: jobject, ptr: jlong, timeout: jdouble) -> Result<jlong> {
    let cam = sink_camera(h)?;
    // SAFETY: the RawFrame's own native frame, used by this call only.
    let Some(frame) = (unsafe { WpiRawFrame::at(ptr) }) else { return Err(Error::Arg("null frame".into())) };
    let before = frame.data;
    let offset = now_offset_us(env)?;
    let time = cam.grab(frame, Duration::from_secs_f64(timeout.max(0.0)), 0, offset);
    // SAFETY: Java passes the RawFrame whose native object `ptr` is.
    let obj = unsafe { JObject::from_raw(frame_obj) };
    let info = [frame.width, frame.height, frame.stride, frame.pixel_format].map(JValue::Int);
    if frame.data != before && !frame.data.is_null() {
        // SAFETY: the frame's data, `size` bytes, alive until the frame is freed or refilled.
        let buf = unsafe { env.new_direct_byte_buffer(frame.data, frame.size)? };
        let args = [JValue::Object(&buf), info[0], info[1], info[2], info[3], JValue::Long(frame.timestamp), JValue::Int(frame.timestamp_src)];
        env.call_method(&obj, "setDataJNI", "(Ljava/nio/ByteBuffer;IIIIJI)V", &args)?;
    } else {
        let args = [info[0], info[1], info[2], info[3], JValue::Long(frame.timestamp), JValue::Int(frame.timestamp_src)];
        env.call_method(&obj, "setInfoJNI", "(IIIIJI)V", &args)?;
    }
    Ok(time)
}

/// PhotonVision's `CscoreExtras.grabRawSinkFrameTimeoutLastTime(sink, framePtr, timeout, lastTime)`.
pub fn grab_raw_sink_frame_timeout_last_time(env: &mut JNIEnv, h: jint, ptr: jlong, timeout: jdouble, last: jlong) -> Result<jlong> {
    let cam = sink_camera(h)?;
    // SAFETY: the RawFrame's own native frame, used by this call only.
    let Some(frame) = (unsafe { WpiRawFrame::at(ptr) }) else { return Err(Error::Arg("null frame".into())) };
    let offset = now_offset_us(env)?;
    Ok(cam.grab(frame, Duration::from_secs_f64(timeout.max(0.0)), last, offset))
}

/// PhotonVision's `CscoreExtras.wrapRawFrame(framePtr)`: a Mat over the frame's memory, no copy
/// (PhotonVision's `CVMat` keeps the frame alive with it).
pub fn wrap_raw_frame(_: &mut JNIEnv, ptr: jlong) -> Result<jlong> {
    // SAFETY: the RawFrame's native frame, alive while the Java CVMat holds it.
    let Some(frame) = (unsafe { WpiRawFrame::at(ptr) }) else { return Err(Error::Arg("null frame".into())) };
    let typ = rawframe::cv_type(frame.pixel_format);
    if frame.data.is_null() || frame.width <= 0 || frame.height <= 0 {
        return Ok(crate::mat::into_handle(crate::mat::Mat::default()));
    }
    let len = frame.stride as usize * frame.height as usize;
    // The frame's own storage, with its recipe; a buffer the adapter did not fill is wrapped as is.
    let storage = match crate::lazy::frame_storage_at(frame.data) {
        Some(s) if s.len() >= len => s,
        // SAFETY: `len` bytes of the frame's data; PhotonVision keeps the frame alive with the Mat.
        _ => unsafe { crate::mat::Storage::external(frame.data, len, true, Box::new(())) },
    };
    let m = crate::mat::Mat::over(storage, frame.height, frame.width, typ, frame.stride as usize, 0)?;
    Ok(crate::mat::into_handle(m))
}

// ----------------------------------------------------------------------------------- raw sources

pub fn create_raw_source(env: &mut JNIEnv, name: jobject, is_cv: jboolean, pf: jint, width: jint, height: jint, fps: jint) -> Result<jint> {
    let name = jstring(env, name)?;
    let raw = Arc::new(RawSource::new(name, is_cv != 0, VideoMode { pixel_format: pf, width, height, fps }));
    let i = add(
        &mut registry().lock().unwrap().sources,
        Source { kind: SourceKind::Raw(raw), properties: Mutex::new(Vec::new()) },
    );
    Ok(H_SOURCE << 24 | i)
}

/// `putRawSourceFrameData(source, data, size, width, height, stride, pixelFormat)`.
pub fn put_raw_source_frame_data(_: &mut JNIEnv, h: jint, data: jlong, size: jint, width: jint, height: jint, stride: jint, pf: jint) -> Result<()> {
    let SourceKind::Raw(raw) = &source(h)?.kind else { return Err(Error::Arg("not a CvSource".into())) };
    if data == 0 || size <= 0 {
        return Ok(());
    }
    let (size, width, height, stride) = (size as usize, width.max(0) as usize, height.max(0) as usize, stride.max(0) as usize);
    // Nobody watching: the frame is not kept, so its pixels need not be made (or drawn).
    raw.put(|p| {
        (p.width, p.height, p.stride, p.pixel_format, p.drawing) = (width, height, stride, pf, None);
        // Pixels not made yet are made where the stream keeps them, not in the Mat and then copied.
        let recipe = crate::lazy::recipe_at(data as usize).filter(|r| {
            let laid = (r.out.rows, r.out.cols, r.out.step) == (height, width, stride);
            pf == rawframe::BGR && r.out.typ == crate::mat::make_type(crate::mat::CV_8U, 3) && laid && size == stride * height && !matches!(r.base, crate::lazy::Base::InPlace)
        });
        match recipe {
            Some(recipe) => match recipe.grey_and_drawing() {
                Some((grey, drawing)) => {
                    (p.stride, p.pixel_format, p.drawing) = (width, rawframe::GRAY, Some(drawing));
                    p.data.resize(width * height, 0);
                    grey.run(&mut p.data);
                }
                None => {
                    p.data.resize(size, 0);
                    recipe.run(&mut p.data);
                }
            },
            None => {
                crate::lazy::fill_at(data as usize);
                p.data.clear();
                // SAFETY: CvSource.putFrame passes its Mat's data and size, valid for this call.
                p.data.extend_from_slice(unsafe { std::slice::from_raw_parts(data as *const u8, size) });
            }
        }
    });
    Ok(())
}

// ----------------------------------------------------------------------------------- listeners

/// cscore's event pollers. CameraServer's own listener (made when the class loads) only mirrors
/// sources into NetworkTables' `CameraPublisher` table, for dashboards; PhotonVision listens to
/// nothing itself. So listeners are taken and no events are sent: `pollListener` waits until its
/// poller is destroyed, then returns no events (which ends `VideoListener`'s thread, as in cscore).
#[derive(Default)]
struct Pollers {
    next: i32,
    live: Vec<i32>,
}

fn pollers() -> &'static (Mutex<Pollers>, std::sync::Condvar) {
    static P: OnceLock<(Mutex<Pollers>, std::sync::Condvar)> = OnceLock::new();
    P.get_or_init(Default::default)
}

const H_POLLER: i32 = 0x48;
const H_LISTENER: i32 = 0x46;

pub fn create_listener_poller(_: &mut JNIEnv) -> Result<jint> {
    let mut p = pollers().0.lock().unwrap();
    p.next += 1;
    let h = H_POLLER << 24 | p.next;
    p.live.push(h);
    Ok(h)
}

pub fn destroy_listener_poller(_: &mut JNIEnv, h: jint) -> Result<()> {
    let (lock, woken) = pollers();
    lock.lock().unwrap().live.retain(|&p| p != h);
    woken.notify_all();
    Ok(())
}

pub fn add_polled_listener(_: &mut JNIEnv, poller: jint, _event_mask: jint, _immediate_notify: jboolean) -> Result<jint> {
    let mut p = pollers().0.lock().unwrap();
    if !p.live.contains(&poller) {
        return Err(Error::Arg(format!("no listener poller {poller:#x}")));
    }
    p.next += 1;
    Ok(H_LISTENER << 24 | p.next)
}

pub fn remove_listener(_: &mut JNIEnv, _listener: jint) -> Result<()> {
    Ok(())
}

pub fn poll_listener(env: &mut JNIEnv, poller: jint) -> Result<jobject> {
    let (lock, woken) = pollers();
    let mut p = lock.lock().unwrap();
    while p.live.contains(&poller) {
        p = woken.wait(p).unwrap();
    }
    drop(p);
    Ok(env.new_object_array(0, "org/wpilib/vision/camera/VideoEvent", JObject::null())?.into_raw())
}
