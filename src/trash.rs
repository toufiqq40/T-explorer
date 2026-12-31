//! T-explorer's own fast, self-contained Recycle Bin.
//!
//! Stores deleted items in a per-drive hidden bin folder (`.TExplorerBin` on non-system drives,
//! `%LOCALAPPDATA%\T-explorer\RecycleBin` on the system drive) so deleting even huge files or
//! folders is an instant metadata-only `rename` on the same volume with zero copying.
//! Each trashed item gets a unique id and an entry in `manifest.tsv`.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use windows::core::PCWSTR;
use windows::Win32::Storage::FileSystem::{
    SetFileAttributesW, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_HIDDEN,
    FILE_ATTRIBUTE_REPARSE_POINT, FILE_ATTRIBUTE_SYSTEM, FILE_FLAGS_AND_ATTRIBUTES,
};

use crate::fs::{entry_from_parts, Entry};
use crate::msg::{Msg, Notifier};
use crate::platform::{app_data_dir, wide};

static BIN_LOCK: Mutex<()> = Mutex::new(());
static COUNTER: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Debug)]
pub struct TrashItem {
    pub id: String,
    pub original_path: PathBuf,
    pub stored_path: PathBuf,
    pub name: String,
    pub is_dir: bool,
    pub size: u64,
    pub deleted_at: u64, // FILETIME
}

fn is_safe_trash_id(id: &str) -> bool {
    !id.is_empty()
        && !id.contains('/')
        && !id.contains('\\')
        && !id.contains(':')
        && !id.contains("..")
        && !id.contains('\0')
        && id != "."
}

fn is_protected_root(p: &Path) -> bool {
    if p.parent().is_none() || p.file_name().is_none() {
        return true;
    }
    let s = p.to_string_lossy().replace('/', "\\").to_lowercase();
    let s = s.strip_prefix("\\\\?\\").unwrap_or(&s);
    let trimmed = s.trim_end_matches('\\');
    if trimmed.len() <= 2 && trimmed.ends_with(':') {
        return true;
    }
    if let Ok(win) = std::env::var("SystemRoot") {
        if trimmed == win.trim_end_matches('\\').to_lowercase() {
            return true;
        }
    }
    false
}

fn is_reparse_point(p: &Path) -> bool {
    use std::os::windows::fs::MetadataExt;
    std::fs::symlink_metadata(p)
        .map(|m| m.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0)
        .unwrap_or(false)
}

fn now_filetime() -> u64 {
    let dur = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    // Unix epoch to Windows FILETIME epoch offset in 100ns ticks.
    const EPOCH_DIFF: u64 = 116_444_736_000_000_000;
    EPOCH_DIFF + dur.as_secs() * 10_000_000 + (dur.subsec_nanos() as u64) / 100
}

fn unique_id() -> String {
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    format!("{ts:x}-{:x}-{seq:x}", std::process::id())
}

fn system_drive_letter() -> char {
    std::env::var("SystemDrive")
        .ok()
        .and_then(|s| s.chars().next())
        .map(|c| c.to_ascii_uppercase())
        .unwrap_or('C')
}

fn drive_letter(p: &Path) -> Option<char> {
    let s = p.to_string_lossy();
    let bytes = s.as_bytes();
    if bytes.len() >= 2 && bytes[1] == b':' && bytes[0].is_ascii_alphabetic() {
        Some((bytes[0] as char).to_ascii_uppercase())
    } else {
        None
    }
}

/// Bin directory matching the volume of `path` so `rename` stays instant and same-volume.
fn bin_dir_for(path: &Path) -> PathBuf {
    let sys = system_drive_letter();
    match drive_letter(path) {
        Some(ch) if ch != sys => PathBuf::from(format!("{ch}:\\.TExplorerBin")),
        _ => app_data_dir().join("RecycleBin"),
    }
}

fn ensure_bin_dir(dir: &Path) -> std::io::Result<()> {
    if !dir.exists() {
        std::fs::create_dir_all(dir)?;
        if dir.file_name().is_some_and(|n| n == ".TExplorerBin") {
            unsafe {
                let _ = SetFileAttributesW(
                    PCWSTR(wide(dir).as_ptr()),
                    FILE_FLAGS_AND_ATTRIBUTES(FILE_ATTRIBUTE_HIDDEN.0 | FILE_ATTRIBUTE_SYSTEM.0),
                );
            }
        }
    }
    Ok(())
}

/// All candidate bin directories across mounted drives + the default app-data bin.
fn all_bin_dirs() -> Vec<PathBuf> {
    let mut dirs = vec![app_data_dir().join("RecycleBin")];
    let sys = system_drive_letter();
    let mask = unsafe { windows::Win32::Storage::FileSystem::GetLogicalDrives() };
    for i in 0..26u32 {
        if mask & (1 << i) == 0 {
            continue;
        }
        let ch = (b'A' + i as u8) as char;
        if ch == sys {
            continue;
        }
        for name in [".TExplorerBin", ".ExplorerAppBin"] {
            let p = PathBuf::from(format!("{ch}:\\{name}"));
            if p.exists() {
                dirs.push(p);
            }
        }
    }
    dirs
}

fn manifest_path(bin_dir: &Path) -> PathBuf {
    bin_dir.join("manifest.tsv")
}

fn escape_field(s: &str) -> String {
    s.replace('\\', "\\\\")
        .replace('\t', "\\t")
        .replace('\n', "\\n")
        .replace('\r', "\\r")
}

fn unescape_field(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            match chars.next() {
                Some('t') => out.push('\t'),
                Some('n') => out.push('\n'),
                Some('r') => out.push('\r'),
                Some('\\') => out.push('\\'),
                Some(o) => {
                    out.push('\\');
                    out.push(o);
                }
                None => out.push('\\'),
            }
        } else {
            out.push(c);
        }
    }
    out
}

fn read_manifest(bin_dir: &Path) -> Vec<TrashItem> {
    let mp = manifest_path(bin_dir);
    let Ok(text) = std::fs::read_to_string(&mp) else {
        return Vec::new();
    };
    let mut items = Vec::new();
    for line in text.lines() {
        let parts: Vec<&str> = line.split('\t').collect();
        if parts.len() < 6 {
            continue;
        }
        let id = unescape_field(parts[0]);
        if !is_safe_trash_id(&id) {
            continue;
        }
        let original_path = PathBuf::from(unescape_field(parts[1]));
        let name = unescape_field(parts[2]);
        let is_dir = parts[3] == "1";
        let size = parts[4].parse::<u64>().unwrap_or(0);
        let deleted_at = parts[5].parse::<u64>().unwrap_or(0);
        let stored_path = bin_dir.join(&id);
        if stored_path.exists() {
            items.push(TrashItem {
                id,
                original_path,
                stored_path,
                name,
                is_dir,
                size,
                deleted_at,
            });
        }
    }
    items
}

fn write_manifest(bin_dir: &Path, items: &[TrashItem]) -> std::io::Result<()> {
    ensure_bin_dir(bin_dir)?;
    let mut out = String::new();
    for it in items {
        out.push_str(&format!(
            "{}\t{}\t{}\t{}\t{}\t{}\n",
            escape_field(&it.id),
            escape_field(&it.original_path.to_string_lossy()),
            escape_field(&it.name),
            if it.is_dir { "1" } else { "0" },
            it.size,
            it.deleted_at
        ));
    }
    let mp = manifest_path(bin_dir);
    let tmp = mp.with_extension("tsv.tmp");
    {
        use std::io::Write;
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(out.as_bytes())?;
        f.sync_all()?;
    }
    if let Err(e) = std::fs::rename(&tmp, &mp) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    Ok(())
}

fn item_size(path: &Path, is_dir: bool) -> u64 {
    if !is_dir {
        return std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
    }
    let cancel = std::sync::atomic::AtomicBool::new(false);
    crate::fs::calc_folder_size(path, &cancel)
}

/// Puts a payload back after its manifest record could not be written: first try the original
/// path, then a `name (restored)` sibling of it. Only if both fail does the item stay behind in
/// the bin, which means the whole destination volume is unwritable anyway.
fn undo_trash_move(stored: &Path, original: &Path) {
    // `std::fs::rename` maps to MoveFileExW with MOVEFILE_REPLACE_EXISTING on Windows, so it
    // silently deletes an existing file at the destination. Only an empty slot may be used.
    if std::fs::symlink_metadata(original).is_err() && std::fs::rename(stored, original).is_ok() {
        return;
    }
    let Some(parent) = original.parent() else {
        return;
    };
    if std::fs::create_dir_all(parent).is_err() {
        return;
    }
    let name = original
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "item".into());
    let (stem, ext) = match name.rfind('.') {
        Some(i) if i > 0 => (&name[..i], &name[i..]),
        _ => (name.as_str(), ""),
    };
    for n in 0u32..100_000 {
        let cand = if n == 0 {
            parent.join(format!("{stem} (restored){ext}"))
        } else {
            parent.join(format!("{stem} (restored {n}){ext}"))
        };
        if std::fs::symlink_metadata(&cand).is_err() && std::fs::rename(stored, &cand).is_ok() {
            return;
        }
    }
}

/// Moves `paths` into T-explorer's own Recycle Bin (instant same-volume rename).
pub fn move_to_trash(paths: Vec<PathBuf>, notifier: Notifier) {
    std::thread::spawn(move || {
        let mut refresh_dirs = Vec::new();
        {
            let _g = BIN_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            for p in paths {
                if !p.exists() || is_protected_root(&p) {
                    continue;
                }
                if let Some(parent) = p.parent() {
                    refresh_dirs.push(parent.to_path_buf());
                }
                let bin = bin_dir_for(&p);
                if ensure_bin_dir(&bin).is_err() {
                    continue;
                }
                let is_dir = p.is_dir();
                let name = p
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| "item".into());
                let size = item_size(&p, is_dir);
                let id = unique_id();
                let dest = bin.join(&id);
                if std::fs::rename(&p, &dest).is_err() {
                    // Refuse cross-volume copy+delete on a directory reparse point/junction.
                    if is_dir && is_reparse_point(&p) {
                        continue;
                    }
                    // Fallback copy + delete if somehow cross-volume.
                    if is_dir {
                        if copy_dir_all(&p, &dest).is_ok() {
                            let _ = std::fs::remove_dir_all(&p);
                        } else {
                            let _ = std::fs::remove_dir_all(&dest);
                            continue;
                        }
                    } else if std::fs::copy(&p, &dest).is_ok() {
                        let _ = std::fs::remove_file(&p);
                    } else {
                        let _ = std::fs::remove_file(&dest);
                        continue;
                    }
                }
                let mut manifest = read_manifest(&bin);
                manifest.push(TrashItem {
                    id,
                    original_path: p.clone(),
                    stored_path: dest.clone(),
                    name,
                    is_dir,
                    size,
                    deleted_at: now_filetime(),
                });
                // Without a record nothing lists the payload again (`read_manifest` also hides
                // rows whose file is missing), so an unwritable manifest must undo the move
                // instead of parking the user's file in a hidden folder forever.
                if write_manifest(&bin, &manifest).is_err() {
                    undo_trash_move(&dest, &p);
                    continue;
                }
            }
        }
        notifier.send(Msg::OpDone {
            folders: refresh_dirs,
        });
        notifier.send(Msg::TrashChanged);
    });
}

fn copy_dir_all(src: &Path, dst: &Path) -> std::io::Result<()> {
    use std::os::windows::fs::MetadataExt;
    std::fs::create_dir_all(dst)?;
    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        let path = entry.path();
        let meta = std::fs::symlink_metadata(&path)?;
        if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0 {
            // Failing keeps the item in the bin. Skipping would delete the link with the folder.
            return Err(std::io::Error::other(
                "the folder contains a link that cannot be restored",
            ));
        }
        if meta.is_dir() {
            copy_dir_all(&path, &dst.join(entry.file_name()))?;
        } else {
            std::fs::copy(&path, dst.join(entry.file_name()))?;
        }
    }
    Ok(())
}

/// Lists all items currently inside T-explorer's Recycle Bin across all drives.
pub fn list_trash() -> Vec<TrashItem> {
    // No lock here: manifests are replaced atomically (tmp + rename), so a reader always sees a
    // whole file. Taking BIN_LOCK would stall the UI behind long restore/delete copies.
    let mut out = Vec::new();
    for dir in all_bin_dirs() {
        out.extend(read_manifest(&dir));
    }
    out.sort_by_key(|it| std::cmp::Reverse(it.deleted_at));
    out
}

/// Converts trashed items into UI `Entry` rows (storing `stored_path` in `entry.path`).
pub fn list_trash_entries() -> Vec<Entry> {
    list_trash()
        .into_iter()
        .map(|it| {
            let attrs = if it.is_dir {
                FILE_ATTRIBUTE_DIRECTORY.0
            } else {
                0
            };
            let mut e = entry_from_parts(it.stored_path, it.name, attrs, it.size, it.deleted_at);
            e.size = it.size;
            e.size_known = true;
            e
        })
        .collect()
}

/// Original path lookup for displaying inside the Recycle Bin Folder column.
pub fn original_folder_map() -> std::collections::HashMap<PathBuf, String> {
    list_trash()
        .into_iter()
        .map(|it| {
            let parent = it
                .original_path
                .parent()
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_default();
            (it.stored_path, parent)
        })
        .collect()
}

/// Restores selected items (identified by their `stored_path`) back to their original locations.
pub fn restore_items(stored_paths: Vec<PathBuf>, notifier: Notifier) {
    std::thread::spawn(move || {
        let mut refresh_dirs = Vec::new();
        {
            let _g = BIN_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            for bin in all_bin_dirs() {
                let mut manifest = read_manifest(&bin);
                let mut changed = false;
                manifest.retain(|it| {
                    if !stored_paths.contains(&it.stored_path) {
                        return true;
                    }
                    let mut target = it.original_path.clone();
                    if is_protected_root(&target) {
                        return true;
                    }
                    if let Some(parent) = target.parent() {
                        if std::fs::create_dir_all(parent).is_err() {
                            return true;
                        }
                        refresh_dirs.push(parent.to_path_buf());
                    }
                    // Avoid overwriting an existing file at original location.
                    if target.exists() {
                        let parent = target.parent().unwrap_or_else(|| Path::new("."));
                        let stem = target
                            .file_stem()
                            .map(|s| s.to_string_lossy().into_owned())
                            .unwrap_or_else(|| "restored".into());
                        let ext = target
                            .extension()
                            .map(|s| format!(".{}", s.to_string_lossy()))
                            .unwrap_or_default();
                        let mut found = None;
                        for n in 2u32..100_000 {
                            let cand = parent.join(format!("{stem} (restored {n}){ext}"));
                            if !cand.exists() {
                                found = Some(cand);
                                break;
                            }
                        }
                        let Some(cand) = found else {
                            return true;
                        };
                        target = cand;
                    }
                    let ok = if std::fs::rename(&it.stored_path, &target).is_ok() {
                        true
                    } else if it.is_dir {
                        !is_reparse_point(&it.stored_path)
                            && copy_then_remove_dir(&it.stored_path, &target)
                    } else {
                        copy_then_remove_file(&it.stored_path, &target)
                    };
                    if ok {
                        changed = true;
                        false
                    } else {
                        true
                    }
                });
                if changed {
                    let _ = write_manifest(&bin, &manifest);
                }
            }
        }
        notifier.send(Msg::OpDone {
            folders: refresh_dirs,
        });
        notifier.send(Msg::TrashChanged);
    });
}

/// Removes a stored payload. Returns true when it is gone afterwards (removed, or already
/// missing), so the caller can drop its manifest record.
fn remove_stored(p: &Path, is_dir: bool) -> bool {
    let r = if is_dir {
        std::fs::remove_dir_all(p)
    } else {
        std::fs::remove_file(p)
    };
    r.is_ok() || !p.exists()
}

/// Copies a stored folder back out and removes the bin copy. `target` is always a path that did
/// not exist before the restore, so on failure the partial copy is ours to remove.
fn copy_then_remove_dir(stored: &Path, target: &Path) -> bool {
    match copy_dir_all(stored, target) {
        Ok(()) => {
            let _ = std::fs::remove_dir_all(stored);
            true
        }
        Err(_) => {
            let _ = std::fs::remove_dir_all(target);
            false
        }
    }
}

/// File version of [`copy_then_remove_dir`]: a failed copy must not leave a truncated file behind.
fn copy_then_remove_file(stored: &Path, target: &Path) -> bool {
    match std::fs::copy(stored, target) {
        Ok(_) => {
            let _ = std::fs::remove_file(stored);
            true
        }
        Err(_) => {
            let _ = std::fs::remove_file(target);
            false
        }
    }
}

/// Permanently deletes specific items from the Recycle Bin.
pub fn delete_from_trash(stored_paths: Vec<PathBuf>, notifier: Notifier) {
    std::thread::spawn(move || {
        {
            let _g = BIN_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            for bin in all_bin_dirs() {
                let mut manifest = read_manifest(&bin);
                let mut changed = false;
                manifest.retain(|it| {
                    if !stored_paths.contains(&it.stored_path) {
                        return true;
                    }
                    // Keep the record when the file could not be removed, otherwise the
                    // payload becomes an invisible orphan that no listing will ever show.
                    if !remove_stored(&it.stored_path, it.is_dir) {
                        return true;
                    }
                    changed = true;
                    false
                });
                if changed {
                    let _ = write_manifest(&bin, &manifest);
                }
            }
        }
        notifier.send(Msg::TrashChanged);
    });
}

/// Empties T-explorer's Recycle Bin across all drives permanently.
pub fn empty_trash(notifier: Notifier) {
    std::thread::spawn(move || {
        {
            let _g = BIN_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            for bin in all_bin_dirs() {
                // Only forget entries whose payload is really gone; failures stay listed.
                let keep: Vec<TrashItem> = read_manifest(&bin)
                    .into_iter()
                    .filter(|it| !remove_stored(&it.stored_path, it.is_dir))
                    .collect();
                let _ = write_manifest(&bin, &keep);
            }
        }
        notifier.send(Msg::TrashChanged);
    });
}

#[cfg(test)]
mod restore_tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("tx-trash-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn folder_restore_copies_and_removes_the_bin_copy() {
        let root = scratch("ok-dir");
        let stored = root.join("stored");
        std::fs::create_dir_all(stored.join("sub")).unwrap();
        std::fs::write(stored.join("sub").join("a.txt"), b"hello").unwrap();
        let target = root.join("restored");
        assert!(copy_then_remove_dir(&stored, &target));
        assert_eq!(
            std::fs::read(target.join("sub").join("a.txt")).unwrap(),
            b"hello"
        );
        assert!(!stored.exists(), "bin copy should be gone");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn failed_file_restore_leaves_no_partial_target() {
        let root = scratch("fail-file");
        let missing_src = root.join("never-existed.bin");
        let target = root.join("target.bin");
        // Copy fails (source missing); nothing may be left at the target.
        assert!(!copy_then_remove_file(&missing_src, &target));
        assert!(!target.exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn undo_trash_move_returns_the_payload_to_its_original_path() {
        let root = scratch("undo");
        let bin = root.join("bin");
        let orig = root.join("orig");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::create_dir_all(&orig).unwrap();
        let stored = bin.join("1f2e3d-1337-1");
        let target = orig.join("report.txt");
        std::fs::write(&stored, b"payload").unwrap();
        undo_trash_move(&stored, &target);
        assert!(!stored.exists(), "bin copy must be gone");
        assert_eq!(std::fs::read(&target).unwrap(), b"payload");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn undo_trash_move_picks_a_free_name_when_the_original_is_taken() {
        let root = scratch("undo-taken");
        let bin = root.join("bin");
        let orig = root.join("orig");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::create_dir_all(&orig).unwrap();
        let stored = bin.join("1f2e3d-1337-2");
        let target = orig.join("notes.md");
        std::fs::write(&stored, b"newer").unwrap();
        // Something else already owns the original name; the payload must not be overwritten.
        std::fs::write(&target, b"different").unwrap();
        undo_trash_move(&stored, &target);
        assert!(!stored.exists(), "bin copy must be gone");
        assert_eq!(std::fs::read(&target).unwrap(), b"different");
        let restored = orig.join("notes (restored).md");
        assert!(
            restored.exists(),
            "payload was not restored under a free name"
        );
        assert_eq!(std::fs::read(&restored).unwrap(), b"newer");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn missing_payload_counts_as_removed() {
        let root = scratch("missing");
        assert!(remove_stored(&root.join("gone.txt"), false));
        let _ = std::fs::remove_dir_all(&root);
    }
}
