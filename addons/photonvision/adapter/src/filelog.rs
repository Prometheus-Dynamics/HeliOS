//! photon-targeting's `QueuedFileLogger` natives, as the pinned release has them
//! (`photon-targeting/src/main/native/jni/FileLoggerExtrasJNI.cpp` over WPILib's
//! `wpi::log::FileLogger`). PhotonVision's `KernelLogLogger` follows `/var/log/kern.log` with it,
//! asking once a second for what was appended.
//!
//! - The original opens the file, seeks to its end, and from a thread woken by inotify appends what
//!   was written to a buffer that `getNewLines` swaps out. Here `getNewLines` reads, from the same
//!   open file, what was appended since the last call: the same text at the same calls, with no
//!   thread. Like the original it follows the file it opened (a rotated log is not reopened) and
//!   gives nothing for a file it could not open.
//! - Nothing new gives null, as the original's empty buffer does (Java then returns no lines; an
//!   empty string would log an empty line every second). The original hands its buffer to
//!   `NewStringUTF` unterminated and unchecked; here it is the bytes read, decoded lossily.
//! - A null handle prints and returns, as the original's `CHECK_PTR` does.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};

use jni::JNIEnv;
use jni::objects::JString;
use jni::sys::{jlong, jobject};

use super::Result;

pub struct FileFollower {
    file: Option<File>,
}

impl FileFollower {
    pub fn open(path: &str) -> Self {
        let file = File::open(path).ok().and_then(|mut f| f.seek(SeekFrom::End(0)).ok().map(|_| f));
        FileFollower { file }
    }

    /// What was appended since the last call, or `None` if nothing was.
    pub fn new_text(&mut self) -> Option<String> {
        let mut buf = Vec::new();
        self.file.as_mut()?.read_to_end(&mut buf).ok()?;
        (!buf.is_empty()).then(|| String::from_utf8_lossy(&buf).into_owned())
    }
}

fn null(what: &str) {
    eprintln!("Got invalid pointer?? {what}");
}

fn follower<'a>(h: jlong) -> Option<&'a mut FileFollower> {
    // SAFETY: a handle from `create`, not yet destroyed; QueuedFileLogger calls under its own lock.
    (h != 0).then(|| unsafe { &mut *(h as *mut FileFollower) })
}

// --- photon-targeting's natives (org/photonvision/jni/QueuedFileLogger)

pub fn create(env: &mut JNIEnv, path: jobject) -> Result<jlong> {
    // SAFETY: QueuedFileLogger.create passes a String.
    let path = unsafe { JString::from_raw(path) };
    let path: String = env.get_string(&path)?.into();
    Ok(Box::into_raw(Box::new(FileFollower::open(&path))) as jlong)
}

pub fn destroy(_: &mut JNIEnv, h: jlong) -> Result<()> {
    if h == 0 {
        null("QueuedFileLogger.destroy");
        return Ok(());
    }
    // SAFETY: as in `follower`; Java zeroes its handle after this call.
    drop(unsafe { Box::from_raw(h as *mut FileFollower) });
    Ok(())
}

pub fn get_new_lines(env: &mut JNIEnv, h: jlong) -> Result<jobject> {
    let Some(f) = follower(h) else {
        null("QueuedFileLogger.getNewLines");
        return Ok(std::ptr::null_mut());
    };
    match f.new_text() {
        Some(text) => Ok(env.new_string(text)?.into_raw()),
        None => Ok(std::ptr::null_mut()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn follows_what_is_appended_after_open() {
        let dir = std::env::temp_dir().join(format!("pvadapter-filelog-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("kern.log");
        std::fs::write(&path, "before open\n").unwrap();
        let mut f = FileFollower::open(path.to_str().unwrap());
        assert_eq!(f.new_text(), None, "what was there before open is not given");
        let mut w = std::fs::OpenOptions::new().append(true).open(&path).unwrap();
        w.write_all(b"one\ntwo\n").unwrap();
        assert_eq!(f.new_text().as_deref(), Some("one\ntwo\n"));
        assert_eq!(f.new_text(), None);
        w.write_all(b"three").unwrap();
        assert_eq!(f.new_text().as_deref(), Some("three"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_missing_file_gives_nothing() {
        let mut f = FileFollower::open("/nonexistent/pvadapter/kern.log");
        assert_eq!(f.new_text(), None);
    }
}
