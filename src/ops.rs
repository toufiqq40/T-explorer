//! Shared background job control, live progress reporting, and conflict resolution
//! for fast Copy / Move / Paste / ZIP Extract / Compress operations.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};

static NEXT_JOB_ID: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JobKind {
    Copy,
    Move,
    Extract,
    Compress,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConflictChoice {
    Replace,
    Skip,
    KeepBoth,
}

/// Explorer's answer to a file another program is holding open.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LockAction {
    Retry,
    Skip,
    Cancel,
}

/// A file the copy engine could not read because something else has it open.
#[derive(Clone, Debug)]
pub struct JobLocked {
    pub id: u64,
    pub file_name: String,
    /// Explorer titles the dialog "Folder In Use" when the item being moved is a folder.
    pub is_dir: bool,
    /// Explorer's dialog also carries a card with the item's size and modified date.
    pub size: u64,
    pub mtime: u64,
    /// Program holding the file open, when the system can say. Explorer names it too.
    pub holder: String,
}

#[derive(Default)]
struct LockSlot {
    response: Option<LockAction>,
    apply_all: bool,
    /// Set with Explorer's "Do this for all current items" tick, so a folder full of locked files
    /// is answered once instead of file by file.
    remembered: Option<LockAction>,
}

#[derive(Default)]
struct ConflictSlot {
    pending: bool,
    response: Option<(ConflictChoice, bool)>,
    remembered: Option<ConflictChoice>,
}

/// Shared synchronization handle between a background IO worker and the UI popup.
pub struct JobControl {
    pub id: u64,
    pub kind: JobKind,
    pub paused: AtomicBool,
    pub cancelled: AtomicBool,
    /// Explorer's compare view offers "Skip file(s) with the same date and size"; once ticked,
    /// identical items are skipped without another question.
    skip_identical: AtomicBool,
    conflict: (Mutex<ConflictSlot>, Condvar),
    lock: (Mutex<LockSlot>, Condvar),
    /// Serializes the conflict dialog across the worker threads of one job. The UI keeps a single
    /// card, so two threads asking at once would overwrite one another and leave the loser waiting
    /// on a question that is no longer on screen.
    conflict_gate: Mutex<()>,
}

impl JobControl {
    pub fn new(kind: JobKind) -> Arc<Self> {
        let ctrl = Arc::new(JobControl {
            id: NEXT_JOB_ID.fetch_add(1, Ordering::Relaxed),
            kind,
            paused: AtomicBool::new(false),
            cancelled: AtomicBool::new(false),
            skip_identical: AtomicBool::new(false),
            conflict: (Mutex::new(ConflictSlot::default()), Condvar::new()),
            conflict_gate: Mutex::new(()),
            lock: (Mutex::new(LockSlot::default()), Condvar::new()),
        });
        register(ctrl.clone());
        ctrl
    }

    pub fn skip_identical(&self) -> bool {
        self.skip_identical.load(Ordering::Relaxed)
    }

    pub fn set_skip_identical(&self, on: bool) {
        self.skip_identical.store(on, Ordering::Relaxed);
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Relaxed)
    }

    pub fn is_paused(&self) -> bool {
        self.paused.load(Ordering::Relaxed)
    }

    /// Blocks gently while paused (returns `false` if cancelled while paused).
    pub fn wait_if_paused(&self) -> bool {
        while self.is_paused() {
            if self.is_cancelled() {
                return false;
            }
            std::thread::sleep(std::time::Duration::from_millis(40));
        }
        !self.is_cancelled()
    }

    /// Runs one Explorer conflict question for this job, alone and to completion. Pass the answer
    /// through `ask_conflict`; never ask from two threads at once.
    pub fn with_conflict_gate<R>(&self, f: impl FnOnce() -> R) -> R {
        let _gate = self.conflict_gate.lock().unwrap_or_else(|e| e.into_inner());
        f()
    }

    /// Returns the remembered conflict decision if the user selected "Apply to all".
    pub fn remembered_conflict(&self) -> Option<ConflictChoice> {
        self.conflict
            .0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remembered
    }

    /// Blocks the worker until the UI sends a conflict resolution choice (or cancels).
    pub fn wait_conflict(&self) -> Option<ConflictChoice> {
        let (m, cv) = &self.conflict;
        let mut slot = m.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(r) = slot.remembered {
            return Some(r);
        }
        slot.pending = true;
        // Deliberately not clearing a stale `response` here: the UI can answer between the
        // `JobConflict` message and this call, and wiping that answer would leave the worker
        // blocked on a click the user already made (every successful read consumes the response
        // with `take()`, so nothing is ever reused for a different file).
        while slot.response.is_none() {
            if self.is_cancelled() {
                slot.pending = false;
                return None;
            }
            let (s, _) = cv
                .wait_timeout(slot, std::time::Duration::from_millis(120))
                .unwrap_or_else(|e| e.into_inner());
            slot = s;
        }
        slot.pending = false;
        let (choice, apply_all) = slot.response.take()?;
        if apply_all {
            slot.remembered = Some(choice);
        }
        Some(choice)
    }

    pub fn remembered_lock(&self) -> Option<LockAction> {
        self.lock
            .0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remembered
    }

    /// Blocks the worker until the UI answers the "file is open" question. Cancelling the job
    /// counts as Cancel, so a worker can never wait forever on a dismissed card.
    pub fn wait_locked(&self) -> LockAction {
        let (m, cv) = &self.lock;
        let mut slot = m.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(r) = slot.remembered {
            return r;
        }
        while slot.response.is_none() {
            if self.is_cancelled() {
                return LockAction::Cancel;
            }
            let (s, _) = cv
                .wait_timeout(slot, std::time::Duration::from_millis(120))
                .unwrap_or_else(|e| e.into_inner());
            slot = s;
        }
        let action = slot.response.take().unwrap_or(LockAction::Cancel);
        if slot.apply_all {
            slot.remembered = Some(action);
        }
        action
    }

    /// Called by the UI thread when the user picks Try Again / Skip / Cancel.
    pub fn resolve_locked(&self, action: LockAction, apply_all: bool) {
        let (m, cv) = &self.lock;
        {
            let mut slot = m.lock().unwrap_or_else(|e| e.into_inner());
            slot.response = Some(action);
            slot.apply_all = apply_all;
        }
        cv.notify_all();
    }

    /// Called by the UI thread when the user picks Replace / Skip / Keep both.
    pub fn resolve_conflict(&self, choice: ConflictChoice, apply_all: bool) {
        let (m, cv) = &self.conflict;
        let mut slot = m.lock().unwrap_or_else(|e| e.into_inner());
        slot.response = Some((choice, apply_all));
        if apply_all {
            slot.remembered = Some(choice);
        }
        cv.notify_all();
    }

    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Relaxed);
        self.paused.store(false, Ordering::Relaxed);
        self.conflict.1.notify_all();
    }

    pub fn toggle_pause(&self) -> bool {
        let prev = self.paused.load(Ordering::Relaxed);
        let next = !prev;
        self.paused.store(next, Ordering::Relaxed);
        next
    }
}

fn registry() -> &'static Mutex<Vec<Arc<JobControl>>> {
    static R: std::sync::OnceLock<Mutex<Vec<Arc<JobControl>>>> = std::sync::OnceLock::new();
    R.get_or_init(Default::default)
}

fn register(ctrl: Arc<JobControl>) {
    registry()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push(ctrl);
}

pub fn unregister(id: u64) {
    registry()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .retain(|c| c.id != id);
}

pub fn get(id: u64) -> Option<Arc<JobControl>> {
    registry()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .find(|c| c.id == id)
        .cloned()
}

pub fn has_active_jobs() -> bool {
    !registry()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .is_empty()
}

/// Snapshot of a running operation sent from workers to the UI popup.
#[derive(Clone, Debug)]
pub struct JobProgress {
    pub id: u64,
    pub kind: JobKind,
    pub title: String,
    pub current_file: String,
    pub done_files: usize,
    pub total_files: usize,
    pub done_bytes: u64,
    pub total_bytes: u64,
    pub speed_bps: u64,
    pub paused: bool,
    pub indeterminate: bool,
}

/// Conflict details sent when a destination file already exists.
#[derive(Clone, Debug)]
pub struct JobConflict {
    pub id: u64,
    pub file_name: String,
    pub src_size: u64,
    pub dst_size: u64,
    /// FILETIMEs of both versions, so the card can show what Explorer shows: date and size of each
    /// side instead of two anonymous numbers.
    pub src_mtime: u64,
    pub dst_mtime: u64,
    /// Destination folder name, used in the "The destination already has a file named ..." line.
    pub dst_folder: String,
    /// Where the incoming version came from (source folder, or the archive for an extract), shown
    /// as Explorer's "Files from ..." column in the compare view.
    pub src_label: String,
    /// Conflicts still queued behind this one (Explorer pluralises its buttons with it).
    pub remaining: usize,
    /// Set when keeping both is not something the operation can do - handing an archive to tar.exe
    /// has no per-file rename - so the card leaves the command out instead of lying about it.
    pub no_keep_both: bool,
}
