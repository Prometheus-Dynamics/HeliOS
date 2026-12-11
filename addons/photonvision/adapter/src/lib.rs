//! The native adapter: one library standing in for the native libraries upstream PhotonVision's
//! Java loads (release pinned in `packaging/upstream.toml`; its Java and UI run unmodified, its native
//! libraries removed), over Eidos and Styx. It takes the place of `opencv_java4130` (OpenCV's Java
//! API), `apriltagjni` (WPILib's AprilTagJNI), `cscorejni` (WPILib's CameraServerJNI) and
//! `photontargetingJNI` (photon-targeting's JNI). The overlay jar (`packaging/payload.py overlay`)
//! lists it to PhotonVision's own loader under a file name containing all four names, so each of
//! them loads this library, and upstream's are not in the payload at all.
//!
//! - The JNI exports are generated (`build.rs`) from `natives.list`, every native the jars declare.
//!   A native named in `natives.table` calls its implementation here; any other throws
//!   `UnsupportedOperationException` naming the library and function.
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
pub mod calib3d;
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
pub mod resize;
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
            ("java/lang/UnsupportedOperationException", format!("HeliOS adapter: {what}: {m}"))
        }
        Ok(Err(Error::Jni(e))) => ("java/lang/IllegalStateException", format!("HeliOS adapter: {what}: JNI: {e}")),
        Err(_) => ("java/lang/IllegalStateException", format!("HeliOS adapter: {what} panicked")),
    };
    if !env.exception_check().unwrap_or(true) {
        let _ = env.throw_new(class, message);
    }
    R::ZERO
}

/// The body of every generated stub: throw `UnsupportedOperationException(message)`.
pub fn unsupported(raw: *mut jni::sys::JNIEnv, message: &str) {
    // SAFETY: as in `jcall`.
    if let Ok(mut env) = unsafe { JNIEnv::from_raw(raw) } {
        let _ = env.throw_new("java/lang/UnsupportedOperationException", message);
    }
}

#[allow(clippy::all, unused_variables)]
mod exports {
    include!(concat!(env!("OUT_DIR"), "/adapter_exports.rs"));
}
