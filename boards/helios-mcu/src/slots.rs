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
/// An ESP image's header (24 bytes) and its first segment's (8), then the app descriptor (`esp_app_desc_t`) up to
/// its project name: its magic, the secure version, two reserved words, the version (32 bytes) and the project
/// name (32 bytes). What [`image`] reads of a slot, and what an install checks of an app before writing it.
pub const APP_HEAD: usize = 112;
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

/// Where an ESP chip's second-stage bootloader starts in flash: 0 on the C3 and S3, 0x2000 on the C5 and P4 (0x1000
/// on the ESP32). A merged image holds it at the same offset.
pub const BOOTLOADER_AT: [u32; 3] = [0x0, 0x1000, 0x2000];

/// Where this board's bootloader is: the first of [`BOOTLOADER_AT`] that holds an ESP image header, 0 when none does.
pub fn bootloader_at(store: &mut dyn SlotStore) -> u32 {
    BOOTLOADER_AT
        .into_iter()
        .find(|&at| {
            let mut magic = [0u8; 1];
            store.read(at, &mut magic) && magic[0] == 0xE9
        })
        .unwrap_or(0)
}

/// What an image in a slot says of itself.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Image {
    /// The chip its header names.
    pub chip_id: u16,
    /// The app descriptor's version, when it has one: the firmware's version ([`crate::FW_VERSION`], cut to the
    /// field's 32 bytes; [`crate::app_desc`]).
    pub version: String,
    /// The app descriptor's project name, when it has one: the board's firmware crate (`esp32-c3-lcd-147`), so
    /// which board the image is for.
    pub project: String,
}

/// What the head of an app (its first [`APP_HEAD`] bytes) says of itself, `None` when it is no ESP app image.
pub fn image_head(head: &[u8]) -> Option<Image> {
    if head.len() < APP_HEAD || head[0] != 0xE9 {
        return None;
    }
    let chip_id = u16::from_le_bytes([head[12], head[13]]);
    let text = |field: &[u8]| {
        let end = field.iter().position(|b| *b == 0).unwrap_or(field.len());
        core::str::from_utf8(&field[..end])
            .unwrap_or("")
            .to_string()
    };
    let described = u32::from_le_bytes([head[32], head[33], head[34], head[35]]) == 0xABCD_5432;
    let (version, project) = if described {
        (text(&head[48..80]), text(&head[80..112]))
    } else {
        (String::new(), String::new())
    };
    Some(Image {
        chip_id,
        version,
        project,
    })
}

/// The image at the start of `slot`, `None` when the slot holds no ESP app image (erased, or removed).
pub fn image(store: &mut dyn SlotStore, slot: Slot) -> Option<Image> {
    let mut head = [0u8; APP_HEAD];
    if !store.read(slot.offset, &mut head) {
        return None;
    }
    image_head(&head)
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
    /// The board the running image is for (its descriptor's project name), when it says: an image for another
    /// board is refused as soon as its app's head arrives.
    board: Option<String>,
    /// Whether the app's head has arrived and been checked.
    app_checked: bool,
    /// Where the board's bootloader is ([`bootloader_at`]), so where the image's is.
    boot_at: u32,
}

impl Install {
    /// Starts an install of an image of `total` bytes whose SHA-256 is `sha256` (hex) into the slot not running.
    /// `running` is the running slot's image: the new one must be for the same board. An image too big for the
    /// slot is refused here, from `total`; one for another chip or board with its first chunk or its app's head,
    /// long before its end. Only the SHA-256 waits for the last byte.
    pub fn begin(
        layout: &Layout,
        running: Option<&Image>,
        boot_at: u32,
        total: u64,
        sha256: &str,
    ) -> Result<Self, String> {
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
            board: running
                .map(|image| image.project.clone())
                .filter(|project| !project.is_empty()),
            app_checked: false,
            boot_at,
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
        // The chunk that holds the bootloader's header (the first, but for a chunk smaller than 0x2000 on a C5 or
        // P4): checked before anything is written. A header split across two chunks is left to the app's check.
        let boot = u64::from(self.boot_at);
        if offset <= boot && boot + 14 <= offset + data.len() as u64 {
            self.check_bootloader(layout, &data[(boot - offset) as usize..])?;
        }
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
        let app = layout.app_offset() as usize;
        let app_bytes = if end > app {
            &data[app.saturating_sub(start)..]
        } else {
            &[][..]
        };
        if !self.app_checked && self.page_at == 0 && self.page.len() + app_bytes.len() >= APP_HEAD {
            let mut head = self.page.clone();
            head.extend_from_slice(&app_bytes[..APP_HEAD.saturating_sub(self.page.len())]);
            self.check_app(layout, &head[..APP_HEAD])?;
            self.app_checked = true;
        }
        self.hasher.update(data);
        if !app_bytes.is_empty() {
            let slot = layout.slots[self.target];
            for &byte in app_bytes {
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

    /// The bootloader's header (`data` starts with it) names the chip: an image for another chip is refused
    /// before anything is written.
    fn check_bootloader(&self, layout: &Layout, data: &[u8]) -> Result<(), String> {
        if data.first() != Some(&0xE9) {
            return Err(format!(
                "the image holds no bootloader at {:#x}, where this board's is: a bundle's image is espflash's merged .bin for this chip",
                self.boot_at
            ));
        }
        if data.len() >= 14 {
            let chip_id = u16::from_le_bytes([data[12], data[13]]);
            if chip_id != layout.chip_id {
                return Err(format!(
                    "the image is for chip {chip_id}, this board's is {}: refused at its bootloader's header, nothing written",
                    layout.chip_id
                ));
            }
        }
        Ok(())
    }

    /// The app's head, before any of it is written: its chip, and its board when the running image names one.
    fn check_app(&self, layout: &Layout, head: &[u8]) -> Result<(), String> {
        let Some(found) = image_head(head) else {
            return Err(format!(
                "the image holds no app at {:#x}: slot {} is not written",
                layout.app_offset(),
                NAMES[self.target]
            ));
        };
        if found.chip_id != layout.chip_id {
            return Err(format!(
                "the image's app is for chip {}, this board's is {}: slot {} is not written",
                found.chip_id, layout.chip_id, NAMES[self.target]
            ));
        }
        if let Some(board) = &self.board
            && found.project != *board
        {
            return Err(format!(
                "the image is for board `{}`, this one runs `{board}`: slot {} is not written",
                found.project, NAMES[self.target]
            ));
        }
        Ok(())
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
        json::push_str(&mut out, &shown_version(found.as_ref(), i == layout.running));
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

/// A slot's version as `board.slots` gives it: its descriptor's, or for the running slot the firmware's own in
/// full when the descriptor holds it cut to its 32 bytes.
fn shown_version(found: Option<&Image>, running: bool) -> String {
    let Some(found) = found else {
        return String::new();
    };
    if running && !found.version.is_empty() && crate::FW_VERSION.starts_with(found.version.as_str()) {
        crate::FW_VERSION.to_string()
    } else {
        found.version.clone()
    }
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

    /// The board the test images are for, as their descriptors' project name gives it.
    pub const BOARD: &str = "esp32-c5-lcd-147";

    /// A merged image as espflash packs it: a bootloader whose header names `chip`, the table at 0x8000, an app at
    /// 0x20000 whose header names `chip` and whose descriptor's version is `version`, `app_len` bytes long.
    pub fn merged(table: &[u8], chip: u16, version: &str, app_len: usize) -> Vec<u8> {
        merged_for(BOARD, table, chip, version, app_len)
    }

    /// [`merged`], for the board `project`.
    pub fn merged_for(
        project: &str,
        table: &[u8],
        chip: u16,
        version: &str,
        app_len: usize,
    ) -> Vec<u8> {
        merged_at(0, project, table, chip, version, app_len)
    }

    /// [`merged_for`], its bootloader at `boot_at` (0x2000 on a C5 or P4).
    pub fn merged_at(
        boot_at: usize,
        project: &str,
        table: &[u8],
        chip: u16,
        version: &str,
        app_len: usize,
    ) -> Vec<u8> {
        let mut image = vec![0xFF; 0x2_0000 + app_len];
        image[boot_at..boot_at + 4].copy_from_slice(&[0xE9, 0x03, 0x02, 0x2F]);
        image[boot_at + 12..boot_at + 14].copy_from_slice(&chip.to_le_bytes());
        image[0x8000..0x8000 + table.len()].copy_from_slice(table);
        let app = &mut image[0x2_0000..];
        app[0] = 0xE9;
        app[12..14].copy_from_slice(&chip.to_le_bytes());
        app[32..APP_HEAD].fill(0);
        app[32..36].copy_from_slice(&0xABCD_5432u32.to_le_bytes());
        app[48..48 + version.len()].copy_from_slice(version.as_bytes());
        app[80..80 + project.len()].copy_from_slice(project.as_bytes());
        for (i, b) in app.iter_mut().enumerate().skip(APP_HEAD) {
            *b = (i * 7 % 251) as u8;
        }
        image
    }

    fn sha(bytes: &[u8]) -> String {
        let digest: [u8; 32] = Sha256::digest(bytes).into();
        digest.iter().map(|b| format!("{b:02x}")).collect()
    }

    fn running(flash: &mut FakeFlash) -> Option<Image> {
        let layout = flash.layout().unwrap();
        image(flash, layout.slots[layout.running])
    }

    fn send(flash: &mut FakeFlash, image: &[u8], chunk: usize) -> Result<Step, String> {
        let layout = flash.layout().unwrap();
        let running = running(flash);
        let boot_at = bootloader_at(flash);
        let mut install =
            Install::begin(&layout, running.as_ref(), boot_at, image.len() as u64, &sha(image))?;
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
                version: "0.1.0-next.1156".into(),
                project: BOARD.into(),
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
        let mut install = Install::begin(&layout, None, 0, image.len() as u64, &sha(&image)).unwrap();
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
            Install::begin(&layout, None, 0, image.len() as u64, &sha(b"another image")).unwrap();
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
            Install::begin(&layout, None, 0, 0x1_0000, &sha(b""))
                .err()
                .unwrap()
                .contains("no app")
        );
        assert!(
            Install::begin(&layout, None, 0, 0x30_0000, &sha(b""))
                .err()
                .unwrap()
                .contains("over slot b")
        );
        assert!(
            Install::begin(&layout, None, 0, 0x3_0000, "abc")
                .err()
                .unwrap()
                .contains("64 hex")
        );
    }

    #[test]
    fn an_image_for_another_chip_or_board_is_refused_before_anything_is_written() {
        // Another chip: its bootloader's header says so, in the first chunk.
        let mut flash = FakeFlash::new();
        flash.holds(0, &merged(&table(), 23, "running", 50_000));
        let writes = flash.writes;
        let other_chip = merged(&table(), 9, "v", 90_000);
        let layout = flash.layout().unwrap();
        let mine = running(&mut flash);
        let mut install = Install::begin(
            &layout,
            mine.as_ref(),
            0,
            other_chip.len() as u64,
            &sha(&other_chip),
        )
        .unwrap();
        let refused = install
            .take(&mut flash, &layout, 0, &other_chip[..3072])
            .unwrap_err();
        assert!(refused.contains("chip 9") && refused.contains("bootloader's header"), "{refused}");

        // The same chip, another board: its app's descriptor says so, as soon as the app's head arrives.
        let other_board = merged_for("esp32-c5-other", &table(), 23, "v", 90_000);
        let mut install = Install::begin(
            &layout,
            mine.as_ref(),
            0,
            other_board.len() as u64,
            &sha(&other_board),
        )
        .unwrap();
        let mut at = 0;
        let refused = loop {
            match install.take(&mut flash, &layout, at as u64, &other_board[at..at + 3072]) {
                Ok(Step::Next(next)) => at = next as usize,
                Ok(Step::Done) => panic!("an image for another board landed"),
                Err(e) => break e,
            }
        };
        assert!(refused.contains("board `esp32-c5-other`"), "{refused}");
        assert!(
            at + 3072 < 0x2_0000 + 3072,
            "refused with the chunk that holds the app's head, at {at}"
        );
        assert_eq!(flash.writes, writes, "nothing written");
        assert_eq!(flash.booted_on_trial, None);

        // A board whose running image names no board (or an erased running slot) checks the chip alone.
        let mut flash = FakeFlash::new();
        assert_eq!(send(&mut flash, &other_board, 3072), Ok(Step::Done));
    }

    /// A C5 or P4 keeps its bootloader at 0x2000 (`bootloader_at` reads where): its image lands, in chunks of any
    /// size, and one for another chip is refused at the chunk with the bootloader's header. dev.1224 looked at 0
    /// and refused every C5 and P4 image.
    #[test]
    fn a_board_whose_bootloader_is_at_0x2000_takes_its_image_and_refuses_another_chips() {
        for chunk in [3072, 1000, 64] {
            let mut flash = FakeFlash::new();
            flash.bytes[0x2000] = 0xE9;
            assert_eq!(bootloader_at(&mut flash), 0x2000);
            flash.holds(0, &merged_at(0x2000, BOARD, &table(), 23, "running", 50_000));
            let mine = merged_at(0x2000, BOARD, &table(), 23, "new", 60_000);
            assert_eq!(send(&mut flash, &mine, chunk), Ok(Step::Done), "chunks of {chunk}");

            let mut flash = FakeFlash::new();
            flash.bytes[0x2000] = 0xE9;
            flash.holds(0, &merged_at(0x2000, BOARD, &table(), 23, "running", 50_000));
            let writes = flash.writes;
            let other = merged_at(0x2000, BOARD, &table(), 18, "p4", 60_000);
            let refused = send(&mut flash, &other, chunk).unwrap_err();
            assert!(refused.contains("chip 18"), "chunks of {chunk}: {refused}");
            assert_eq!(flash.writes, writes, "nothing written");
            let at_zero = merged_at(0, BOARD, &table(), 23, "c3-like", 60_000);
            let refused = send(&mut flash, &at_zero, chunk).unwrap_err();
            assert!(refused.contains("no bootloader at 0x2000"), "{refused}");
        }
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
    fn slots_name_the_firmware_version_the_running_one_in_full() {
        // The descriptor holds the firmware's version (`app_desc!`), at most 32 bytes: a longer one is cut there.
        let mut flash = FakeFlash::new();
        let cut = &crate::FW_VERSION[..crate::FW_VERSION.len().min(7)];
        flash.holds(0, &merged(&table(), 23, cut, 50_000));
        flash.holds(1, &merged(&table(), 23, "2026.1.0-dev.1224+0123abcd", 50_000));
        let layout = flash.layout().unwrap();
        let json = slots_json(&mut flash, &layout);
        assert!(
            json.contains(&format!("\"id\":\"a\",\"version\":\"{}\"", crate::FW_VERSION)),
            "{json}"
        );
        assert!(
            json.contains("\"id\":\"b\",\"version\":\"2026.1.0-dev.1224+0123abcd\""),
            "{json}"
        );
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
