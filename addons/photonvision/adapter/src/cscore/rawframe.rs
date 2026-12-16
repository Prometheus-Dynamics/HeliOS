//! wpiutil's `WPI_RawFrame` (`wpi/util/RawFrame.h`, 2027): the frame cscore fills for
//! `CvSink.grabFrame` and PhotonVision's `CscoreExtras`. Its memory is allocated and freed the
//! way wpiutil does (`WPI_AllocateRawFrameData`, `WPI_FreeRawFrameData`: `malloc`, and `free` or
//! the frame's own `freeFunc`), so wpiutil frees what the adapter allocated.

use std::ffi::c_void;

/// The pixel formats of `org.wpilib.util.PixelFormat` (its ordinal is the value).
pub const UNKNOWN: i32 = 0;
pub const MJPEG: i32 = 1;
pub const YUYV: i32 = 2;
pub const BGR: i32 = 4;
pub const GRAY: i32 = 5;
pub const BGRA: i32 = 8;

/// `WPI_RawFrame`, 0x48 bytes on 64-bit Linux.
#[repr(C)]
pub struct WpiRawFrame {
    pub data: *mut u8,
    pub free_func: Option<unsafe extern "C" fn(*mut c_void, *mut c_void, usize)>,
    pub free_cb_data: *mut c_void,
    pub capacity: usize,
    pub size: usize,
    pub pixel_format: i32,
    pub width: i32,
    pub height: i32,
    pub stride: i32,
    /// Microseconds on `wpi::util::Now()`'s base.
    pub timestamp: i64,
    pub timestamp_src: i32,
}

const _: () = assert!(std::mem::size_of::<WpiRawFrame>() == 0x48);

impl WpiRawFrame {
    /// The frame behind a `RawFrame.getNativeObj()` pointer.
    ///
    /// # Safety
    /// `ptr` is a live `WPI_RawFrame` (wpiutil's `allocateRawFrame`) that no other thread uses.
    pub unsafe fn at<'a>(ptr: i64) -> Option<&'a mut WpiRawFrame> {
        // SAFETY: as the caller promises.
        unsafe { (ptr as *mut WpiRawFrame).as_mut() }
    }

    /// `WPI_AllocateRawFrameData`: at least `size` bytes of data, keeping the current buffer when
    /// it is big enough.
    pub fn reserve(&mut self, size: usize) -> bool {
        if self.capacity >= size && !self.data.is_null() {
            return true;
        }
        self.free();
        // SAFETY: plain allocation; freed by `free` here or by wpiutil's `WPI_FreeRawFrameData`.
        let data = unsafe { libc::malloc(size.max(1)) }.cast::<u8>();
        if data.is_null() {
            return false;
        }
        self.data = data;
        self.capacity = size;
        self.size = 0;
        true
    }

    /// `WPI_FreeRawFrameData`.
    fn free(&mut self) {
        if !self.data.is_null() {
            match self.free_func {
                // SAFETY: the frame's own release function for its own data, as wpiutil calls it.
                Some(f) => unsafe { f(self.free_cb_data, self.data.cast(), self.capacity) },
                // SAFETY: data with no release function is malloc'd (wpiutil's rule).
                None => unsafe { libc::free(self.data.cast()) },
            }
        }
        self.data = std::ptr::null_mut();
        self.free_func = None;
        self.free_cb_data = std::ptr::null_mut();
        self.capacity = 0;
    }

    /// The data as a byte slice of `capacity` bytes.
    pub fn bytes(&mut self) -> &mut [u8] {
        if self.data.is_null() {
            return &mut [];
        }
        // SAFETY: `data` holds `capacity` bytes this frame owns.
        unsafe { std::slice::from_raw_parts_mut(self.data, self.capacity) }
    }
}

/// OpenCV's type for a frame of `pixel_format`, as PhotonVision's `wrapRawFrame` maps it.
pub fn cv_type(pixel_format: i32) -> i32 {
    match pixel_format {
        YUYV | 3 | 6 | 7 => 8, // CV_8UC2: YUYV, RGB565, Y16, UYVY
        BGR => 16,             // CV_8UC3
        BGRA => 24,            // CV_8UC4
        _ => 0,                // CV_8UC1: GRAY, MJPEG, UNKNOWN
    }
}
