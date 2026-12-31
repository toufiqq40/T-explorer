//! Messages from worker threads to the UI thread, delivered through a channel plus a posted
//! window message (coalesced so a burst of results wakes the UI once).

use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::sync::mpsc::Sender;
use std::sync::Arc;

use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::UI::WindowsAndMessaging::{PostMessageW, WM_APP};

use crate::fs::Entry;
use crate::scene::ImageKey;

pub const WM_APP_MSG: u32 = WM_APP + 1;

pub enum Msg {
    /// Subfolders for a breadcrumb drop-down, listed off the UI thread. `cur` is the folder the
    /// tab is showing (its crumb is ticked).
    CrumbMenu {
        dirs: Vec<(std::path::PathBuf, String)>,
        cur: Option<std::path::PathBuf>,
        x: f32,
        y: f32,
    },
    /// A folder listing finished (or failed).
    Listed {
        tab: u64,
        gen: u64,
        entries: Vec<Entry>,
        error: Option<String>,
        /// The folder's thumbs26.db (opened off the UI thread), unless refreshing.
        db: Option<crate::store::ThumbDb>,
    },
    /// Search results streaming in; `done` marks the end.
    Found {
        tab: u64,
        gen: u64,
        entries: Vec<Entry>,
        done: bool,
    },
    /// Per-file icons (exe, lnk, customized folders) resolved after the listing.
    Icons {
        tab: u64,
        gen: u64,
        icons: Vec<(u32, i32)>,
    },
    /// Executable UAC elevation flags resolved off the UI thread.
    AdminFlags { tab: u64, gen: u64, flags: Vec<u32> },
    /// Full-resolution image decoded for the Spacebar Quick Viewer lightbox.
    LightboxImage {
        gen: u64,
        bmp: Option<crate::scene::Bitmap>,
        dims: Option<(u32, u32)>,
    },
    /// Folder byte sizes resolved via Everything IPC or background fallback walker.
    FolderSizes {
        tab: u64,
        gen: u64,
        sizes: Vec<(u32, u64)>,
    },
    Thumb {
        tab: u64,
        gen: u64,
        idx: u32,
        key: Option<ImageKey>,
        px: u32,
    },
    /// The watched folder changed on disk.
    Changed { tab: u64, gen: u64 },
    /// A file operation finished; refresh tabs showing these folders.
    OpDone { folders: Vec<std::path::PathBuf> },
    /// A file operation was refused, so nothing on disk changed (e.g. a rename whose target name
    /// is already taken). Shown as the error banner of the tabs displaying `folders`.
    OpError {
        folders: Vec<std::path::PathBuf>,
        error: String,
    },
    /// Live progress update for a background Copy/Move/Extract/Compress operation.
    JobProgress(crate::ops::JobProgress),
    /// A file conflict requiring user choice (Replace / Skip / Keep both).
    JobConflict(crate::ops::JobConflict),
    /// A file another program has open: Explorer offers Try again / Skip / Cancel.
    JobLocked(crate::ops::JobLocked),
    /// A background job completed (or was cancelled/failed).
    JobDone {
        id: u64,
        folders: Vec<std::path::PathBuf>,
        /// Exact final byte counts computed on disk right after completion (folder path, bytes).
        computed_sizes: Vec<(std::path::PathBuf, u64)>,
    },
    /// T-explorer's own Recycle Bin contents changed.
    TrashChanged,
    /// A ZIP archive was modified in-place; refresh any tab browsing this archive.
    ZipChanged(std::path::PathBuf),
    /// A new empty item was written into a zip; select `name` once the archive reloads.
    ZipItemCreated {
        zip: std::path::PathBuf,
        name: String,
    },
    /// An in-place ZIP edit failed; the archive on disk was left untouched. Shown as the tab's
    /// error banner instead of silently reloading unchanged contents.
    ZipError {
        zip: std::path::PathBuf,
        error: String,
    },
    /// A virtual shell folder (e.g. MTP/WPD phone storage) changed; refresh any tab showing it.
    ShellChanged(String),
    /// A new screenshot was written to Pictures\Screenshots (e.g. Win+PrtSc).
    ClipboardScreenshot(std::path::PathBuf),
    /// Preview pane content loaded for generation `gen`.
    Preview {
        gen: u64,
        content: crate::preview::Content,
    },
    /// Windows' Quick access pins were re-read.
    QuickAccess(Vec<crate::ui::nav::QuickItem>),
}

#[derive(Clone)]
pub struct Notifier {
    tx: Sender<Msg>,
    hwnd: Arc<AtomicIsize>,
    pending: Arc<AtomicBool>,
}

impl Notifier {
    pub fn new(tx: Sender<Msg>) -> Notifier {
        Notifier {
            tx,
            hwnd: Arc::new(AtomicIsize::new(0)),
            pending: Arc::new(AtomicBool::new(false)),
        }
    }

    pub fn set_hwnd(&self, hwnd: HWND) {
        self.hwnd.store(hwnd.0 as isize, Ordering::Release);
        self.wake();
    }

    pub fn send(&self, m: Msg) {
        if self.tx.send(m).is_ok() {
            self.wake();
        }
    }

    fn wake(&self) {
        let h = self.hwnd.load(Ordering::Acquire);
        if h != 0 && !self.pending.swap(true, Ordering::AcqRel) {
            let posted =
                unsafe { PostMessageW(Some(HWND(h as *mut _)), WM_APP_MSG, WPARAM(0), LPARAM(0)) };
            if posted.is_err() {
                self.pending.store(false, Ordering::Release);
            }
        }
    }

    /// Called by the UI before draining the channel, so later sends post a new wake-up.
    pub fn begin_drain(&self) {
        self.pending.store(false, Ordering::Release);
    }
}
