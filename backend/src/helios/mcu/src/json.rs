//! Zero-allocation `#![no_std]` JSON and HTTP wire writer.
//!
//! Writes strictly into a caller-supplied `&mut [u8]` slice with zero heap allocation,
//! zero `core::fmt`, zero soft-float, and zero 64-bit divisions on 32-bit MCUs.

/// Fixed-slice byte writer that tracks truncation cleanly without panicking.
pub struct BufWriter<'a> {
    buf: &'a mut [u8],
    pos: usize,
    overflowed: bool,
}

impl<'a> BufWriter<'a> {
    #[inline]
    pub fn new(buf: &'a mut [u8]) -> Self {
        Self { buf, pos: 0, overflowed: false }
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.pos
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.pos == 0
    }

    #[inline]
    pub fn overflowed(&self) -> bool {
        self.overflowed
    }

    #[inline]
    pub fn as_bytes(&self) -> &[u8] {
        &self.buf[..self.pos]
    }

    #[inline]
    pub fn push_byte(&mut self, b: u8) {
        if self.pos < self.buf.len() {
            self.buf[self.pos] = b;
            self.pos += 1;
        } else {
            core::hint::cold_path();
            self.overflowed = true;
        }
    }

    #[inline]
    pub fn push_bytes(&mut self, bytes: &[u8]) {
        let avail = self.buf.len().saturating_sub(self.pos);
        let take = bytes.len().min(avail);
        self.buf[self.pos..self.pos + take].copy_from_slice(&bytes[..take]);
        self.pos += take;
        if take < bytes.len() {
            core::hint::cold_path();
            self.overflowed = true;
        }
    }

    #[inline]
    pub fn push_str(&mut self, s: &str) {
        self.push_bytes(s.as_bytes());
    }

    /// Writes a JSON-escaped quoted string (`"..."`).
    pub fn push_json_str(&mut self, s: &str) {
        self.push_byte(b'"');
        for &b in s.as_bytes() {
            match b {
                b'"' => self.push_bytes(b"\\\""),
                b'\\' => self.push_bytes(b"\\\\"),
                b'\n' => self.push_bytes(b"\\n"),
                b'\r' => self.push_bytes(b"\\r"),
                b'\t' => self.push_bytes(b"\\t"),
                0x00..=0x1F => {
                    const HEX: &[u8; 16] = b"0123456789abcdef";
                    self.push_bytes(b"\\u00");
                    self.push_byte(HEX[(b >> 4) as usize]);
                    self.push_byte(HEX[(b & 0x0F) as usize]);
                }
                _ => self.push_byte(b),
            }
        }
        self.push_byte(b'"');
    }

    /// Writes an unsigned 32-bit decimal integer via `core::fmt::NumBuffer` (zero heap,
    /// zero `core::fmt::Formatter` machinery; uses a compact loop on Xtensa `+esp` 1.97).
    #[inline]
    pub fn push_u32(&mut self, n: u32) {
        #[cfg(not(target_arch = "xtensa"))]
        {
            let mut buf = core::fmt::NumBuffer::new();
            self.push_str(n.format_into(&mut buf));
        }
        #[cfg(target_arch = "xtensa")]
        {
            if n == 0 {
                self.push_byte(b'0');
                return;
            }
            let mut v = n;
            let mut tmp = [0u8; 10];
            let mut i = 0usize;
            while v > 0 {
                let q = v / 10;
                tmp[i] = b'0' + (v - q * 10) as u8;
                i += 1;
                v = q;
            }
            while i > 0 {
                i -= 1;
                self.push_byte(tmp[i]);
            }
        }
    }

    /// Writes a signed 32-bit decimal integer without `core::fmt`.
    pub fn push_i32(&mut self, n: i32) {
        if n < 0 {
            self.push_byte(b'-');
            self.push_u32(n.unsigned_abs());
        } else {
            self.push_u32(n as u32);
        }
    }

    /// Writes an unsigned 64-bit integer using chunked 32-bit decimal formatting (avoiding
    /// `u64` division helpers on 32-bit MCUs via repeated `1_000_000_000` subtraction for typical
    /// millisecond/nanosecond ranges, or binary double-dabble).
    pub fn push_u64(&mut self, n: u64) {
        if n <= u64::from(u32::MAX) {
            self.push_u32(n as u32);
            return;
        }
        // Double-dabble (shift-add-3) converts any u64 to 20 BCD digits using shifts & adds only
        // (ZERO 64-bit division instructions on RV32IMC/RV32IMAFC!).
        let mut digits = [0u8; 20];
        let mut shift = 64u32;
        while shift > 0 {
            shift -= 1;
            for d in &mut digits {
                if *d >= 5 {
                    *d += 3;
                }
            }
            let mut carry = ((n >> shift) & 1) as u8;
            let mut idx = 20usize;
            while idx > 0 {
                idx -= 1;
                let v = (digits[idx] << 1) | carry;
                carry = v >> 4;
                digits[idx] = v & 0x0F;
            }
        }
        let mut started = false;
        for d in digits {
            if d != 0 || started {
                started = true;
                self.push_byte(b'0' + d);
            }
        }
        if !started {
            self.push_byte(b'0');
        }
    }

    /// Writes a fixed-point value in tenths (e.g. `374` -> `37.4`).
    pub fn push_u32_tenths(&mut self, v: u32) {
        let whole = v / 10;
        let frac = v - whole * 10;
        self.push_u32(whole);
        self.push_byte(b'.');
        self.push_byte(b'0' + frac as u8);
    }

    /// Writes a signed fixed-point value in tenths (e.g. `-125` -> `-12.5`).
    pub fn push_i32_tenths(&mut self, v: i32) {
        if v < 0 {
            self.push_byte(b'-');
            self.push_u32_tenths(v.unsigned_abs());
        } else {
            self.push_u32_tenths(v as u32);
        }
    }

    /// Writes a fixed-point value in hundredths (e.g. `1234` -> `12.34`).
    pub fn push_u32_hundredths(&mut self, v: u32) {
        let whole = v / 100;
        let rem = v - whole * 100;
        let d1 = rem / 10;
        let d0 = rem - d1 * 10;
        self.push_u32(whole);
        self.push_byte(b'.');
        self.push_byte(b'0' + d1 as u8);
        self.push_byte(b'0' + d0 as u8);
    }

    /// Writes a signed fixed-point value in thousandths (e.g. `-1234` -> `-1.234`, ideal for meters).
    pub fn push_i32_millis(&mut self, v: i32) {
        let abs = if v < 0 {
            self.push_byte(b'-');
            v.unsigned_abs()
        } else {
            v as u32
        };
        let whole = abs / 1000;
        let rem = abs - whole * 1000;
        let d2 = rem / 100;
        let rem2 = rem - d2 * 100;
        let d1 = rem2 / 10;
        let d0 = rem2 - d1 * 10;
        self.push_u32(whole);
        self.push_byte(b'.');
        self.push_byte(b'0' + d2 as u8);
        self.push_byte(b'0' + d1 as u8);
        self.push_byte(b'0' + d0 as u8);
    }

    #[inline]
    pub fn push_bool(&mut self, v: bool) {
        self.push_bytes(if v { b"true" } else { b"false" });
    }
}

/// Fixed-capacity ASCII/UTF-8 string stack buffer (`#![no_std]`, zero alloc).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FixedStr<const N: usize> {
    bytes: [u8; N],
    len: usize,
}

impl<const N: usize> Default for FixedStr<N> {
    fn default() -> Self {
        Self::new()
    }
}

impl<const N: usize> FixedStr<N> {
    #[inline]
    pub const fn new() -> Self {
        Self { bytes: [0u8; N], len: 0 }
    }

    pub fn from_str_trunc(s: &str) -> Self {
        let mut out = Self::new();
        out.set(s);
        out
    }

    pub fn set(&mut self, s: &str) {
        let take = s.floor_char_boundary(N);
        self.bytes[..take].copy_from_slice(&s.as_bytes()[..take]);
        self.len = take;
    }

    #[inline]
    pub fn as_str(&self) -> &str {
        core::str::from_utf8(&self.bytes[..self.len]).unwrap_or("")
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }
}
