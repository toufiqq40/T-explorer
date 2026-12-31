//! High-speed multithreaded Copy / Move engine with live progress, speed,
//! Pause / Resume / Cancel, and Replace / Skip / Keep-both conflict prompts.
//!
//! * Same-volume **Move**: instant metadata-only `std::fs::rename` (0 ms even for 50 GB folders).
//! * **Copy** / cross-volume **Move**: scans trees with `FindFirstFileExW(LARGE_FETCH)` and copies
//!   files in parallel across a bounded worker pool (2–8 threads) using Win32 `CopyFileExW`
//!   with a live `LPPROGRESS_ROUTINE` callback.

use std::ffi::c_void;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use windows::core::{BOOL, PCWSTR};
use windows::Win32::Foundation::HANDLE;
use windows::Win32::Storage::FileSystem::{
    CopyFileExW, FindClose, FindExInfoBasic, FindExSearchNameMatch, FindFirstFileExW,
    FindNextFileW, MoveFileExW, COPYFILE_FLAGS, COPYPROGRESSROUTINE_PROGRESS,
    FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT, FIND_FIRST_EX_LARGE_FETCH,
    LPPROGRESS_ROUTINE_CALLBACK_REASON, MOVEFILE_REPLACE_EXISTING, WIN32_FIND_DATAW,
};

use crate::msg::{Msg, Notifier};
use crate::ops::{
    self, ConflictChoice, JobConflict, JobControl, JobKind, JobLocked, JobProgress, LockAction,
};
use crate::platform::{from_wide, long_path};

/// Returns true if `src` is the same path as `dst` or an ancestor directory of `dst`.
/// Uses normalized lowercase Windows comparison with separator boundary checks so `C:\foo`
/// does NOT match `C:\foobar`.
fn is_same_or_descendant(src: &Path, dst: &Path) -> bool {
    let norm = |p: &Path| -> String {
        let s = p.to_string_lossy().replace('/', "\\").to_lowercase();
        let s = s.strip_prefix("\\\\?\\").unwrap_or(&s).to_string();
        s.trim_end_matches('\\').to_string()
    };
    let s = norm(src);
    let d = norm(dst);
    if s.is_empty() || d.is_empty() {
        return false;
    }
    if s == d {
        return true;
    }
    d.strip_prefix(&s)
        .is_some_and(|rest| rest.starts_with('\\'))
}

/// True when `a` and `b` name the same folder. Compares normalized Windows paths, so
/// `C:\Foo\` and `c:/foo` count as equal.
fn same_folder(a: &Path, b: &Path) -> bool {
    let norm = |p: &Path| {
        p.to_string_lossy()
            .replace('/', "\\")
            .trim_end_matches('\\')
            .to_lowercase()
    };
    norm(a) == norm(b)
}

fn is_reparse_point(p: &Path) -> bool {
    use std::os::windows::fs::MetadataExt;
    std::fs::symlink_metadata(p)
        .map(|m| m.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0)
        .unwrap_or(false)
}

/// Picks a non-colliding copy name (`foo - Copy.txt`, `foo - Copy (2).txt`).
fn unique_copy_dest(dst_dir: &Path, src: &Path) -> PathBuf {
    let name = src
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "item".into());
    let direct = dst_dir.join(&name);
    if !direct.exists() {
        return direct;
    }
    let is_dir = src.is_dir();
    let (stem, ext) = if is_dir {
        (name.as_str(), "")
    } else {
        match name.rfind('.') {
            Some(i) if i > 0 => (&name[..i], &name[i..]),
            _ => (name.as_str(), ""),
        }
    };
    let c1 = dst_dir.join(format!("{stem} - Copy{ext}"));
    if !c1.exists() {
        return c1;
    }
    for n in 2u32..100_000 {
        let cand = dst_dir.join(format!("{stem} - Copy ({n}){ext}"));
        if !cand.exists() {
            return cand;
        }
    }
    dst_dir.join(format!("{stem} - Copy ({}){ext}", std::process::id()))
}

/// Explorer's "keep both" naming: the incoming copy takes a number, starting at `(2)`, and the
/// existing file is left alone. Distinct from [`unique_copy_dest`], which is the `- Copy` template
/// used when a folder is pasted next to itself.
pub(crate) fn numbered_copy_dest(dst_dir: &Path, name: &str, is_dir: bool) -> PathBuf {
    let direct = dst_dir.join(name);
    if std::fs::symlink_metadata(&direct).is_err() {
        return direct;
    }
    let (stem, ext) = if is_dir {
        (name, "")
    } else {
        match name.rfind('.') {
            Some(i) if i > 0 => (&name[..i], &name[i..]),
            _ => (name, ""),
        }
    };
    for n in 2u32..100_000 {
        let cand = dst_dir.join(format!("{stem} ({n}){ext}"));
        if std::fs::symlink_metadata(&cand).is_err() {
            return cand;
        }
    }
    dst_dir.join(format!("{stem} ({}){ext}", std::process::id()))
}

fn collect_files(root_src: &Path, root_dst: &Path, out: &mut Vec<(PathBuf, PathBuf, u64)>) {
    let mut stack = vec![(root_src.to_path_buf(), root_dst.to_path_buf())];
    while let Some((sdir, ddir)) = stack.pop() {
        let _ = std::fs::create_dir_all(&ddir);
        let pattern = long_path(&sdir.join("*"));
        unsafe {
            let mut d = WIN32_FIND_DATAW::default();
            let Ok(h) = FindFirstFileExW(
                PCWSTR(pattern.as_ptr()),
                FindExInfoBasic,
                &mut d as *mut _ as _,
                FindExSearchNameMatch,
                None,
                FIND_FIRST_EX_LARGE_FETCH,
            ) else {
                continue;
            };
            loop {
                let name = from_wide(&d.cFileName);
                if name != "." && name != ".." {
                    let sp = sdir.join(&name);
                    let dp = ddir.join(&name);
                    let attrs = d.dwFileAttributes;
                    if attrs & FILE_ATTRIBUTE_DIRECTORY.0 != 0 {
                        if attrs & FILE_ATTRIBUTE_REPARSE_POINT.0 == 0 {
                            stack.push((sp, dp));
                        }
                    } else {
                        let sz = ((d.nFileSizeHigh as u64) << 32) | d.nFileSizeLow as u64;
                        out.push((sp, dp, sz));
                    }
                }
                if FindNextFileW(h, &mut d).is_err() {
                    break;
                }
            }
            let _ = FindClose(h);
        }
    }
}

/// Splits planned pairs into files that can be copied right away and files whose destination name
/// is already taken. Explorer starts the transfer and only asks about the clashes afterwards.
fn partition_conflicts(
    pairs: Vec<(PathBuf, PathBuf, u64)>,
) -> (Vec<(PathBuf, PathBuf, u64)>, Vec<(PathBuf, PathBuf, u64)>) {
    let mut clean = Vec::with_capacity(pairs.len());
    let mut clash = Vec::new();
    for pr in pairs {
        if std::fs::symlink_metadata(&pr.1).is_ok() {
            clash.push(pr);
        } else {
            clean.push(pr);
        }
    }
    (clean, clash)
}

fn sum_bytes(pairs: &[(PathBuf, PathBuf, u64)]) -> u64 {
    pairs
        .iter()
        .map(|(_, _, sz)| *sz)
        .fold(0u64, u64::saturating_add)
}

/// Applies the conflict rules to files that a folder merge would overwrite: asks once per file
/// (or uses the remembered choice). Skipped files are dropped from the list.
fn resolve_pair_conflicts(
    pairs: Vec<(PathBuf, PathBuf, u64)>,
    ctrl: &Arc<JobControl>,
    notifier: &Notifier,
) -> Vec<(PathBuf, PathBuf, u64)> {
    let mut out = Vec::with_capacity(pairs.len());
    let queued = pairs.len();
    for (i, (src, dst, sz)) in pairs.into_iter().enumerate() {
        if ctrl.is_cancelled() {
            break;
        }
        // Still no entry at that name: nothing to ask about.
        if std::fs::symlink_metadata(&dst).is_err() {
            out.push((src, dst, sz));
            continue;
        }
        if let Some(target) =
            resolve_dest_conflict(&src, dst, false, queued - i - 1, ctrl, notifier)
        {
            out.push((src, target, sz));
        }
    }
    out
}

struct ProgressCtx {
    totals: JobTotals,
    ctrl: Arc<JobControl>,
    done_bytes: Arc<AtomicU64>,
    last_reported: u64,
    done_files: Arc<AtomicUsize>,
    title: String,
    file_name: String,
    started: Instant,
    last_emit: Mutex<Instant>,
    notifier: Notifier,
}

unsafe extern "system" fn copy_progress_cb(
    _total_file_size: i64,
    total_bytes_transferred: i64,
    _stream_size: i64,
    _stream_bytes_transferred: i64,
    _stream_number: u32,
    _callback_reason: LPPROGRESS_ROUTINE_CALLBACK_REASON,
    _source_file: HANDLE,
    _destination_file: HANDLE,
    lp_data: *const c_void,
) -> COPYPROGRESSROUTINE_PROGRESS {
    if lp_data.is_null() {
        return COPYPROGRESSROUTINE_PROGRESS(0); // PROGRESS_CONTINUE
    }
    let ctx = &mut *(lp_data as *mut ProgressCtx);
    if !ctx.ctrl.wait_if_paused() {
        return COPYPROGRESSROUTINE_PROGRESS(1); // PROGRESS_CANCEL
    }
    let cur = total_bytes_transferred.max(0) as u64;
    if cur > ctx.last_reported {
        let delta = cur - ctx.last_reported;
        ctx.last_reported = cur;
        let done = ctx.done_bytes.fetch_add(delta, Ordering::Relaxed) + delta;
        let mut last = ctx.last_emit.lock().unwrap_or_else(|e| e.into_inner());
        if last.elapsed().as_millis() >= 65 {
            *last = Instant::now();
            let elapsed = ctx.started.elapsed().as_secs_f64().max(0.05);
            let speed = (done as f64 / elapsed) as u64;
            ctx.notifier.send(Msg::JobProgress(JobProgress {
                id: ctx.ctrl.id,
                kind: ctx.ctrl.kind,
                title: ctx.title.clone(),
                current_file: ctx.file_name.clone(),
                done_files: ctx.totals.files_base + ctx.done_files.load(Ordering::Relaxed),
                total_files: ctx.totals.total_files,
                done_bytes: ctx.totals.bytes_base.saturating_add(done),
                total_bytes: ctx.totals.total_bytes,
                speed_bps: speed,
                paused: ctx.ctrl.is_paused(),
                indeterminate: ctx.totals.total_bytes == 0,
            }));
        }
    }
    COPYPROGRESSROUTINE_PROGRESS(0) // PROGRESS_CONTINUE
}

/// Cumulative progress base, so a job that copies first and asks about conflicts afterwards still
/// shows one continuous progress bar instead of restarting it for the second batch.
#[derive(Clone, Copy, Default)]
struct JobTotals {
    files_base: usize,
    bytes_base: u64,
    total_files: usize,
    total_bytes: u64,
}

impl JobTotals {
    /// Totals for a job made up of this one batch.
    fn single(pairs: &[(PathBuf, PathBuf, u64)]) -> JobTotals {
        JobTotals {
            files_base: 0,
            bytes_base: 0,
            total_files: pairs.len(),
            total_bytes: pairs
                .iter()
                .map(|(_, _, sz)| *sz)
                .fold(0u64, u64::saturating_add),
        }
    }
}

/// What a parallel copy achieved. `skipped` means at least one file was deliberately not written
/// (the user answered Skip to a "File In Use" question), which is not a failure but must stop a
/// move from deleting the source: the destination would be missing that file.
pub struct CopyOutcome {
    pub ok: bool,
    pub skipped: bool,
}

struct CopyBatchCtx<'a> {
    totals: JobTotals,
    ctrl: &'a Arc<JobControl>,
    done_bytes: &'a Arc<AtomicU64>,
    done_files: &'a Arc<AtomicUsize>,
    skipped: &'a AtomicBool,
    title: &'a str,
    started: Instant,
    notifier: &'a Notifier,
}

/// Explorer's "file is open" question for one item, answered on the same job handle the conflict
/// card uses. It shares the conflict gate: the UI keeps exactly one question on screen, so a
/// Replace-or-Skip card and a File-In-Use card must never be up at the same time.
fn ask_locked(batch: &CopyBatchCtx<'_>, src: &Path) -> LockAction {
    batch.ctrl.with_conflict_gate(|| {
        if let Some(a) = batch.ctrl.remembered_lock() {
            return a;
        }
        let meta = std::fs::symlink_metadata(src).ok();
        let file_name = src
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let is_dir = meta.as_ref().is_some_and(|m| m.is_dir());
        batch.notifier.send(Msg::JobLocked(JobLocked {
            id: batch.ctrl.id,
            file_name,
            is_dir,
            size: meta.as_ref().map(|m| m.len()).unwrap_or(0),
            mtime: filetime_of(src),
            holder: crate::platform::file_in_use_by(src).unwrap_or_default(),
        }));
        batch.ctrl.wait_locked()
    })
}

fn copy_one_win32(src: &Path, dst: &Path, batch: &CopyBatchCtx<'_>) -> bool {
    if !batch.ctrl.wait_if_paused() {
        return false;
    }
    if let Some(p) = dst.parent() {
        let _ = std::fs::create_dir_all(p);
    }
    let file_name = src
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let mut ctx = ProgressCtx {
        totals: batch.totals,
        ctrl: batch.ctrl.clone(),
        done_bytes: batch.done_bytes.clone(),
        last_reported: 0,
        done_files: batch.done_files.clone(),
        title: batch.title.to_string(),
        file_name,
        started: batch.started,
        last_emit: Mutex::new(Instant::now()),
        notifier: batch.notifier.clone(),
    };
    let ws = long_path(src);
    let wd = long_path(dst);
    let mut cancel_flag = BOOL(0);
    let ok = 'copy: loop {
        cancel_flag = BOOL(0);
        let res = unsafe {
            CopyFileExW(
                PCWSTR(ws.as_ptr()),
                PCWSTR(wd.as_ptr()),
                Some(copy_progress_cb),
                Some(&mut ctx as *mut _ as *const c_void),
                Some(&mut cancel_flag),
                COPYFILE_FLAGS(0),
            )
        };
        match res {
            Ok(()) => break 'copy true,
            Err(e) => {
                // ERROR_SHARING_VIOLATION / ERROR_LOCK_VIOLATION: Explorer asks what to do instead
                // of dropping the file on the floor. Any other error keeps failing as before.
                let code = (e.code().0 & 0x0000_FFFF) as u32;
                if !matches!(code, 32 | 33) || batch.ctrl.is_cancelled() {
                    break 'copy false;
                }
                match ask_locked(batch, src) {
                    LockAction::Retry => continue 'copy,
                    LockAction::Cancel => {
                        batch.ctrl.cancel();
                        break 'copy false;
                    }
                    LockAction::Skip => {
                        // Explorer moves on: the file is not copied and is not a failure. It is
                        // recorded as skipped, because a move must leave the source of a file it
                        // never wrote exactly where it was. Only the bytes are added here; the
                        // shared bookkeeping below counts the file itself, so counting it here too
                        // would push the bar past its total.
                        batch.skipped.store(true, Ordering::Relaxed);
                        let size = std::fs::metadata(src).map(|m| m.len()).unwrap_or(0);
                        batch.done_bytes.fetch_add(size, Ordering::Relaxed);
                        break 'copy true;
                    }
                }
            }
        }
    };
    if ok {
        let df = batch.done_files.fetch_add(1, Ordering::Relaxed) + 1;
        let db = batch.done_bytes.load(Ordering::Relaxed);
        let elapsed = batch.started.elapsed().as_secs_f64().max(0.05);
        let speed = (db as f64 / elapsed) as u64;
        batch.notifier.send(Msg::JobProgress(JobProgress {
            id: batch.ctrl.id,
            kind: batch.ctrl.kind,
            title: batch.title.to_string(),
            current_file: ctx.file_name.clone(),
            done_files: batch.totals.files_base + df,
            total_files: batch.totals.total_files,
            done_bytes: batch.totals.bytes_base.saturating_add(db),
            total_bytes: batch.totals.total_bytes,
            speed_bps: speed,
            paused: batch.ctrl.is_paused(),
            indeterminate: batch.totals.total_bytes == 0,
        }));
    }
    ok
}

/// FILETIME (100 ns ticks since 1601-01-01) of a path's modification time, 0 when unknown.
pub(crate) fn filetime_of(path: &Path) -> u64 {
    use std::time::UNIX_EPOCH;
    /// Unix epoch to Windows FILETIME epoch, in 100 ns ticks.
    const EPOCH_DIFF: u64 = 116_444_736_000_000_000;
    std::fs::symlink_metadata(path)
        .ok()
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| EPOCH_DIFF + d.as_secs() * 10_000_000 + (d.subsec_nanos() as u64) / 100)
        .unwrap_or(0)
}

pub(crate) fn resolve_dest_conflict(
    src: &Path,
    dst: PathBuf,
    same_folder_paste: bool,
    remaining: usize,
    ctrl: &Arc<JobControl>,
    notifier: &Notifier,
) -> Option<PathBuf> {
    // `symlink_metadata` rather than `exists`: a hidden, system or broken-link entry still holds
    // the name, and Explorer warns about it.
    if std::fs::symlink_metadata(&dst).is_err() {
        return Some(dst);
    }
    let dst_name = dst
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    if same_folder_paste {
        return dst
            .parent()
            .map(|p| unique_copy_dest(p, src))
            .or_else(|| Some(numbered_copy_dest(&dst.parent()?, &dst_name, src.is_dir())));
    }
    let src_size = std::fs::metadata(src).map(|m| m.len()).unwrap_or(0);
    let src_label = src
        .parent()
        .and_then(|p| p.file_name())
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let choice = ask_conflict(
        ctrl,
        notifier,
        dst_name.clone(),
        src_size,
        filetime_of(src),
        src_label,
        &dst,
        remaining,
    )?;
    match choice {
        ConflictChoice::Replace => Some(dst),
        ConflictChoice::Skip => None,
        // "Keep both" keeps the existing file at its name and numbers the incoming copy.
        ConflictChoice::KeepBoth => dst
            .parent()
            .map(|p| numbered_copy_dest(p, &dst_name, src.is_dir())),
    }
}

/// Shows Explorer's "Replace or Skip Files" prompt for one destination name and returns the
/// answer, or `None` when the job was cancelled. Shared by the copy engine and archive extraction
/// so both ask the same question in the same words.
pub(crate) fn ask_conflict(
    ctrl: &Arc<JobControl>,
    notifier: &Notifier,
    file_name: String,
    src_size: u64,
    src_mtime: u64,
    src_label: String,
    dst: &Path,
    remaining: usize,
) -> Option<ConflictChoice> {
    // One question per job at a time, so a parallel worker never answers a card that the UI has
    // already replaced with another file's.
    ctrl.with_conflict_gate(|| {
        if let Some(c) = ctrl.remembered_conflict() {
            return Some(c);
        }
        let dst_size = std::fs::metadata(dst).map(|m| m.len()).unwrap_or(0);
        // Ticked in Explorer's compare view: identical files are skipped without asking again.
        let dst_mtime = filetime_of(dst);
        if ctrl.skip_identical() && dst_size == src_size && dst_mtime == src_mtime {
            return Some(ConflictChoice::Skip);
        }
        let dst_folder = dst
            .parent()
            .and_then(|p| p.file_name())
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        notifier.send(Msg::JobConflict(JobConflict {
            id: ctrl.id,
            file_name,
            src_size,
            dst_size,
            src_mtime,
            dst_mtime,
            dst_folder,
            src_label,
            remaining,
            no_keep_both: false,
        }));
        ctrl.wait_conflict()
    })
}

fn copy_pairs_parallel(
    pairs: Vec<(PathBuf, PathBuf, u64)>,
    totals: JobTotals,
    ctrl: &Arc<JobControl>,
    title: &str,
    notifier: &Notifier,
) -> CopyOutcome {
    if pairs.is_empty() {
        return CopyOutcome {
            ok: true,
            skipped: false,
        };
    }
    let done_bytes = Arc::new(AtomicU64::new(0));
    let done_files = Arc::new(AtomicUsize::new(0));
    let skipped = AtomicBool::new(false);
    let started = Instant::now();

    notifier.send(Msg::JobProgress(JobProgress {
        id: ctrl.id,
        kind: ctrl.kind,
        title: title.to_string(),
        current_file: pairs[0]
            .0
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default(),
        done_files: totals.files_base,
        total_files: totals.total_files,
        done_bytes: totals.bytes_base,
        total_bytes: totals.total_bytes,
        speed_bps: 0,
        paused: false,
        indeterminate: totals.total_bytes == 0,
    }));

    let batch = CopyBatchCtx {
        totals,
        ctrl,
        done_bytes: &done_bytes,
        done_files: &done_files,
        skipped: &skipped,
        title,
        started,
        notifier,
    };

    if pairs.len() <= 2 {
        let mut ok = true;
        for (s, d, _) in pairs.iter() {
            if !copy_one_win32(s, d, &batch) {
                ok = false;
                break;
            }
        }
        return CopyOutcome {
            ok,
            skipped: skipped.load(Ordering::Relaxed),
        };
    }
    let workers = std::thread::available_parallelism()
        .map(|n| n.get().clamp(2, 6))
        .unwrap_or(4)
        .min(pairs.len());
    let queue = Arc::new(Mutex::new(pairs));
    let ok = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let batch_ref = &batch;
    std::thread::scope(|scope| {
        for _ in 0..workers {
            let q = queue.clone();
            let ok = ok.clone();
            scope.spawn(move || loop {
                if !batch_ref.ctrl.wait_if_paused() {
                    ok.store(false, Ordering::Relaxed);
                    return;
                }
                let job = q.lock().unwrap_or_else(|e| e.into_inner()).pop();
                let Some((s, d, _)) = job else { break };
                if !copy_one_win32(&s, &d, batch_ref) {
                    ok.store(false, Ordering::Relaxed);
                }
            });
        }
    });
    CopyOutcome {
        ok: ok.load(Ordering::Relaxed),
        skipped: skipped.load(Ordering::Relaxed),
    }
}

/// Fast multithreaded Copy into `dst_dir` on a background thread with live progress + conflicts.
pub fn fast_copy(srcs: Vec<PathBuf>, dst_dir: PathBuf, notifier: Notifier) {
    let ctrl = JobControl::new(JobKind::Copy);
    let id = ctrl.id;
    std::thread::spawn(move || {
        let count = srcs.len();
        let title = if count == 1 {
            format!(
                "Copying {}",
                srcs[0]
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| "item".into())
            )
        } else {
            format!("Copying {count} items")
        };
        let mut pairs = Vec::new();
        let mut created_dirs: Vec<(PathBuf, u64)> = Vec::new();
        for s in &srcs {
            if ctrl.is_cancelled() || !s.exists() {
                continue;
            }
            // This engine cannot copy a directory junction, and copying a folder into (or over)
            // its own destination never ends. Refuse both up front: waiting until after the
            // conflict question means a "Replace" answer has already deleted the file that is then
            // left without a replacement.
            if s.is_dir() && (is_reparse_point(s) || is_same_or_descendant(s, &dst_dir)) {
                continue;
            }
            let same_dir = s.parent().is_some_and(|p| same_folder(p, &dst_dir));
            let name = s
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| "item".into());
            let raw_target = dst_dir.join(&name);
            // Explorer's default ("Hide folder merge conflicts" is on) merges a folder pasted onto
            // a folder of the same name instead of creating "X - Copy", and only asks about the
            // individual files whose names clash inside it.
            let mut merges = false;
            let target = if s.is_dir() {
                if same_dir {
                    // Pasting a folder next to itself is the one case Explorer renames.
                    unique_copy_dest(&dst_dir, s)
                } else if raw_target.is_dir() {
                    merges = true;
                    raw_target
                } else if raw_target.exists() {
                    // A file sits where the folder would go: a plain name conflict. Replacing means
                    // the blocking file is removed and the folder takes its name.
                    match resolve_dest_conflict(s, raw_target.clone(), false, 0, &ctrl, &notifier) {
                        Some(t) => {
                            if t == raw_target {
                                let _ = std::fs::remove_file(&raw_target);
                            }
                            t
                        }
                        None => continue,
                    }
                } else {
                    raw_target
                }
            } else {
                match resolve_dest_conflict(s, raw_target, same_dir, 0, &ctrl, &notifier) {
                    Some(t) => t,
                    None => continue,
                }
            };
            if s.is_dir() {
                let before = pairs.len();
                collect_files(s, &target, &mut pairs);
                let sz: u64 = pairs[before..]
                    .iter()
                    .map(|(_, _, b)| *b)
                    .fold(0u64, u64::saturating_add);
                // A merged folder already held other files, so `sz` is not its size: leave it out
                // rather than caching a wrong number (the folder's mtime changed, so the size cache
                // misses and recomputes on demand).
                if !merges {
                    created_dirs.push((target, sz));
                }
            } else {
                let sz = std::fs::metadata(s).map(|m| m.len()).unwrap_or(0);
                pairs.push((s.clone(), target, sz));
            }
        }
        // Explorer copies everything that needs no decision first, then asks about the name
        // clashes: the transfer visibly starts, and cancelling at the question keeps the files
        // already written.
        let (clean, clashes) = partition_conflicts(pairs);
        let clean_len = clean.len();
        let clean_bytes = sum_bytes(&clean);
        let all_bytes = clean_bytes.saturating_add(sum_bytes(&clashes));
        if !ctrl.is_cancelled() && !clean.is_empty() {
            let totals = JobTotals {
                files_base: 0,
                bytes_base: 0,
                total_files: clean_len + clashes.len(),
                total_bytes: all_bytes,
            };
            let _ = copy_pairs_parallel(clean, totals, &ctrl, &title, &notifier);
        }
        if !ctrl.is_cancelled() && !clashes.is_empty() {
            let mut redo: Vec<(PathBuf, PathBuf, u64)> = Vec::with_capacity(clashes.len());
            let queued = clashes.len();
            for (i, (src, dst, sz)) in clashes.into_iter().enumerate() {
                if ctrl.is_cancelled() {
                    break;
                }
                if let Some(t) =
                    resolve_dest_conflict(&src, dst, false, queued - i - 1, &ctrl, &notifier)
                {
                    redo.push((src, t, sz));
                }
            }
            if !ctrl.is_cancelled() && !redo.is_empty() {
                // Skipped files shrink the total so the bar can still reach 100%.
                let totals = JobTotals {
                    files_base: clean_len,
                    bytes_base: clean_bytes,
                    total_files: clean_len + redo.len(),
                    total_bytes: clean_bytes.saturating_add(sum_bytes(&redo)),
                };
                let _ = copy_pairs_parallel(redo, totals, &ctrl, &title, &notifier);
            }
        }
        let computed_sizes = if ctrl.is_cancelled() {
            Vec::new()
        } else {
            created_dirs
        };
        ops::unregister(id);
        notifier.send(Msg::JobDone {
            id,
            folders: vec![dst_dir],
            computed_sizes,
        });
    });
}

/// Fast Move into `dst_dir`: instant same-volume rename first, parallel copy+delete across volumes.
pub fn fast_move(srcs: Vec<PathBuf>, dst_dir: PathBuf, notifier: Notifier) {
    let ctrl = JobControl::new(JobKind::Move);
    let id = ctrl.id;
    std::thread::spawn(move || {
        let count = srcs.len();
        let title = if count == 1 {
            format!(
                "Moving {}",
                srcs[0]
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| "item".into())
            )
        } else {
            format!("Moving {count} items")
        };
        let mut refresh = vec![dst_dir.clone()];
        let mut computed_sizes: Vec<(PathBuf, u64)> = Vec::new();
        for s in srcs {
            if ctrl.is_cancelled() || !s.exists() {
                continue;
            }
            if let Some(parent) = s.parent() {
                if same_folder(parent, &dst_dir) {
                    continue;
                }
                refresh.push(parent.to_path_buf());
            }
            let is_dir = s.is_dir();
            if is_dir && is_same_or_descendant(&s, &dst_dir) {
                continue;
            }
            let name = s
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| "item".into());
            let raw_target = dst_dir.join(&name);
            // As in Explorer's default, moving a folder onto a folder of the same name merges the
            // two trees; only files whose names clash inside are asked about.
            let mut merges = false;
            let target = if is_dir && raw_target.is_dir() {
                merges = true;
                raw_target
            } else if is_dir {
                match resolve_dest_conflict(&s, raw_target.clone(), false, 0, &ctrl, &notifier) {
                    Some(t) => {
                        if t == raw_target {
                            // Replacing a file with a folder: the file has to go first.
                            let _ = std::fs::remove_file(&raw_target);
                        }
                        t
                    }
                    None => continue,
                }
            } else {
                match resolve_dest_conflict(&s, raw_target, false, 0, &ctrl, &notifier) {
                    Some(t) => t,
                    None => continue,
                }
            };
            // Fast path: atomic same-volume metadata rename (never pre-delete target!).
            let renamed = if std::fs::rename(&s, &target).is_ok() {
                true
            } else if !is_dir {
                // Atomic replace on same volume when destination already exists.
                let ws = long_path(&s);
                let wd = long_path(&target);
                unsafe {
                    MoveFileExW(
                        PCWSTR(ws.as_ptr()),
                        PCWSTR(wd.as_ptr()),
                        MOVEFILE_REPLACE_EXISTING,
                    )
                    .is_ok()
                }
            } else {
                false
            };
            if renamed {
                if target.is_dir() {
                    let cancel_none = std::sync::atomic::AtomicBool::new(false);
                    let sz = crate::fs::calc_folder_size(&target, &cancel_none);
                    computed_sizes.push((target, sz));
                }
                continue;
            }
            // Refuse cross-volume copy+delete fallback on a directory reparse point/junction so
            // we never silently drop its link or touch its target.
            if is_dir && is_reparse_point(&s) {
                continue;
            }
            // Cross-volume fallback: parallel copy + remove source only if all copies succeeded.
            let mut pairs = Vec::new();
            if is_dir {
                collect_files(&s, &target, &mut pairs);
            } else {
                let sz = std::fs::metadata(&s).map(|m| m.len()).unwrap_or(0);
                pairs.push((s.clone(), target.clone(), sz));
            }
            let listed = pairs.len();
            if is_dir {
                pairs = resolve_pair_conflicts(pairs, &ctrl, &notifier);
            }
            // If the user skipped any file, the source folder must stay intact.
            let complete = pairs.len() == listed;
            let dir_sz: u64 = pairs
                .iter()
                .map(|(_, _, b)| *b)
                .fold(0u64, u64::saturating_add);
            let totals = JobTotals::single(&pairs);
            let copied = copy_pairs_parallel(pairs, totals, &ctrl, &title, &notifier);
            // `complete` covers files the user skipped at a name-conflict card; `copied.skipped`
            // covers files skipped at a "File In Use" card. Either way the destination is missing
            // something, so the source must survive.
            if copied.ok && !copied.skipped && !ctrl.is_cancelled() {
                if is_dir {
                    // `dir_sz` only counts the files this job moved, so it is not the size of a
                    // folder that already existed and was merged into.
                    if !merges {
                        computed_sizes.push((target, dir_sz));
                    }
                    if complete {
                        let _ = std::fs::remove_dir_all(&s);
                    }
                } else {
                    let _ = std::fs::remove_file(&s);
                }
            }
        }
        ops::unregister(id);
        notifier.send(Msg::JobDone {
            id,
            folders: refresh,
            computed_sizes,
        });
    });
}

#[cfg(test)]
mod path_rule_tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("tx-fastio-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// A file another program holds open must not fail the whole copy: Explorer asks, and Skip
    /// leaves the rest of the job running. `share_mode(0)` denies every further open, which is
    /// what makes `CopyFileExW` return ERROR_SHARING_VIOLATION here.
    #[test]
    fn locked_file_asks_and_skip_lets_the_job_finish() {
        use std::os::windows::fs::OpenOptionsExt;

        let dir = scratch("locked");
        let src = dir.join("held.txt");
        let out = dir.join("out");
        std::fs::create_dir_all(&out).unwrap();
        std::fs::write(&src, b"keep out").unwrap();
        let _hold = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&src)
            .unwrap();

        let (tx, rx) = std::sync::mpsc::channel();
        fast_copy(vec![src.clone()], out.clone(), Notifier::new(tx));

        let deadline = Instant::now() + std::time::Duration::from_secs(25);
        let mut asked = false;
        let mut finished = false;
        while Instant::now() < deadline && !finished {
            let msg = match rx.recv_timeout(std::time::Duration::from_millis(500)) {
                Ok(m) => m,
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
            };
            match msg {
                Msg::JobLocked(l) => {
                    asked = true;
                    assert_eq!(l.file_name, "held.txt");
                    if let Some(ctrl) = ops::get(l.id) {
                        ctrl.resolve_locked(LockAction::Skip, false);
                    }
                }
                Msg::JobDone { .. } => finished = true,
                _ => {}
            }
        }
        assert!(asked, "the locked file never raised a question");
        assert!(finished, "the job never finished after Skip");
        assert!(
            !out.join("held.txt").exists(),
            "Skip must not write the file"
        );
        drop(_hold);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn moving_a_locked_file_with_skip_keeps_the_source() {
        use std::os::windows::fs::OpenOptionsExt;

        let dir = scratch("move-locked");
        let src = dir.join("precious.txt");
        let out = dir.join("out");
        std::fs::create_dir_all(&out).unwrap();
        std::fs::write(&src, b"do not lose me").unwrap();
        let _hold = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&src)
            .unwrap();

        let (tx, rx) = std::sync::mpsc::channel();
        fast_move(vec![src.clone()], out.clone(), Notifier::new(tx));

        let deadline = Instant::now() + std::time::Duration::from_secs(25);
        let mut asked = false;
        let mut finished = false;
        while Instant::now() < deadline && !finished {
            let msg = match rx.recv_timeout(std::time::Duration::from_millis(500)) {
                Ok(m) => m,
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
            };
            match msg {
                Msg::JobLocked(l) => {
                    asked = true;
                    if let Some(ctrl) = ops::get(l.id) {
                        ctrl.resolve_locked(LockAction::Skip, false);
                    }
                }
                Msg::JobDone { .. } => finished = true,
                _ => {}
            }
        }
        assert!(asked, "the locked file never raised a question");
        assert!(finished, "the job never finished after Skip");
        drop(_hold);
        // Skip means "leave this one alone". Deleting the source here would destroy the only copy,
        // because nothing was ever written to the destination.
        assert!(
            src.exists(),
            "Skip must not delete the source of a file that was never copied"
        );
        assert!(!out.join("precious.txt").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn same_or_descendant_respects_separator_boundaries() {
        assert!(is_same_or_descendant(
            Path::new(r"C:\foo"),
            Path::new(r"C:\foo")
        ));
        assert!(is_same_or_descendant(
            Path::new(r"C:\foo"),
            Path::new(r"c:\FOO\bar")
        ));
        assert!(!is_same_or_descendant(
            Path::new(r"C:\foo"),
            Path::new(r"C:\foobar")
        ));
        assert!(!is_same_or_descendant(
            Path::new(r"C:\foo\bar"),
            Path::new(r"C:\foo")
        ));
    }

    #[test]
    fn same_folder_ignores_case_and_separators() {
        assert!(same_folder(Path::new(r"C:\Foo\"), Path::new("c:/foo")));
        assert!(!same_folder(Path::new(r"C:\Foo"), Path::new(r"C:\Foo\Bar")));
    }

    /// Explorer uses two different naming schemes: pasting next to itself gives `- Copy`, while
    /// resolving a conflict with "keep both" numbers the incoming file starting at (2).
    #[test]
    fn numbered_copy_dest_starts_at_two_and_skips_taken_names() {
        let dir = scratch("numbered");
        let a = dir.join("report.txt");
        // Free name is taken as-is: the numbering only starts once there is a clash.
        assert_eq!(numbered_copy_dest(&dir, "report.txt", false), a);
        std::fs::write(&a, b"x").unwrap();
        assert_eq!(
            numbered_copy_dest(&dir, "report.txt", false),
            dir.join("report (2).txt")
        );
        std::fs::write(dir.join("report (2).txt"), b"x").unwrap();
        assert_eq!(
            numbered_copy_dest(&dir, "report.txt", false),
            dir.join("report (3).txt")
        );
        // Extension stays outside the number, and folders get no extension at all.
        std::fs::create_dir_all(dir.join("Photos")).unwrap();
        assert_eq!(
            numbered_copy_dest(&dir, "Photos", true),
            dir.join("Photos (2)")
        );
        std::fs::write(dir.join("archive.tar.gz"), b"x").unwrap();
        assert_eq!(
            numbered_copy_dest(&dir, "archive.tar.gz", false),
            dir.join("archive.tar (2).gz")
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Only names that actually exist may be treated as conflicts: the rest copy without asking.
    #[test]
    fn partition_conflicts_splits_on_existing_names() {
        let dir = scratch("partition");
        std::fs::write(dir.join("taken.txt"), b"x").unwrap();
        let pairs = vec![
            (PathBuf::from("a"), dir.join("taken.txt"), 1u64),
            (PathBuf::from("b"), dir.join("free.txt"), 2u64),
            (PathBuf::from("c"), dir.join("also-free.log"), 3u64),
        ];
        let (clean, clash) = partition_conflicts(pairs);
        assert_eq!(clash.len(), 1, "only taken.txt clashes");
        assert_eq!(clean.len(), 2);
        assert_eq!(clean[0].1, dir.join("free.txt"));
        assert_eq!(clean[1].1, dir.join("also-free.log"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Copying a folder onto a folder of the same name merges instead of creating "X - Copy",
    /// which is Explorer's default behaviour.
    #[test]
    fn merge_target_is_the_existing_folder_not_a_copy_name() {
        let dir = scratch("merge");
        let src = dir.join("src").join("Project");
        let dst_parent = dir.join("dst");
        std::fs::create_dir_all(src.join("docs")).unwrap();
        std::fs::write(src.join("readme.md"), b"new").unwrap();
        std::fs::write(src.join("docs").join("a.txt"), b"a").unwrap();
        let existing = dst_parent.join("Project");
        std::fs::create_dir_all(existing.join("src")).unwrap();
        std::fs::write(existing.join("keep.txt"), b"keep").unwrap();

        // The same relative paths collect into the existing folder.
        let mut pairs = Vec::new();
        collect_files(&src, &existing, &mut pairs);
        let dsts: Vec<PathBuf> = pairs.iter().map(|(_, d, _)| d.clone()).collect();
        assert!(dsts.contains(&existing.join("readme.md")), "{dsts:?}");
        assert!(
            !dsts.iter().any(|p| p.to_string_lossy().contains(" - Copy")),
            "merge must not rename the folder: {dsts:?}"
        );
        // Pre-existing files that are not in the source survive untouched.
        let (clean, clash) = partition_conflicts(pairs);
        assert!(
            clash.is_empty(),
            "only readme.md could clash and it is new here"
        );
        assert_eq!(clean.len(), 2);
        assert!(existing.join("keep.txt").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn unique_copy_dest_adds_copy_suffixes_in_order() {
        let dir = scratch("copyname");
        let src = Path::new(r"C:\elsewhere\a.txt");
        // No clash: the name is kept.
        assert_eq!(unique_copy_dest(&dir, src), dir.join("a.txt"));
        std::fs::write(dir.join("a.txt"), b"x").unwrap();
        assert_eq!(unique_copy_dest(&dir, src), dir.join("a - Copy.txt"));
        std::fs::write(dir.join("a - Copy.txt"), b"x").unwrap();
        assert_eq!(unique_copy_dest(&dir, src), dir.join("a - Copy (2).txt"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
