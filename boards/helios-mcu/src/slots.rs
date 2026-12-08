//! An MCU board's two firmware slots, `a` and `b` (the image's `ota_0` and `ota_1` app partitions, with `otadata`
//! saying which one boots), and what the `board.slots.*` calls do with them. The flash is the board's
//! ([`SlotStore`], `esp::slots` on a chip); everything here runs on the host too, so the install's rules are tested
//! there.
//!
//! An install is Gaia's OTA bundle image, the merged `.bin` as espflash packs it (the bootloader, the partition
//! table at 0x8000, the app at the first app partition's offset), sent in order in chunks (`board.slots.install`).
//! The board writes the bytes from the app's offset on into the slot it is not running, and checks the rest: the
//! bundle's partition table is this board's (a table change goes over USB, through Atlas), the whole image's
//! SHA-256 is the bundle's, and the app's header names this chip. Only then is `otadata` written, to boot the new
//! slot on trial: a power cut or a bad chunk before that leaves the running slot and `otadata` as they were, and a
//! chunk at offset 0 starts the install over.
//!
//! The trial is the `otadata` entry's own state, stepped at every boot by [`boot_step`] (`esp::boot` runs it first
//! thing after a reset): the install leaves it `New`, the first boot makes it `PendingVerify`, `board.slots.confirm`
//! makes it `Valid`, and a boot that finds it still `PendingVerify` (the firmware panicked, hung past the trial's
//! watchdog, or was reset before it was confirmed) marks it `Invalid` and boots the slot before.
//! `board.slots.rollback` goes back at once.

use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use core::fmt::Write;

use sha2::{Digest, Sha256};

use crate::json;

/// The flash's erase sector: every ESP32's is 4 KiB.
pub const SECTOR: u32 = 4096;
/// Where espflash puts the partition table in a merged image, and the chip reads it.
pub const TABLE_OFFSET: u32 = 0x8000;
/// A partition table's most bytes (`esp-bootloader-esp-idf`'s `PARTITION_TABLE_MAX_LEN`).
pub const TABLE_MAX: usize = 0xC00;
/// The slots' names, in partition order (`ota_0`, `ota_1`).
pub const NAMES: [&str; 2] = ["a", "b"];

/// A slot's place in flash.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Slot {
    pub offset: u32,
    pub len: u32,
}

/// Where the slot that boots stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Trial {
    /// Kept (`Valid`), or never put on trial (the image as flashed over USB).
    Kept,
    /// Installed and set to boot, not started yet (`New`).
    Waiting,
    /// Started on trial, not confirmed (`PendingVerify`): the next boot goes back unless it is.
    OnTrial,
}

/// The board's slots as its partition table and `otadata` give them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Layout {
    /// The partition table's region as the chip holds it ([`TABLE_MAX`] bytes from [`TABLE_OFFSET`]): a bundle's
    /// image must hold the same bytes there.
    pub table: Vec<u8>,
    /// `ota_0` and `ota_1`.
    pub slots: [Slot; 2],
    /// The slot running now.
    pub running: usize,
    /// The slot `otadata` boots next.
    pub selected: usize,
    /// Where the selected slot stands.
    pub trial: Trial,
    /// The chip's id as an ESP app image header names it (5 the C3, 9 the S3, 18 the P4, 23 the C5).
    pub chip_id: u16,
}

impl Layout {
    /// Where the apps start in a merged image: the first app partition's offset.
    pub fn app_offset(&self) -> u32 {
        self.slots[0].offset.min(self.slots[1].offset)
    }
}

/// The board's flash, by absolute address, and its `otadata`.
pub trait SlotStore {
    /// The slots, `Err` with why when the image has none (no `otadata`, or fewer than two OTA app partitions).
    fn layout(&mut self) -> Result<Layout, String>;
    /// Reads `buf.len()` bytes at `at`; `false` on a failed read.
    fn read(&mut self, at: u32, buf: &mut [u8]) -> bool;
    /// Erases the sector at `at` and writes `bytes` (at most a sector, a multiple of 4 bytes) there.
    fn rewrite_sector(&mut self, at: u32, bytes: &[u8]) -> bool;
    /// Boots `slot` next, on trial (`New`).
    fn boot_on_trial(&mut self, slot: usize) -> bool;
    /// Boots `slot` next, kept (`Valid`).
    fn boot_kept(&mut self, slot: usize) -> bool;
    /// Keeps the slot on trial (`Valid`), and stops the trial's watchdog.
    fn confirm(&mut self) -> bool;
    /// Marks the selected slot's entry `Invalid` (a failed trial).
    fn fail_selected(&mut self) -> bool;
    /// Puts the selected slot, booting for the first time since its install, on trial (`New` to `PendingVerify`),
    /// with the trial's watchdog armed.
    fn start_trial(&mut self) -> bool;
}

/// What a boot did with its slot ([`boot_step`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AtBoot {
    /// Nothing on trial (or no A/B slots): the boot goes on.
    Kept,
    /// The slot's first boot after its install: now on trial, the boot goes on.
    Trial,
    /// The slot was still on trial, so its trial failed: this slot boots next, kept, and the board restarts into it.
    Back(usize),
    /// The trial failed but the other slot holds no firmware for this chip: the board stays in this one, kept.
    Stay,
}

/// The trial's step at boot, from the slots alone (no driver has run yet). A slot booting on trial for the first
/// time is put on trial; one that boots still on trial was never confirmed, so it is marked failed and the slot
/// before boots next.
pub fn boot_step(store: &mut dyn SlotStore) -> AtBoot {
    let Ok(layout) = store.layout() else {
        return AtBoot::Kept;
    };
    match layout.trial {
        Trial::Kept => AtBoot::Kept,
        Trial::Waiting => {
            if store.start_trial() {
                AtBoot::Trial
            } else {
                AtBoot::Kept
            }
        }
        Trial::OnTrial => {
            let back = 1 - layout.selected;
            store.fail_selected();
            if image(store, layout.slots[back]).is_some_and(|found| found.chip_id == layout.chip_id)
                && store.boot_kept(back)
            {
                AtBoot::Back(back)
            } else {
                store.confirm();
                AtBoot::Stay
            }
        }
    }
}

/// What an image in a slot says of itself.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Image {
    /// The chip its header names.
    pub chip_id: u16,
    /// The app descriptor's version, when it has one.
    pub version: String,
}

/// The image at the start of `slot`, `None` when the slot holds no ESP app image (erased, or removed).
pub fn image(store: &mut dyn SlotStore, slot: Slot) -> Option<Image> {
    // The image header (24 bytes) and the first segment's (8), then the app descriptor (`esp_app_desc_t`): its
    // magic, the secure version, two reserved words and the version (32 bytes).
    let mut head = [0u8; 80];
    if !store.read(slot.offset, &mut head) || head[0] != 0xE9 {
        return None;
    }
    let chip_id = u16::from_le_bytes([head[12], head[13]]);
    let version = if u32::from_le_bytes([head[32], head[33], head[34], head[35]]) == 0xABCD_5432 {
        let field = &head[48..80];
        let end = field.iter().position(|b| *b == 0).unwrap_or(field.len());
        core::str::from_utf8(&field[..end])
            .unwrap_or("")
            .to_string()
    } else {
        String::new()
    };
    Some(Image { chip_id, version })
}

/// What a chunk did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    /// Taken; the next chunk is at this offset.
    Next(u32),
    /// The last chunk: the image is in its slot, which boots next, on trial.
    Done,
}

/// An install under way: the bundle's image arriving in order.
pub struct Install {
    target: usize,
    total: u32,
    sha256: [u8; 32],
    next: u32,
    hasher: Sha256,
    /// The sector being filled, and where it goes in the slot.
    page: Vec<u8>,
    page_at: u32,
}

impl Install {
    /// Starts an install of an image of `total` bytes whose SHA-256 is `sha256` (hex) into the slot not running.
    pub fn begin(layout: &Layout, total: u64, sha256: &str) -> Result<Self, String> {
        let digest =
            hex32(sha256).ok_or("`sha256` is the bundle image's SHA-256, 64 hex digits")?;
        let app = u64::from(layout.app_offset());
        let target = 1 - layout.running;
        let room = u64::from(layout.slots[target].len);
        if total <= app {
            return Err(format!(
                "a {total}-byte image holds no app: a bundle's image is espflash's merged .bin, its app from {app:#x}"
            ));
        }
        if total - app > room {
            return Err(format!(
                "the image's app is {} bytes, over slot {}'s {room}",
                total - app,
                NAMES[target]
            ));
        }
        Ok(Self {
            target,
            total: total as u32,
            sha256: digest,
            next: 0,
            hasher: Sha256::new(),
            page: Vec::with_capacity(SECTOR as usize),
            page_at: 0,
        })
    }

    /// The slot it writes.
    pub fn target(&self) -> usize {
        self.target
    }

    /// Where the next chunk starts.
    pub fn next(&self) -> u32 {
        self.next
    }

    /// Whether a chunk with these `total` and `sha256` belongs to this install.
    pub fn is_of(&self, total: u64, sha256: &str) -> bool {
        u64::from(self.total) == total && hex32(sha256) == Some(self.sha256)
    }

    /// Whether a chunk of `len` bytes at `offset` is the next and stays inside the image: a chunk that is not is
    /// refused and changes nothing.
    pub fn fits(&self, offset: u64, len: usize) -> Result<(), String> {
        if offset != u64::from(self.next) {
            return Err(format!(
                "a chunk at {offset}, but the next is at {}",
                self.next
            ));
        }
        let end = offset + len as u64;
        if end > u64::from(self.total) {
            return Err(format!(
                "a chunk to {end}, past the image's {} bytes",
                self.total
            ));
        }
        Ok(())
    }

    /// Takes the chunk `data` at `offset`. A chunk that is not the next, or goes past the image, is refused and
    /// changes nothing; a write that fails ends the install.
    pub fn take(
        &mut self,
        store: &mut dyn SlotStore,
        layout: &Layout,
        offset: u64,
        data: &[u8],
    ) -> Result<Step, String> {
        self.fits(offset, data.len())?;
        let end = offset + data.len() as u64;
        let table_end = TABLE_OFFSET as usize + layout.table.len();
        let (start, end) = (offset as usize, end as usize);
        if start < table_end && end > TABLE_OFFSET as usize {
            let from = start.max(TABLE_OFFSET as usize);
            let to = end.min(table_end);
            let mine = &layout.table[from - TABLE_OFFSET as usize..to - TABLE_OFFSET as usize];
            if &data[from - start..to - start] != mine {
                return Err(
                    "the bundle's partition table is not this board's: an image with another table goes over USB, through Atlas"
                        .to_string(),
                );
            }
        }
        self.hasher.update(data);
        let app = layout.app_offset() as usize;
        if end > app {
            let slot = layout.slots[self.target];
            for &byte in &data[app.saturating_sub(start)..] {
                self.page.push(byte);
                if self.page.len() == SECTOR as usize {
                    self.flush(store, slot)?;
                }
            }
        }
        self.next = end as u32;
        if self.next < self.total {
            return Ok(Step::Next(self.next));
        }
        let slot = layout.slots[self.target];
        if !self.page.is_empty() {
            self.page.resize(SECTOR as usize, 0xFF);
            self.flush(store, slot)?;
        }
        let digest: [u8; 32] = self.hasher.clone().finalize().into();
        if digest != self.sha256 {
            return Err(format!(
                "the image's SHA-256 is not the bundle's: slot {} is not set to boot",
                NAMES[self.target]
            ));
        }
        match image(store, slot) {
            Some(found) if found.chip_id == layout.chip_id => {}
            Some(found) => {
                return Err(format!(
                    "the image is for chip {}, this board's is {}: slot {} is not set to boot",
                    found.chip_id, layout.chip_id, NAMES[self.target]
                ));
            }
            None => {
                return Err(format!(
                    "slot {} holds no app image after the install: it is not set to boot",
                    NAMES[self.target]
                ));
            }
        }
        if !store.boot_on_trial(self.target) {
            return Err("the image is in its slot, but `otadata` could not be written".to_string());
        }
        Ok(Step::Done)
    }

    fn flush(&mut self, store: &mut dyn SlotStore, slot: Slot) -> Result<(), String> {
        if !store.rewrite_sector(slot.offset + self.page_at, &self.page) {
            return Err(format!(
                "a write to slot {} failed at {:#x}",
                NAMES[self.target],
                slot.offset + self.page_at
            ));
        }
        self.page_at += SECTOR;
        self.page.clear();
        Ok(())
    }
}

/// The most image bytes a chunk can carry when a call's arguments may be `args_max` bytes: base64 makes 4 of 3,
/// and the other arguments take at most `ARGS_OVERHEAD`. A multiple of 64.
pub fn max_chunk(args_max: usize) -> usize {
    const ARGS_OVERHEAD: usize = 256;
    (args_max.saturating_sub(ARGS_OVERHEAD) / 4 * 3) / 64 * 64
}

/// The slots as the `board` topic's `slots` gives them (the form a Linux board's has).
pub fn slots_json(store: &mut dyn SlotStore, layout: &Layout) -> String {
    let trial = match layout.trial {
        Trial::Kept => "",
        Trial::Waiting | Trial::OnTrial => NAMES[layout.selected],
    };
    let mut out = String::from("{\"running\":");
    json::push_str(&mut out, NAMES[layout.running]);
    out.push_str(",\"default\":");
    json::push_str(&mut out, NAMES[layout.selected]);
    out.push_str(",\"previous\":");
    json::push_str(
        &mut out,
        if layout.selected != layout.running {
            NAMES[layout.running]
        } else {
            ""
        },
    );
    out.push_str(",\"trial_slot\":");
    json::push_str(&mut out, trial);
    out.push_str(",\"state\":");
    json::push_str(
        &mut out,
        match layout.trial {
            Trial::Kept => "idle",
            Trial::Waiting => "installed",
            Trial::OnTrial => "trial",
        },
    );
    out.push_str(",\"keep\":2,\"slots\":[");
    for (i, slot) in layout.slots.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        let found = image(store, *slot);
        out.push_str("{\"id\":");
        json::push_str(&mut out, NAMES[i]);
        out.push_str(",\"version\":");
        json::push_str(&mut out, found.as_ref().map_or("", |f| f.version.as_str()));
        let _ = write!(
            out,
            ",\"size\":{},\"empty\":{},\"running\":{},\"default\":{},\"trial\":{}}}",
            slot.len,
            found.is_none(),
            i == layout.running,
            i == layout.selected,
            !trial.is_empty() && i == layout.selected
        );
    }
    out.push_str("]}");
    out
}

/// A slot named in a call's `slot` argument.
pub fn named(name: &str) -> Result<usize, String> {
    NAMES
        .iter()
        .position(|n| *n == name)
        .ok_or_else(|| format!("`slot` is a or b, not `{name}`"))
}

/// Standard base64, padded or not; `None` for anything else.
pub fn base64_decode(text: &str) -> Option<Vec<u8>> {
    let value = |c: u8| -> Option<u32> {
        Some(match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        } as u32)
    };
    let bytes = text.trim_end_matches('=').as_bytes();
    if bytes.len() % 4 == 1 {
        return None;
    }
    let mut out = Vec::with_capacity(bytes.len() / 4 * 3 + 2);
    for group in bytes.chunks(4) {
        let mut n = 0u32;
        for (i, c) in group.iter().enumerate() {
            n |= value(*c)? << (18 - 6 * i);
        }
        out.push((n >> 16) as u8);
        if group.len() > 2 {
            out.push((n >> 8) as u8);
        }
        if group.len() > 3 {
            out.push(n as u8);
        }
    }
    Some(out)
}

fn hex32(text: &str) -> Option<[u8; 32]> {
    let text = text.as_bytes();
    if text.len() != 64 {
        return None;
    }
    let mut out = [0u8; 32];
    for (i, pair) in text.chunks(2).enumerate() {
        let digit = |c: u8| (c as char).to_digit(16);
        out[i] = (digit(pair[0])? * 16 + digit(pair[1])?) as u8;
    }
    Some(out)
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use alloc::vec;

    /// A board's flash in memory: a 4 MB chip with the A/B table, running `a`.
    pub struct FakeFlash {
        pub bytes: Vec<u8>,
        pub layout: Layout,
        pub writes: usize,
        /// Writes after this many fail (a power cut).
        pub fail_after: Option<usize>,
        pub booted_on_trial: Option<usize>,
        pub failed: Option<usize>,
    }

    pub fn table() -> Vec<u8> {
        let mut t = vec![0xAA, 0x50, 0x01, 0x02];
        t.extend_from_slice(b"a fake partition table, the board's own");
        t
    }

    impl FakeFlash {
        pub fn new() -> Self {
            Self {
                bytes: vec![0xFF; 0x40_0000],
                layout: Layout {
                    table: table(),
                    slots: [
                        Slot {
                            offset: 0x2_0000,
                            len: 0x1E_0000,
                        },
                        Slot {
                            offset: 0x20_0000,
                            len: 0x1E_0000,
                        },
                    ],
                    running: 0,
                    selected: 0,
                    trial: Trial::Kept,
                    chip_id: 23,
                },
                writes: 0,
                fail_after: None,
                booted_on_trial: None,
                failed: None,
            }
        }
    }

    impl Default for FakeFlash {
        fn default() -> Self {
            Self::new()
        }
    }

    impl SlotStore for FakeFlash {
        fn layout(&mut self) -> Result<Layout, String> {
            Ok(self.layout.clone())
        }
        fn read(&mut self, at: u32, buf: &mut [u8]) -> bool {
            let at = at as usize;
            buf.copy_from_slice(&self.bytes[at..at + buf.len()]);
            true
        }
        fn rewrite_sector(&mut self, at: u32, bytes: &[u8]) -> bool {
            if self.fail_after.is_some_and(|n| self.writes >= n) {
                return false;
            }
            assert_eq!(at % SECTOR, 0, "a sector's start");
            let at = at as usize;
            self.bytes[at..at + SECTOR as usize].fill(0xFF);
            self.bytes[at..at + bytes.len()].copy_from_slice(bytes);
            self.writes += 1;
            true
        }
        fn boot_on_trial(&mut self, slot: usize) -> bool {
            self.booted_on_trial = Some(slot);
            self.layout.selected = slot;
            self.layout.trial = Trial::Waiting;
            true
        }
        fn boot_kept(&mut self, slot: usize) -> bool {
            self.layout.selected = slot;
            self.layout.trial = Trial::Kept;
            true
        }
        fn confirm(&mut self) -> bool {
            self.layout.trial = Trial::Kept;
            true
        }
        fn fail_selected(&mut self) -> bool {
            self.failed = Some(self.layout.selected);
            true
        }
        fn start_trial(&mut self) -> bool {
            self.layout.trial = Trial::OnTrial;
            true
        }
    }

    impl FakeFlash {
        /// A reset: the bootloader starts the slot `otadata` selects, then the firmware's [`boot_step`].
        pub fn reboot(&mut self) -> AtBoot {
            self.layout.running = self.layout.selected;
            let step = boot_step(self);
            if let AtBoot::Back(_) = step {
                self.layout.running = self.layout.selected;
            }
            step
        }

        /// The app of `bundle` in `slot`, as a flash over USB or an install leaves it.
        pub fn holds(&mut self, slot: usize, bundle: &[u8]) {
            let at = self.layout.slots[slot].offset as usize;
            let app = &bundle[0x2_0000..];
            self.bytes[at..at + app.len()].copy_from_slice(app);
        }
    }

    /// A merged image as espflash packs it: a bootloader, the table at 0x8000, an app at 0x20000 whose header
    /// names `chip` and whose descriptor's version is `version`, `app_len` bytes long.
    pub fn merged(table: &[u8], chip: u16, version: &str, app_len: usize) -> Vec<u8> {
        let mut image = vec![0xFF; 0x2_0000 + app_len];
        image[0..4].copy_from_slice(&[0xE9, 0x03, 0x02, 0x2F]);
        image[0x8000..0x8000 + table.len()].copy_from_slice(table);
        let app = &mut image[0x2_0000..];
        app[0] = 0xE9;
        app[12..14].copy_from_slice(&chip.to_le_bytes());
        app[32..80].fill(0);
        app[32..36].copy_from_slice(&0xABCD_5432u32.to_le_bytes());
        app[48..48 + version.len()].copy_from_slice(version.as_bytes());
        for (i, b) in app.iter_mut().enumerate().skip(80) {
            *b = (i * 7 % 251) as u8;
        }
        image
    }

    fn sha(bytes: &[u8]) -> String {
        let digest: [u8; 32] = Sha256::digest(bytes).into();
        digest.iter().map(|b| format!("{b:02x}")).collect()
    }

    fn send(flash: &mut FakeFlash, image: &[u8], chunk: usize) -> Result<Step, String> {
        let layout = flash.layout().unwrap();
        let mut install = Install::begin(&layout, image.len() as u64, &sha(image))?;
        let mut last = Step::Next(0);
        for (i, part) in image.chunks(chunk).enumerate() {
            last = install.take(flash, &layout, (i * chunk) as u64, part)?;
        }
        Ok(last)
    }

    #[test]
    fn an_image_sent_in_chunks_lands_in_the_other_slot_and_boots_on_trial() {
        let mut flash = FakeFlash::new();
        let bundle = merged(&table(), 23, "0.1.0-next.1156", 100_003);
        assert_eq!(send(&mut flash, &bundle, 3_000), Ok(Step::Done));
        assert_eq!(flash.booted_on_trial, Some(1));
        let b = flash.layout.slots[1].offset as usize;
        assert_eq!(
            &flash.bytes[b..b + 100_003],
            &bundle[0x2_0000..],
            "the app, from the image's 0x20000"
        );
        assert!(
            flash.bytes[b + 100_003..b + 0x1_9000]
                .iter()
                .all(|x| *x == 0xFF),
            "the rest erased"
        );
        let layout = flash.layout.clone();
        assert_eq!(
            image(&mut flash, layout.slots[1]),
            Some(Image {
                chip_id: 23,
                version: "0.1.0-next.1156".into()
            })
        );
        let json = slots_json(&mut flash, &layout);
        assert!(json.contains("\"trial_slot\":\"b\""), "{json}");
        assert!(json.contains("\"state\":\"installed\""), "{json}");
    }

    #[test]
    fn a_chunk_out_of_order_or_past_the_end_is_refused_and_changes_nothing() {
        let mut flash = FakeFlash::new();
        let layout = flash.layout().unwrap();
        let image = merged(&table(), 23, "v", 10_000);
        let mut install = Install::begin(&layout, image.len() as u64, &sha(&image)).unwrap();
        assert_eq!(
            install.take(&mut flash, &layout, 0, &image[..4096]),
            Ok(Step::Next(4096))
        );
        let skipped = install
            .take(&mut flash, &layout, 8192, &image[8192..12288])
            .unwrap_err();
        assert!(skipped.contains("the next is at 4096"), "{skipped}");
        let again = install
            .take(&mut flash, &layout, 0, &image[..4096])
            .unwrap_err();
        assert!(again.contains("the next is at 4096"), "{again}");
        let past = install
            .take(&mut flash, &layout, 4096, &vec![0; image.len()])
            .unwrap_err();
        assert!(past.contains("past the image"), "{past}");
        assert_eq!(install.next(), 4096, "nothing taken");
        assert_eq!(flash.booted_on_trial, None);
    }

    #[test]
    fn a_wrong_hash_chip_or_table_never_sets_the_slot_to_boot() {
        let mut flash = FakeFlash::new();
        let image = merged(&table(), 23, "v", 9_000);
        let layout = flash.layout().unwrap();
        let mut install =
            Install::begin(&layout, image.len() as u64, &sha(b"another image")).unwrap();
        let wrong = install.take(&mut flash, &layout, 0, &image).unwrap_err();
        assert!(wrong.contains("SHA-256"), "{wrong}");

        let other_chip = merged(&table(), 9, "v", 9_000);
        let refused = send(&mut flash, &other_chip, 4096).unwrap_err();
        assert!(refused.contains("chip 9"), "{refused}");

        let mut other_table = table();
        other_table[10] ^= 1;
        let refused = send(&mut flash, &merged(&other_table, 23, "v", 9_000), 1000).unwrap_err();
        assert!(refused.contains("partition table"), "{refused}");
        assert_eq!(flash.booted_on_trial, None);
        assert_eq!(flash.layout.selected, 0);

        assert!(
            Install::begin(&layout, 0x1_0000, &sha(b""))
                .err()
                .unwrap()
                .contains("no app")
        );
        assert!(
            Install::begin(&layout, 0x30_0000, &sha(b""))
                .err()
                .unwrap()
                .contains("over slot b")
        );
        assert!(
            Install::begin(&layout, 0x3_0000, "abc")
                .err()
                .unwrap()
                .contains("64 hex")
        );
    }

    #[test]
    fn a_cut_install_leaves_the_running_slot_and_a_fresh_one_lands() {
        let mut flash = FakeFlash::new();
        let running = merged(&table(), 23, "old", 50_000);
        flash.bytes[0x2_0000..0x2_0000 + 50_000].copy_from_slice(&running[0x2_0000..]);
        let before = flash.bytes[0x2_0000..0x20_0000].to_vec();
        let image = merged(&table(), 23, "new", 60_000);
        flash.fail_after = Some(5);
        let cut = send(&mut flash, &image, 4096).unwrap_err();
        assert!(cut.contains("write to slot b failed"), "{cut}");
        assert_eq!(flash.booted_on_trial, None, "otadata untouched");
        assert_eq!(
            &flash.bytes[0x2_0000..0x20_0000],
            &before[..],
            "the running slot untouched"
        );
        flash.fail_after = None;
        assert_eq!(send(&mut flash, &image, 4096), Ok(Step::Done));
        assert_eq!(flash.booted_on_trial, Some(1));
    }

    fn encode(bytes: &[u8]) -> String {
        const ABC: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut out = String::new();
        for group in bytes.chunks(3) {
            let n = group
                .iter()
                .enumerate()
                .fold(0u32, |n, (i, b)| n | u32::from(*b) << (16 - 8 * i));
            for i in 0..4 {
                out.push(if i <= group.len() {
                    ABC[(n >> (18 - 6 * i) & 63) as usize] as char
                } else {
                    '='
                });
            }
        }
        out
    }

    #[test]
    fn a_panicking_image_goes_back_on_the_second_boot() {
        // `a` runs the image flashed over USB, kept; `b` gets a new one, which panics before it is confirmed.
        let mut flash = FakeFlash::new();
        flash.holds(0, &merged(&table(), 23, "0.1.0-next.1155", 50_000));
        assert_eq!(flash.reboot(), AtBoot::Kept, "a kept image boots as it is");
        let bundle = merged(&table(), 23, "0.1.0-next.1156", 60_000);
        assert_eq!(send(&mut flash, &bundle, 3_072), Ok(Step::Done));
        assert_eq!(
            flash.reboot(),
            AtBoot::Trial,
            "the first boot of `b` puts it on trial"
        );
        assert_eq!(
            (flash.layout.running, flash.layout.trial),
            (1, Trial::OnTrial)
        );
        // It panics (or hangs until the watchdog resets it): the boot after finds it still on trial.
        assert_eq!(flash.reboot(), AtBoot::Back(0), "the second boot goes back");
        assert_eq!(flash.failed, Some(1), "`b`'s entry is marked failed");
        assert_eq!(
            (
                flash.layout.running,
                flash.layout.selected,
                flash.layout.trial
            ),
            (0, 0, Trial::Kept)
        );
        assert_eq!(flash.reboot(), AtBoot::Kept, "and stays on `a`");
        assert_eq!(flash.layout.running, 0);
    }

    #[test]
    fn a_confirmed_trial_is_kept_and_a_failed_one_with_nothing_before_stays() {
        let mut flash = FakeFlash::new();
        flash.holds(0, &merged(&table(), 23, "0.1.0-next.1155", 50_000));
        let bundle = merged(&table(), 23, "0.1.0-next.1156", 60_000);
        assert_eq!(send(&mut flash, &bundle, 3_072), Ok(Step::Done));
        assert_eq!(flash.reboot(), AtBoot::Trial);
        assert!(flash.confirm(), "board.slots.confirm");
        assert_eq!(
            flash.reboot(),
            AtBoot::Kept,
            "a confirmed slot boots as it is"
        );
        assert_eq!((flash.layout.running, flash.layout.trial), (1, Trial::Kept));

        // A slot on trial whose slot before holds nothing (erased) cannot go back: it stays, kept, not a loop of
        // resets.
        let mut flash = FakeFlash::new();
        assert_eq!(send(&mut flash, &bundle, 3_072), Ok(Step::Done));
        assert_eq!(flash.reboot(), AtBoot::Trial);
        assert_eq!(flash.reboot(), AtBoot::Stay);
        assert_eq!((flash.layout.running, flash.layout.trial), (1, Trial::Kept));
    }

    #[test]
    fn chunks_fit_the_link_and_base64_reads_back() {
        assert_eq!(max_chunk(4608 - 256), 3072);
        assert_eq!(max_chunk(1024 - 256), 384);
        assert_eq!(max_chunk(100), 0);
        let bytes: Vec<u8> = (0..=255u8).collect();
        for n in [0, 1, 2, 3, 4, 200, 256] {
            let text = encode(&bytes[..n]);
            assert_eq!(base64_decode(&text).as_deref(), Some(&bytes[..n]), "{n}");
            assert_eq!(
                base64_decode(text.trim_end_matches('=')).as_deref(),
                Some(&bytes[..n])
            );
        }
        assert_eq!(base64_decode("a"), None);
        assert_eq!(base64_decode("ab!d"), None);
        assert_eq!(named("b"), Ok(1));
        assert!(named("c").is_err());
    }
}
