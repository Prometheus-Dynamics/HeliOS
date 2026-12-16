//! The native adapter: one library standing in for the native libraries upstream PhotonVision's
//! Java loads (release pinned in `packaging/upstream.toml`; its Java and UI run unmodified, its native
//! libraries removed), over Eidos and Styx. It takes the place of `opencv_java4130` (OpenCV's Java
//! API), `apriltagjni` (WPILib's AprilTagJNI), `cscorejni` (WPILib's CameraServerJNI) and
//! `photontargetingJNI` (photon-targeting's JNI). The overlay jar (`packaging/payload.py overlay`)
//! lists it to PhotonVision's own loader under a file name containing all four names, so each of
//! them loads this library, and upstream's are not in the payload at all.
//!
//! - The JNI exports are generated (`build.rs`) from `natives.list`, every native the jars declare.
//!   A native named in `natives.table` calls its implementation here. Any other, and a case an implementation does not
//!   provide, throws nothing: it says once in the log what is missing ([`missing`]) and returns zero, leaving its output
//!   as it was. A missing function thrown into PhotonVision's camera thread outside its pipeline's own catch (its HSV
//!   threshold, when a camera's type is Reflective or Colored Shape) ends that thread, and the camera with it, until
//!   PhotonVision is started again; a frame with nothing found in it is all a team sees instead.
//! - `tools/natives.py check` is the build check: every native PhotonVision's bytecode reaches is
//!   implemented, or listed in `pending.list` with the step that implements it.
//! - The image object is the adapter's own [`mat::Mat`]; OpenCV's `nativeObj` is a pointer to one.
//! - Conversions happen here only where the two sides differ in scale, unit or convention.
//!   A small numeric difference stays as Eidos computes it.

// The implementations take the JVM's handles (nativeObj pointers, jobject) exactly as OpenCV's and
// WPILib's natives do; the generated `extern "system"` exports are the unsafe boundary, and each
// dereference here is checked (`mat::mat`, `detector`) or carries a SAFETY note. Their argument
// lists are the Java natives' own.
#![allow(clippy::not_unsafe_ptr_arg_deref, clippy::too_many_arguments)]

pub mod apriltag;
pub mod aruco;
pub mod calib3d;
pub mod calibrate;
pub mod color;
pub mod cscore;
pub mod draw;
mod hershey;
pub mod imgcodecs;
pub mod filelog;
pub mod imgproc;
pub mod linalg;
pub mod lazy;
pub mod mat;
pub mod par;
mod pose_quality;
pub mod resize;
pub mod subpix;
pub mod timesync;
pub mod unjpeg;
#[cfg(test)]
mod truth_tests;

use std::panic::{AssertUnwindSafe, catch_unwind};

use jni::JNIEnv;

/// Why an adapted call failed, as the Java exception it becomes.
#[derive(Debug)]
pub enum Error {
    /// OpenCV's own error (`cv::Exception` → `org.opencv.core.CvException`).
    Cv(String),
    /// A bad argument (`IllegalArgumentException`).
    Arg(String),
    /// A case the adapter does not provide (`UnsupportedOperationException`).
    Unsupported(String),
    /// A JNI call failed; its Java exception, if any, is already pending.
    Jni(jni::errors::Error),
}

impl From<jni::errors::Error> for Error {
    fn from(e: jni::errors::Error) -> Self {
        Error::Jni(e)
    }
}

pub type Result<T> = std::result::Result<T, Error>;

pub fn cv<T>(message: impl Into<String>) -> Result<T> {
    Err(Error::Cv(message.into()))
}

/// The value an export returns when it has thrown.
pub trait Zero {
    const ZERO: Self;
}
impl Zero for () {
    const ZERO: Self = ();
}
macro_rules! zero {
    ($($t:ty = $v:expr),*) => { $(impl Zero for $t { const ZERO: Self = $v; })* };
}
zero!(i8 = 0, u8 = 0, u16 = 0, i16 = 0, i32 = 0, i64 = 0, f32 = 0.0, f64 = 0.0);
impl Zero for jni::sys::jobject {
    const ZERO: Self = std::ptr::null_mut();
}

/// Run one adapted native: errors become Java exceptions and a panic never unwinds into the JVM.
pub fn jcall<R: Zero>(
    raw: *mut jni::sys::JNIEnv,
    what: &str,
    body: impl for<'l> FnOnce(&mut JNIEnv<'l>) -> Result<R>,
) -> R {
    // SAFETY: `raw` is the JNIEnv the JVM passed to this native, valid for the call.
    let Ok(mut env) = (unsafe { JNIEnv::from_raw(raw) }) else {
        return R::ZERO;
    };
    let outcome = catch_unwind(AssertUnwindSafe(|| body(&mut env)));
    let (class, message) = match outcome {
        Ok(Ok(value)) => return value,
        Ok(Err(Error::Cv(m))) => ("org/opencv/core/CvException", format!("HeliOS adapter: {what}: {m}")),
        Ok(Err(Error::Arg(m))) => ("java/lang/IllegalArgumentException", format!("{what}: {m}")),
        Ok(Err(Error::Unsupported(m))) => {
            missing(&format!("HeliOS adapter: {what}: {m}"));
            return R::ZERO;
        }
        Ok(Err(Error::Jni(e))) => ("java/lang/IllegalStateException", format!("HeliOS adapter: {what}: JNI: {e}")),
        Err(_) => ("java/lang/IllegalStateException", format!("HeliOS adapter: {what} panicked")),
    };
    if !env.exception_check().unwrap_or(true) {
        let _ = env.throw_new(class, message);
    }
    R::ZERO
}

/// The body of every generated stub.
pub fn unsupported(_raw: *mut jni::sys::JNIEnv, message: &str) {
    missing(message);
}

/// What the adapter was asked for and does not provide: said once in the log, the first time. PhotonVision asks again
/// at each frame.
pub fn missing(message: &str) {
    static SAID: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());
    let mut said = SAID.lock().unwrap_or_else(|e| e.into_inner());
    if !said.iter().any(|m| m == message) {
        eprintln!("[ERROR] {message}; nothing is done instead (said once)");
        said.push(message.to_owned());
    }
}

/// `org.photonvision.addon.Notice.tell(String, int)`, the add-on's own Java (start/java/.../Notice.java): `text`'s
/// lines over every streamed picture for `seconds` ([`cscore::mjpeg::tell_for`]).
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_photonvision_addon_Notice_tell(
    raw: *mut jni::sys::JNIEnv,
    _class: jni::sys::jclass,
    text: jni::sys::jstring,
    seconds: jni::sys::jint,
) {
    jcall(raw, "Notice.tell", |env| {
        // SAFETY: `text` is the String the JVM passed to this native.
        let text = unsafe { jni::objects::JString::from_raw(text) };
        let text: String = env.get_string(&text)?.into();
        let long = std::time::Duration::from_secs(seconds.clamp(1, 600) as u64);
        cscore::mjpeg::tell_for(text.lines().map(str::to_owned).collect(), long);
        Ok(())
    })
}

#[allow(clippy::all, unused_variables)]
mod exports {
    include!(concat!(env!("OUT_DIR"), "/adapter_exports.rs"));
}
