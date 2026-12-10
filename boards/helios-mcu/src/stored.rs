//! The settings a user chose, kept in flash across a restart and a power cut. Two erase sectors take the record
//! in turn: a store writes the sector the newest record is not in, so a cut mid-write leaves the newest whole
//! record standing. A record is a header (magic, sequence number, length, CRC-32 of the bytes) and the bytes; the
//! valid record with the highest sequence number is the one kept.

use alloc::vec;

use crate::SETTINGS_STORED_MAX;

/// `HSET`, little-endian.
const MAGIC: u32 = u32::from_le_bytes(*b"HSET");
const HEADER: usize = 16;

/// Flash the records live in: two erase sectors of [`SectorFlash::SECTOR`] bytes from the region's start.
pub trait SectorFlash {
    /// The erase sector's size, in bytes.
    const SECTOR: u32;
    /// Reads `buf.len()` bytes at `offset` (from the region's start); `false` on a failed read.
    fn read(&mut self, offset: u32, buf: &mut [u8]) -> bool;
    /// Erases the sector at `offset` (a sector's start) and writes `bytes` from its start; `false` on a failure.
    fn rewrite_sector(&mut self, offset: u32, bytes: &[u8]) -> bool;
}

/// Where a board keeps the settings a user chose, across a restart and a power cut. The board's Orion link holds
/// it ([`crate::OrionLink::new`]): it takes what was kept when it starts and keeps every change, whichever loop
/// serves it.
pub trait SettingsStore {
    /// The bytes last kept, copied into `buf`; their length, 0 when none are kept.
    fn load(&mut self, buf: &mut [u8]) -> usize;
    /// Keeps `bytes` (at most [`SETTINGS_STORED_MAX`]); `false` if the write failed.
    fn store(&mut self, bytes: &[u8]) -> bool;
}

impl<F: SectorFlash> SettingsStore for Stored<F> {
    fn load(&mut self, buf: &mut [u8]) -> usize {
        Stored::load(self, buf)
    }

    fn store(&mut self, bytes: &[u8]) -> bool {
        Stored::store(self, bytes)
    }
}

/// A store in memory, for tests: its clones share what it keeps.
#[cfg(test)]
#[derive(Clone, Default)]
pub(crate) struct MemoryStore(std::rc::Rc<core::cell::RefCell<std::vec::Vec<u8>>>);

#[cfg(test)]
impl MemoryStore {
    /// What it keeps now.
    pub(crate) fn bytes(&self) -> std::vec::Vec<u8> {
        self.0.borrow().clone()
    }
}

#[cfg(test)]
impl SettingsStore for MemoryStore {
    fn load(&mut self, buf: &mut [u8]) -> usize {
        let kept = self.0.borrow();
        buf[..kept.len()].copy_from_slice(&kept);
        kept.len()
    }

    fn store(&mut self, bytes: &[u8]) -> bool {
        *self.0.borrow_mut() = bytes.to_vec();
        true
    }
}

/// The two-sector store on a flash region.
pub struct Stored<F> {
    flash: F,
}

impl<F: SectorFlash> Stored<F> {
    pub fn new(flash: F) -> Self {
        Self { flash }
    }

    /// The newest valid record: its sector (0 or 1), sequence number and length. Its bytes are left in `buf`.
    fn newest(&mut self, buf: &mut [u8]) -> Option<(u32, u32, usize)> {
        let mut best: Option<(u32, u32, usize)> = None;
        for sector in 0..2 {
            let Some((seq, len)) = self.record(sector, buf) else {
                continue;
            };
            if best.is_none_or(|(_, best_seq, _)| seq.wrapping_sub(best_seq) as i32 > 0) {
                best = Some((sector, seq, len));
            }
        }
        // Read the winner again, so its bytes are the ones in `buf`.
        let (sector, ..) = best?;
        self.record(sector, buf)?;
        best
    }

    /// The record in `sector`, if it is whole: its sequence number and length, its bytes in `buf`.
    fn record(&mut self, sector: u32, buf: &mut [u8]) -> Option<(u32, usize)> {
        let offset = sector * F::SECTOR;
        if !self.flash.read(offset, &mut buf[..HEADER]) {
            return None;
        }
        let word = |i: usize| u32::from_le_bytes(buf[i..i + 4].try_into().expect("4 bytes"));
        let (magic, seq, len, crc) = (word(0), word(4), word(8) as usize, word(12));
        if magic != MAGIC || len > SETTINGS_STORED_MAX {
            return None;
        }
        if !self
            .flash
            .read(offset + HEADER as u32, &mut buf[HEADER..HEADER + len])
        {
            return None;
        }
        (crc32(&buf[HEADER..HEADER + len]) == crc).then_some((seq, len))
    }

    /// The bytes last stored, copied into `out`; their length, 0 when none are kept.
    pub fn load(&mut self, out: &mut [u8]) -> usize {
        // On the heap: a record is larger than a small chip's loop can spare of its stack.
        let mut buf = vec![0u8; HEADER + SETTINGS_STORED_MAX];
        match self.newest(&mut buf) {
            Some((_, _, len)) if len <= out.len() => {
                out[..len].copy_from_slice(&buf[HEADER..HEADER + len]);
                len
            }
            _ => 0,
        }
    }

    /// Keeps `bytes` as the newest record, in the sector the newest is not in; `true` once it reads back whole.
    pub fn store(&mut self, bytes: &[u8]) -> bool {
        if bytes.len() > SETTINGS_STORED_MAX {
            return false;
        }
        let mut buf = vec![0u8; HEADER + SETTINGS_STORED_MAX];
        let (sector, seq) = match self.newest(&mut buf) {
            Some((sector, seq, _)) => (1 - sector, seq.wrapping_add(1)),
            None => (0, 1),
        };
        buf[0..4].copy_from_slice(&MAGIC.to_le_bytes());
        buf[4..8].copy_from_slice(&seq.to_le_bytes());
        buf[8..12].copy_from_slice(&(bytes.len() as u32).to_le_bytes());
        buf[12..16].copy_from_slice(&crc32(bytes).to_le_bytes());
        buf[HEADER..HEADER + bytes.len()].copy_from_slice(bytes);
        // Whole words, as flash writes them.
        let len = (HEADER + bytes.len()).next_multiple_of(4);
        if !self.flash.rewrite_sector(sector * F::SECTOR, &buf[..len]) {
            return false;
        }
        let mut back = vec![0u8; HEADER + SETTINGS_STORED_MAX];
        self.record(sector, &mut back) == Some((seq, bytes.len()))
    }
}

/// CRC-32 (IEEE, reflected), bit by bit: records are small and rare.
pub(crate) fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = !0u32;
    for &byte in bytes {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            crc = if crc & 1 != 0 {
                (crc >> 1) ^ 0xEDB8_8320
            } else {
                crc >> 1
            };
        }
    }
    !crc
}

#[cfg(test)]
mod tests {
    extern crate std;

    use std::vec;
    use std::vec::Vec;

    use super::*;

    /// Two 4 KiB sectors in memory, erased to 0xFF; `fail_after` writes, a write stops half way (a power cut).
    struct Fake {
        bytes: Vec<u8>,
        fail_after: Option<usize>,
    }

    impl Fake {
        fn new() -> Self {
            Self {
                bytes: vec![0xFF; 8192],
                fail_after: None,
            }
        }
    }

    impl SectorFlash for &mut Fake {
        const SECTOR: u32 = 4096;
        fn read(&mut self, offset: u32, buf: &mut [u8]) -> bool {
            let at = offset as usize;
            buf.copy_from_slice(&self.bytes[at..at + buf.len()]);
            true
        }
        fn rewrite_sector(&mut self, offset: u32, bytes: &[u8]) -> bool {
            let at = offset as usize;
            self.bytes[at..at + 4096].fill(0xFF);
            let cut = match self.fail_after.as_mut() {
                Some(0) => bytes.len() / 2,
                Some(n) => {
                    *n -= 1;
                    bytes.len()
                }
                None => bytes.len(),
            };
            self.bytes[at..at + cut].copy_from_slice(&bytes[..cut]);
            cut == bytes.len()
        }
    }

    fn load(flash: &mut Fake) -> Vec<u8> {
        let mut out = [0u8; SETTINGS_STORED_MAX];
        let n = Stored::new(flash).load(&mut out);
        out[..n].to_vec()
    }

    #[test]
    fn the_newest_record_is_kept_and_a_cut_write_leaves_the_one_before() {
        let mut flash = Fake::new();
        assert!(load(&mut flash).is_empty(), "erased flash keeps nothing");
        assert!(Stored::new(&mut flash).store(b"{\"brightness\":20}"));
        assert_eq!(load(&mut flash), b"{\"brightness\":20}");
        assert!(Stored::new(&mut flash).store(b"{\"brightness\":40}"));
        assert_eq!(load(&mut flash), b"{\"brightness\":40}");
        // Each store takes the other sector, so both are written in turn.
        assert!(Stored::new(&mut flash).store(b"{\"theme\":\"light\"}"));
        assert_eq!(load(&mut flash), b"{\"theme\":\"light\"}");

        flash.fail_after = Some(0);
        assert!(!Stored::new(&mut flash).store(b"{\"brightness\":60}"));
        assert_eq!(
            load(&mut flash),
            b"{\"theme\":\"light\"}",
            "the record before stands"
        );
        flash.fail_after = None;
        assert!(Stored::new(&mut flash).store(b"{}"));
        assert_eq!(load(&mut flash), b"{}");

        assert!(!Stored::new(&mut flash).store(&[b' '; SETTINGS_STORED_MAX + 1]));
    }

    #[test]
    fn crc32_is_the_ieee_one() {
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
    }
}
