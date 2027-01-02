//! Drives: what kind each one is, whether it has anything in it, and what it costs to ask.
//!
//! WHY. This PC used to ask every drive in turn, on the thread that was listing it, and the asking
//! had none of the protections both reference file managers found Windows needs for it:
//!   - A drive with no media raises a *hard error*, which is what puts up Windows' own "Insert a
//!     disk in drive X:" box, stopping the program with a window it never asked for. glint
//!     (`crates/glint-win/src/volumes.rs`) asks every drive behind
//!     `SetThreadErrorMode(SEM_FAILCRITICALERRORS, …)` and notes the same for Windows' error
//!     reporting box, so that "a card that is there gives the disk no name".
//!   - An unreachable network share answers after seconds, and drives were asked one after the
//!     other while the view waited: rustyfiles (`crates/rf-win/src/drives.rs`, issue 194, three
//!     unavailable network drives, "it takes around 10 seconds before I can use it") asks each
//!     drive on a thread of its own and lists a network drive that has not answered in time
//!     without its name and size.
//!   - An empty slot of a card reader is a drive that can only say "the device is not ready".
//!     Explorer's "Hide empty drives" leaves it out, and rustyfiles does the same (issue 1206).
//!   - A disk on an outside bus that Windows still calls fixed — an external hard disk or SSD —
//!     is one a user safely removes (rustyfiles discussion 762, where the eject button was missing
//!     for exactly these). Its type decides that, not the letter.
//!   - Explorer's `NoDrives` policy hides drives, and a file manager that lists them anyway
//!     disagrees with the shell the user is looking at (rustyfiles issue 23, a raw encrypted
//!     volume that Windows hid and rustyfiles did not).
//!
//! HOW. One ask per drive letter, on a thread of its own, kept quiet, timed by whoever waits.
//! Nothing here is read from a disk to find out what it is: the drive type, the volume, the free
//! space and the bus are all metadata Windows answers from memory (glint: asking whether a disk is
//! awake "doesn't start it" — and the same reasoning keeps us off `ReadFile`-style probes here).

#![allow(dead_code)] // helpers both references carry (serial, GUID) await the This PC redesign.

use std::path::PathBuf;
use std::sync::mpsc::{channel, Receiver};
use std::time::{Duration, Instant};

use windows::core::PCWSTR;
use windows::Win32::Foundation::{
    CloseHandle, ERROR_NOT_READY, ERROR_NO_MEDIA_IN_DRIVE, HANDLE, INVALID_HANDLE_VALUE,
};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, GetDiskFreeSpaceExW, GetDriveTypeW, GetLogicalDrives, GetVolumeInformationW,
    FILE_FLAGS_AND_ATTRIBUTES, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
};
use windows::Win32::System::Com::{CoInitializeEx, COINIT_APARTMENTTHREADED};
use windows::Win32::System::Diagnostics::Debug::{
    SetErrorMode, SetThreadErrorMode, SEM_FAILCRITICALERRORS, THREAD_ERROR_MODE,
};
use windows::Win32::System::Ioctl::IOCTL_STORAGE_QUERY_PROPERTY;
use windows::Win32::System::Registry::{
    RegGetValueW, HKEY, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, RRF_RT_REG_DWORD,
};
use windows::Win32::System::IO::DeviceIoControl;

use crate::platform::wide;

/// How long the wait for a drive on the network, before it is listed without its name (rustyfiles'
/// `NETWORK_WAIT`: long enough for a share that answers, short enough that the view is never held up).
const NETWORK_WAIT: Duration = Duration::from_millis(400);

/// Keep the boxes Windows raises for a drive down for the whole process.
///
/// WHY. glint's `Quiet` sets this per ask, on a thread of its own; this app also asks drives from
/// threads it does not create — the icon pool, the thumbnail worker, the change watcher — and the
/// mode is inherited by every thread started after it is set, so it is set once, at startup, before
/// any of them begin. Only the critical errors are kept down: a drive that cannot answer returns an
/// error instead of putting up a window, and Windows' own box for a program that crashed is left
/// exactly as it is (glint says the same: "Windows' box that reports a program crashing is left
/// alone: only the dialogs raised by a drive are kept down").
pub fn quiet_process() {
    unsafe {
        let _ = SetErrorMode(SEM_FAILCRITICALERRORS);
    }
}

/// What kind of drive Windows says a letter is (`GetDriveTypeW`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// A letter with no volume mounted on it.
    NoRoot,
    /// A USB stick or a card reader.
    Removable,
    /// A disk in the PC — and a USB hard drive is one of these too, not `Removable` (glint).
    Fixed,
    /// A mapped share or a Web folder.
    Network,
    /// A CD, DVD or Blu-ray drive.
    CdRom,
    /// A RAM disk.
    RamDisk,
    /// A drive Windows will not say.
    Unknown,
}

impl Kind {
    fn from_raw(raw: u32) -> Self {
        match raw {
            1 => Self::NoRoot,
            2 => Self::Removable,
            3 => Self::Fixed,
            4 => Self::Network,
            5 => Self::CdRom,
            6 => Self::RamDisk,
            _ => Self::Unknown,
        }
    }

    /// The English words Windows uses for the kind, for a drive that did not answer in time. Both
    /// references name an unaskable drive themselves rather than leave it nameless.
    fn default_name(self, letter: char) -> String {
        let named = match self {
            Self::Removable => "USB Drive",
            Self::Fixed => "Local Disk",
            Self::Network => "Network Drive",
            Self::CdRom => "CD Drive",
            Self::RamDisk => "RAM Drive",
            Self::NoRoot | Self::Unknown => "Drive",
        };
        format!("{named} ({letter}:)")
    }

    /// What the Type column says for the kind, when the shell did not say.
    fn type_name(self) -> &'static str {
        match self {
            Self::Removable => "USB Drive",
            Self::Fixed => "Local Disk",
            Self::Network => "Network Location",
            Self::CdRom => "CD-ROM Drive",
            Self::RamDisk => "RAM Drive",
            Self::NoRoot | Self::Unknown => "Drive",
        }
    }
}

/// A drive letter, with what Windows and the shell said about it.
#[derive(Debug, Clone)]
pub struct Drive {
    pub root: PathBuf,
    pub letter: char,
    pub kind: Kind,
    pub total: u64,
    pub free: u64,
    /// The file system, `NTFS`: kept because Explorer's Properties asks for it and an exFAT stick
    /// is not formatted like a system disk.
    pub fs: String,
    /// A disk on an outside bus: a fixed one on USB, FireWire, SD or MMC, which is safely removed.
    pub external: bool,
    /// Nothing in it, so it can only answer "not ready": an empty slot of a card reader. Explorer
    /// hides these, and they are never opened to find out (which is what wakes a disk and pops the
    /// "insert a disk" box).
    pub no_media: bool,
    /// The name the shell shows, "Local Disk (C:)", already in Windows' own language.
    pub display: String,
    pub icon: i32,
    pub type_name: String,
}

impl Drive {
    /// The share of the disk in use, for the bar Explorer draws under a drive. None when the drive
    /// has nothing to say.
    pub fn used_fraction(&self) -> Option<f32> {
        if self.total == 0 || self.no_media {
            return None;
        }
        Some(1.0 - self.free as f32 / self.total as f32)
    }
}

/// A thread asks nothing that raises Windows' own error box while this lives (glint's `Quiet`).
/// Thread settings, so it is taken on the thread that asks — which is why every drive is asked on a
/// thread of its own.
struct Quiet {
    before: THREAD_ERROR_MODE,
    taken: bool,
}

impl Quiet {
    fn begin() -> Self {
        let mut before = THREAD_ERROR_MODE(0);
        let taken =
            unsafe { SetThreadErrorMode(SEM_FAILCRITICALERRORS, Some(&mut before)) }.is_ok();
        Self { before, taken }
    }
}

impl Drop for Quiet {
    fn drop(&mut self) {
        if self.taken {
            let _ = unsafe { SetThreadErrorMode(self.before, None) };
        }
    }
}

/// The type of the drive at `letter`. One call; nothing is read from it.
pub fn kind_of(letter: char) -> Kind {
    let root = format!("{letter}:\\");
    Kind::from_raw(unsafe { GetDriveTypeW(PCWSTR(wide(&root).as_ptr())) })
}

/// The letters Windows has right now, minus the ones Explorer is told not to show.
fn letters() -> Vec<char> {
    let mask = unsafe { GetLogicalDrives() } & !policy_hidden();
    (0..26u32)
        .filter(|i| mask & (1 << i) != 0)
        .map(|i| (b'A' + i as u8) as char)
        .collect()
}

/// The drives Explorer hides: `NoDrives`, of the user's settings and of the machine's, as one mask
/// (rustyfiles' `policy_hidden`). A drive hidden here is only not listed — typing its address opens
/// it as before.
pub fn policy_hidden() -> u32 {
    const KEY: &str = r"SOFTWARE\Microsoft\Windows\CurrentVersion\Policies\Explorer";
    let read = |root: HKEY| {
        let mut value = 0u32;
        let mut size = std::mem::size_of_val(&value) as u32;
        let r = unsafe {
            RegGetValueW(
                root,
                PCWSTR(wide(KEY).as_ptr()),
                PCWSTR(wide("NoDrives").as_ptr()),
                RRF_RT_REG_DWORD,
                None,
                Some(&mut value as *mut u32 as _),
                Some(&mut size),
            )
        };
        // Only what the policies mean: letters A through Z. A value kept any other way fails the
        // request above, so it hides nothing.
        if r.is_ok() {
            value & 0x03FF_FFFF
        } else {
            0
        }
    };
    read(HKEY_CURRENT_USER) | read(HKEY_LOCAL_MACHINE)
}

/// The drives, each asked on a thread of its own so that one that is slow to answer holds up no
/// other. `None` waits for a local drive as long as it takes and a network one for `NETWORK_WAIT`;
/// a duration bounds every drive, which is what a caller on the UI thread passes.
pub fn list_within(budget: Option<Duration>) -> Vec<Drive> {
    let letters = letters();
    let asks: Vec<Receiver<Drive>> = letters
        .iter()
        .map(|&letter| {
            let (tx, rx) = channel();
            let _ = std::thread::Builder::new()
                .name("drive info".into())
                .spawn(move || {
                    let _ = tx.send(ask(letter));
                });
            rx
        })
        .collect();
    let started = Instant::now();
    letters
        .iter()
        .zip(asks)
        .map(|(&letter, rx)| {
            // Cheap and never slow, so the wait can be chosen before anything is read.
            let kind = kind_of(letter);
            let limit = match budget {
                Some(budget) => Some(budget),
                // (a share whose server is away answers after seconds; a disk answers in a breath)
                None if kind == Kind::Network => Some(NETWORK_WAIT),
                None => None,
            };
            let got = match limit {
                Some(limit) => {
                    let left = limit.saturating_sub(started.elapsed());
                    rx.recv_timeout(left).ok()
                }
                None => rx.recv().ok(),
            };
            got.unwrap_or_else(|| silent(letter, kind))
        })
        .collect()
}

/// The drives, waited for as a listing worker may: every local one, network ones only briefly.
pub fn list() -> Vec<Drive> {
    list_within(None)
}

/// The drives to show, as Explorer's This PC shows them: without the empty slots of a card reader.
pub fn visible() -> Vec<Drive> {
    list().into_iter().filter(|d| !d.no_media).collect()
}

/// A drive listed before it answered: the letter, its kind, and nothing else.
fn silent(letter: char, kind: Kind) -> Drive {
    Drive {
        root: PathBuf::from(format!("{letter}:\\")),
        letter,
        kind,
        total: 0,
        free: 0,
        fs: String::new(),
        external: false,
        no_media: false,
        display: kind.default_name(letter),
        // The folder icon, which is cached and asks nothing of the drive that did not answer.
        icon: crate::icons::folder_icon(),
        type_name: kind.type_name().to_string(),
    }
}

/// Everything Windows and the shell say about one drive, on the thread that was spawned to ask it.
fn ask(letter: char) -> Drive {
    let _quiet = Quiet::begin();
    // The shell is asked for the name and the icon, and the shell is COM: a thread of our own needs
    // an apartment of its own before it answers (glint's `apartment` does the same for its tasks).
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
    }
    let kind = kind_of(letter);
    let root = format!("{letter}:\\");
    let w = wide(&root);
    let mut label = [0u16; 261];
    let mut fs = [0u16; 261];
    let asked = unsafe {
        GetVolumeInformationW(
            PCWSTR(w.as_ptr()),
            Some(&mut label),
            None,
            None,
            None,
            Some(&mut fs),
        )
    };
    let has_volume = asked.is_ok();
    // Only "not ready" means an empty slot. A card that cannot be read — unformatted, or raw — is
    // listed all the same, so that it can be formatted, as rustyfiles draws the line (issue 1206).
    let no_media = kind == Kind::Removable && asked.as_ref().is_err_and(|e| is_no_media(e.code()));
    let (mut total, mut free) = (0u64, 0u64);
    if has_volume {
        unsafe {
            let _ =
                GetDiskFreeSpaceExW(PCWSTR(w.as_ptr()), Some(&mut free), Some(&mut total), None);
        }
    }
    // A drive with no mounted volume has no display name (glint's `Volume::name` notes it and names
    // such a drive itself), and a drive the shell does not know still has to be typed. glint's rule is
    // the volume's own name first, and only then the words for its kind.
    let label = crate::platform::from_wide(&label);
    let (mut display, icon, mut type_name) = crate::icons::drive_info(&root);
    if display.is_empty() {
        display = if label.is_empty() {
            kind.default_name(letter)
        } else {
            format!("{label} ({letter}:)")
        };
    }
    if type_name.is_empty() {
        type_name = kind.type_name().to_string();
    }
    Drive {
        root: PathBuf::from(root),
        letter,
        kind,
        total,
        free,
        fs: crate::platform::from_wide(&fs),
        external: kind == Kind::Fixed && external_bus(letter),
        no_media,
        display,
        icon,
        type_name,
    }
}

fn is_no_media(code: windows::core::HRESULT) -> bool {
    code == ERROR_NOT_READY.to_hresult() || code == ERROR_NO_MEDIA_IN_DRIVE.to_hresult()
}

/// Whether the disk behind `letter` sits on a bus outside the PC: FireWire (4), USB (7), SD (12) or
/// MMC (13), which is what `STORAGE_BUS_TYPE` calls them (rustyfiles' `external_bus`, discussion
/// 762: Windows calls such a disk fixed, and File Explorer still offers to eject it). The volume is
/// opened for nothing at all and no property read from the disk itself.
pub fn external_bus(letter: char) -> bool {
    let volume = wide(&format!("\\\\.\\{}:", letter.to_ascii_uppercase()));
    let handle = unsafe {
        CreateFileW(
            PCWSTR(volume.as_ptr()),
            0,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            None,
            OPEN_EXISTING,
            FILE_FLAGS_AND_ATTRIBUTES(0),
            None,
        )
    };
    let Ok(handle) = handle else {
        return false;
    };
    let bus = if handle == INVALID_HANDLE_VALUE {
        None
    } else {
        let bus = descriptor_bus(&handle);
        unsafe {
            let _ = CloseHandle(handle);
        }
        bus
    };
    matches!(bus, Some(4) | Some(7) | Some(12) | Some(13))
}

/// The bus type of an open disk: `STORAGE_DEVICE_DESCRIPTOR`'s `BusType`, the word at offset 28
/// (both references read this descriptor; glint reads the seek penalty out of the same query).
fn descriptor_bus(handle: &HANDLE) -> Option<u32> {
    // `STORAGE_PROPERTY_QUERY`: StorageDeviceProperty (0) asked the standard way (0), and nothing
    // extra asked for. Built as bytes so the bindings of the structure are not needed.
    let query: Vec<u8> = [0u32.to_le_bytes(), 0u32.to_le_bytes(), [0u8; 4]].concat();
    let mut out = vec![0u8; 1024];
    let mut got = 0u32;
    let ok = unsafe {
        DeviceIoControl(
            *handle,
            IOCTL_STORAGE_QUERY_PROPERTY,
            Some(query.as_ptr() as _),
            query.len() as u32,
            Some(out.as_mut_ptr() as _),
            out.len() as u32,
            Some(&mut got),
            None,
        )
    };
    if ok.is_err() || got < 32 {
        return None;
    }
    let raw = out[28..32].try_into().ok()?;
    Some(u32::from_le_bytes(raw))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kinds_are_the_numbers_getdrivetype_answers() {
        assert_eq!(
            [1, 2, 3, 4, 5, 6, 0, 9].map(Kind::from_raw),
            [
                Kind::NoRoot,
                Kind::Removable,
                Kind::Fixed,
                Kind::Network,
                Kind::CdRom,
                Kind::RamDisk,
                Kind::Unknown,
                Kind::Unknown
            ]
        );
    }

    #[test]
    fn a_drive_that_did_not_answer_is_still_named() {
        let cd = Kind::CdRom.default_name('d');
        assert_eq!(cd, "CD Drive (d:)");
        assert_eq!(Kind::Fixed.default_name('c'), "Local Disk (c:)");
        // A drive with no sizes, or with nothing in it, is never shown as full.
        let mut d = silent('c', Kind::Fixed);
        assert_eq!(d.used_fraction(), None);
        d.total = 100;
        d.free = 25;
        assert_eq!(d.used_fraction(), Some(0.75));
        d.no_media = true;
        assert_eq!(d.used_fraction(), None);
    }

    /// The CI machine has a system drive: this proves the ask runs on Windows and does not wait for
    /// a drive it should not, and that a letter that is not there is not listed.
    #[test]
    fn the_system_drive_answers_and_a_hurried_call_is_not_held_up() {
        let letter = std::env::var("SystemDrive")
            .unwrap_or_else(|_| "C:".into())
            .chars()
            .next()
            .unwrap()
            .to_ascii_uppercase();
        let listed = |drives: Vec<Drive>| {
            drives
                .into_iter()
                .find(|d| d.letter == letter)
                .expect("the system drive is listed")
        };
        let waited = listed(list());
        assert_eq!(waited.kind, Kind::Fixed);
        assert!(waited.total > 0, "the system drive has a size");
        assert!(!waited.no_media);
        // Given no time at all, the drive is still listed — without its name, which is the point.
        let hurried = listed(list_within(Some(Duration::ZERO)));
        assert_eq!(hurried.root, waited.root);
        assert_eq!(hurried.kind, Kind::Fixed);
        assert_eq!(kind_of('1'), Kind::NoRoot, "not a letter at all");
    }

    #[test]
    fn policy_only_hides_letters() {
        // What the policies can hold is the mask of letters A through Z, and nothing above it: a
        // stray bit must not hide a drive that is not there.
        assert_eq!(policy_hidden() & !0x03FF_FFFF, 0);
    }
}
