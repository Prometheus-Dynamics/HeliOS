//! The text of a panic, kept across the restart that follows it. The panic handler writes the record in memory a
//! restart leaves as it was (the chip's RTC fast memory, `esp::panic`); the next boot takes it once, says it in the
//! journal and serves it as the board's `last_panic` for that whole boot. A record is a magic number, the text's length, its CRC-32
//! and the text: memory that never held one (a power-on) fails the check and is no record.

use alloc::string::String;
use core::fmt;

/// The most text a record keeps: the message, where it was, and the backtrace's addresses.
pub const PANIC_TEXT_MAX: usize = 1024;

/// A backtrace's frames up to its entry frame. The walk follows frame pointers, and the entry frame's (`_start`'s)
/// points at itself, so past it the walk gives the same return address (`pc`) again until its buffer is full: the
/// frames end at the first one the next repeats.
pub fn up_to_entry<T>(frames: &[T], pc: impl Fn(&T) -> usize) -> &[T] {
    let end = frames
        .windows(2)
        .position(|w| pc(&w[0]) == pc(&w[1]))
        .map_or(frames.len(), |i| i + 1);
    &frames[..end]
}

/// `HPNC`, little-endian.
const MAGIC: u32 = u32::from_le_bytes(*b"HPNC");

/// A panic's text, as memory that survives a restart holds it.
#[repr(C)]
pub struct PanicRecord {
    magic: u32,
    len: u32,
    crc: u32,
    text: [u8; PANIC_TEXT_MAX],
}

impl PanicRecord {
    pub const fn empty() -> Self {
        Self {
            magic: 0,
            len: 0,
            crc: 0,
            text: [0; PANIC_TEXT_MAX],
        }
    }

    /// Starts a record: what is written through the writer is its text (past [`PANIC_TEXT_MAX`] bytes, cut), and
    /// [`PanicWriter::seal`] makes it a record the next boot takes.
    pub fn writer(&mut self) -> PanicWriter<'_> {
        self.magic = 0;
        self.len = 0;
        PanicWriter { record: self }
    }

    /// The text written so far (cut to whole UTF-8 characters).
    pub fn text(&self) -> &str {
        let len = (self.len as usize).min(PANIC_TEXT_MAX);
        match core::str::from_utf8(&self.text[..len]) {
            Ok(text) => text,
            Err(error) => core::str::from_utf8(&self.text[..error.valid_up_to()]).unwrap_or(""),
        }
    }

    /// The record's text, once: a whole record is taken and cleared; anything else (a power-on's memory, a cut
    /// write) is no record, and is cleared too.
    pub fn take(&mut self) -> Option<String> {
        let len = self.len as usize;
        let whole = self.magic == MAGIC
            && len <= PANIC_TEXT_MAX
            && crate::stored::crc32(&self.text[..len]) == self.crc;
        let text = whole.then(|| String::from(self.text()));
        self.magic = 0;
        self.len = 0;
        text
    }
}

/// Writes a record's text ([`PanicRecord::writer`]); never fails, past the room it cuts.
pub struct PanicWriter<'a> {
    record: &'a mut PanicRecord,
}

impl PanicWriter<'_> {
    /// Makes what was written a record the next boot takes.
    pub fn seal(self) {
        let len = self.record.len as usize;
        self.record.crc = crate::stored::crc32(&self.record.text[..len]);
        self.record.magic = MAGIC;
    }
}

impl fmt::Write for PanicWriter<'_> {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        let at = self.record.len as usize;
        let n = s.len().min(PANIC_TEXT_MAX - at);
        self.record.text[at..at + n].copy_from_slice(&s.as_bytes()[..n]);
        self.record.len = (at + n) as u32;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use core::fmt::Write;

    use super::*;

    #[test]
    fn a_backtrace_ends_at_the_entry_frame() {
        let pcs = |frames: &[usize]| up_to_entry(frames, |&pc| pc).to_vec();
        assert_eq!(pcs(&[1, 2, 3, 3, 3, 3]), [1, 2, 3]);
        assert_eq!(pcs(&[1, 2, 3]), [1, 2, 3]);
        assert_eq!(pcs(&[7, 7]), [7]);
        assert!(pcs(&[]).is_empty());
    }

    #[test]
    fn a_sealed_record_is_taken_once_and_memory_that_held_none_is_no_record() {
        let mut record = PanicRecord::empty();
        let mut w = record.writer();
        write!(
            w,
            "panicked at src/orion.rs:42:9:\nsupport.panic\nbacktrace: 0x{:x}",
            0x4200_1234u32
        )
        .unwrap();
        w.seal();
        assert_eq!(
            record.take().as_deref(),
            Some("panicked at src/orion.rs:42:9:\nsupport.panic\nbacktrace: 0x42001234")
        );
        assert_eq!(record.take(), None, "taken once");

        // A power-on's memory: any bytes, no record.
        let mut noise = PanicRecord {
            magic: MAGIC,
            len: 12,
            crc: 0xDEAD_BEEF,
            text: [0x5A; PANIC_TEXT_MAX],
        };
        assert_eq!(noise.take(), None, "a CRC that does not match is no record");
        let mut noise = PanicRecord {
            magic: MAGIC,
            len: u32::MAX,
            crc: 0,
            text: [0; PANIC_TEXT_MAX],
        };
        assert_eq!(noise.take(), None, "a length past the room is no record");

        // A write the restart cut before the seal is no record either.
        let mut record = PanicRecord::empty();
        let mut w = record.writer();
        write!(w, "half").unwrap();
        assert_eq!(record.take(), None);
    }

    #[test]
    fn a_long_text_is_cut_at_the_room_and_at_a_whole_character() {
        let mut record = PanicRecord::empty();
        let mut w = record.writer();
        write!(w, "{}", "x".repeat(PANIC_TEXT_MAX - 1)).unwrap();
        write!(w, "é and more").unwrap();
        w.seal();
        let text = record.take().expect("a record");
        assert_eq!(
            text.len(),
            PANIC_TEXT_MAX - 1,
            "the half character is left out"
        );
        assert!(text.chars().all(|c| c == 'x'));
    }
}
