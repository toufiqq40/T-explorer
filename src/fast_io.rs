//! High-speed multithreaded Copy / Move engine with live progress, speed,
//! Pause / Resume / Cancel, and Replace / Skip / Keep-both conflict prompts.
//!
//! * Same-volume **Move**: instant metadata-only `std::fs::rename` (0 ms even for 50 GB folders).
//! * **Copy** / cross-volume **Move**: scans trees with `FindFirstFileExW(LARGE_FETCH)` and copies
//!   files in parallel across a bounded worker pool (2–8 threads) using Win32 `CopyFileExW`
//!   with a live `LPPROGRESS_ROUTINE` callback.

use std::ffi::c_void;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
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
use crate::ops::{self, ConflictChoice, JobConflict, JobControl, JobKind, JobProgress};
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

/// Applies the conflict rules to files that a folder merge would overwrite: asks once per file
/// (or uses the remembered choice). Skipped files are dropped from the list.
fn resolve_pair_conflicts(
    pairs: Vec<(PathBuf, PathBuf, u64)>,
    ctrl: &Arc<JobControl>,
    notifier: &Notifier,
) -> Vec<(PathBuf, PathBuf, u64)> {
    let mut out = Vec::with_capacity(pairs.len());
    for (src, dst, sz) in pairs {
        if ctrl.is_cancelled() {
            break;
        }
        if !dst.exists() {
            out.push((src, dst, sz));
            continue;
        }
        if let Some(target) = resolve_dest_conflict(&src, dst, false, ctrl, notifier) {
            out.push((src, target, sz));
        }
    }
    out
}

struct ProgressCtx {
    ctrl: Arc<JobControl>,
    done_bytes: Arc<AtomicU64>,
    last_reported: u64,
    total_bytes: u64,
    done_files: Arc<AtomicUsize>,
    total_files: usize,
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
                done_files: ctx.done_files.load(Ordering::Relaxed),
                total_files: ctx.total_files,
                done_bytes: done,
                total_bytes: ctx.total_bytes,
                speed_bps: speed,
                paused: ctx.ctrl.is_paused(),
                indeterminate: ctx.total_bytes == 0,
            }));
        }
    }
    COPYPROGRESSROUTINE_PROGRESS(0) // PROGRESS_CONTINUE
}

struct CopyBatchCtx<'a> {
    ctrl: &'a Arc<JobControl>,
    done_bytes: &'a Arc<AtomicU64>,
    done_files: &'a Arc<AtomicUsize>,
    total_files: usize,
    total_bytes: u64,
    title: &'a str,
    started: Instant,
    notifier: &'a Notifier,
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
        ctrl: batch.ctrl.clone(),
        done_bytes: batch.done_bytes.clone(),
        last_reported: 0,
        total_bytes: batch.total_bytes,
        done_files: batch.done_files.clone(),
        total_files: batch.total_files,
        title: batch.title.to_string(),
        file_name,
        started: batch.started,
        last_emit: Mutex::new(Instant::now()),
        notifier: batch.notifier.clone(),
    };
    let ws = long_path(src);
    let wd = long_path(dst);
    let mut cancel_flag = BOOL(0);
    let ok = unsafe {
        CopyFileExW(
            PCWSTR(ws.as_ptr()),
            PCWSTR(wd.as_ptr()),
            Some(copy_progress_cb),
            Some(&mut ctx as *mut _ as *const c_void),
            Some(&mut cancel_flag),
            COPYFILE_FLAGS(0),
        )
        .is_ok()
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
            done_files: df,
            total_files: batch.total_files,
            done_bytes: db,
            total_bytes: batch.total_bytes,
            speed_bps: speed,
            paused: batch.ctrl.is_paused(),
            indeterminate: batch.total_bytes == 0,
        }));
    }
    ok
}

fn resolve_dest_conflict(
    src: &Path,
    dst: PathBuf,
    same_folder_paste: bool,
    ctrl: &Arc<JobControl>,
    notifier: &Notifier,
) -> Option<PathBuf> {
    if !dst.exists() {
        return Some(dst);
    }
    if same_folder_paste {
        return dst.parent().map(|p| unique_copy_dest(p, src));
    }
    let choice = match ctrl.remembered_conflict() {
        Some(c) => c,
        None => {
            let file_name = dst
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            let src_size = std::fs::metadata(src).map(|m| m.len()).unwrap_or(0);
            let dst_size = std::fs::metadata(&dst).map(|m| m.len()).unwrap_or(0);
            notifier.send(Msg::JobConflict(JobConflict {
                id: ctrl.id,
                file_name,
                src_size,
                dst_size,
            }));
            ctrl.wait_conflict()?
        }
    };
    match choice {
        ConflictChoice::Replace => Some(dst),
        ConflictChoice::Skip => None,
        ConflictChoice::KeepBoth => dst.parent().map(|p| unique_copy_dest(p, src)),
    }
}

#[allow(clippy::too_many_arguments)]
fn copy_pairs_parallel(
    pairs: Vec<(PathBuf, PathBuf, u64)>,
    ctrl: &Arc<JobControl>,
    title: &str,
    notifier: &Notifier,
) -> bool {
    if pairs.is_empty() {
        return true;
    }
    let total_files = pairs.len();
    let total_bytes: u64 = pairs
        .iter()
        .map(|(_, _, sz)| *sz)
        .fold(0u64, u64::saturating_add);
    let done_bytes = Arc::new(AtomicU64::new(0));
    let done_files = Arc::new(AtomicUsize::new(0));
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
        done_files: 0,
        total_files,
        done_bytes: 0,
        total_bytes,
        speed_bps: 0,
        paused: false,
        indeterminate: total_bytes == 0,
    }));

    let batch = CopyBatchCtx {
        ctrl,
        done_bytes: &done_bytes,
        done_files: &done_files,
        total_files,
        total_bytes,
        title,
        started,
        notifier,
    };

    if pairs.len() <= 2 {
        return pairs.iter().all(|(s, d, _)| copy_one_win32(s, d, &batch));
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
    ok.load(Ordering::Relaxed)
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
            let same_dir = s.parent().is_some_and(|p| same_folder(p, &dst_dir));
            let name = s
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| "item".into());
            let raw_target = dst_dir.join(&name);
            let target = if s.is_dir() {
                if same_dir || raw_target.exists() {
                    unique_copy_dest(&dst_dir, s)
                } else {
                    raw_target
                }
            } else {
                match resolve_dest_conflict(s, raw_target, same_dir, &ctrl, &notifier) {
                    Some(t) => t,
                    None => continue,
                }
            };
            if s.is_dir() {
                if is_same_or_descendant(s, &dst_dir) || is_reparse_point(s) {
                    continue;
                }
                let before = pairs.len();
                collect_files(s, &target, &mut pairs);
                let fresh = pairs.split_off(before);
                pairs.extend(resolve_pair_conflicts(fresh, &ctrl, &notifier));
                let sz: u64 = pairs[before..]
                    .iter()
                    .map(|(_, _, b)| *b)
                    .fold(0u64, u64::saturating_add);
                created_dirs.push((target, sz));
            } else {
                let sz = std::fs::metadata(s).map(|m| m.len()).unwrap_or(0);
                pairs.push((s.clone(), target, sz));
            }
        }
        if !ctrl.is_cancelled() && !pairs.is_empty() {
            let _ = copy_pairs_parallel(pairs, &ctrl, &title, &notifier);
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
            let target = match resolve_dest_conflict(&s, raw_target, false, &ctrl, &notifier) {
                Some(t) => t,
                None => continue,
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
            if copy_pairs_parallel(pairs, &ctrl, &title, &notifier) && !ctrl.is_cancelled() {
                if is_dir {
                    computed_sizes.push((target, dir_sz));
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
