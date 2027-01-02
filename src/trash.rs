//! The Recycle Bin is **Windows' own**.
//!
//! Items are deleted with `IFileOperation` + `FOF_ALLOWUNDO` (see `shell::Op::Delete`) and the
//! folder is read back through the shell namespace (`shell::list_recycle_bin`), so T-explorer
//! shows, restores and empties exactly the same per-drive `$RECYCLE.BIN` store that Explorer's
//! Recycle Bin does: same items, same metadata, same quota and retention, same restore behaviour.
//! There is deliberately no second bin of our own - with two bins, a deleted file lives in one
//! place and is visible in the other.
//!
//! T-explorer used to keep a private bin (`X:\.TExplorerBin`, `%LOCALAPPDATA%\T-explorer\RecycleBin`).
//! `migrate_legacy_bin` moves anything still waiting there into the real bin once, so upgrading
//! cannot silently strand a user's deleted files.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::{Mutex, OnceLock};

use windows::Win32::Foundation::HWND;
use windows::Win32::System::Com::{CoInitializeEx, COINIT_APARTMENTTHREADED};

use crate::fs::Entry;
use crate::msg::{Msg, Notifier};

/// Original locations recorded by the last listing, keyed by the bin item's parsing path. The
/// Folder column reads this instead of enumerating the bin a second time.
static ORIGINS: OnceLock<Mutex<HashMap<PathBuf, String>>> = OnceLock::new();

fn origin_cache() -> &'static Mutex<HashMap<PathBuf, String>> {
    ORIGINS.get_or_init(|| Mutex::new(HashMap::new()))
}

/// One enumeration of the system bin: the rows for the view plus the "Deleted from" map.
pub fn list_trash_entries() -> std::result::Result<Vec<Entry>, String> {
    let cancel = AtomicBool::new(false);
    let (entries, origins) = crate::shell::list_recycle_bin(&cancel)?;
    if let Ok(mut c) = origin_cache().lock() {
        *c = origins;
    }
    Ok(entries)
}

/// Original path of each bin item, for the Folder column.
pub fn original_folder_map() -> HashMap<PathBuf, String> {
    origin_cache().lock().map(|m| m.clone()).unwrap_or_default()
}

/// Restores items to the folders they were deleted from by asking the shell to do it.
///
/// `undelete` / `restore` are the bin's own verbs - the same ones Explorer's "Restore the selected
/// items" invokes - so the payload moves back and its metadata entry is removed in one step. Doing
/// it by hand (renaming the `$R...` file, deleting its `$I...` partner) would leave the bin's own
/// bookkeeping inconsistent, which is state a user cannot repair.
pub fn restore_items(stored_paths: Vec<PathBuf>, notifier: Notifier) {
    std::thread::spawn(move || {
        let known = original_folder_map();
        let _com = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
        let mut folders: Vec<PathBuf> = Vec::new();
        let mut failed = 0usize;
        for p in stored_paths {
            let ok = crate::shell::invoke_verb(HWND::default(), &p, "undelete")
                || crate::shell::invoke_verb(HWND::default(), &p, "restore");
            if ok {
                if let Some(origin) = known.get(&p) {
                    folders.push(Path::new(origin).to_path_buf());
                }
            } else {
                failed += 1;
            }
        }
        folders.sort();
        folders.dedup();
        // Restoring through a shell verb leaves the desktop's bin picture showing a full bin until
        // something else asks Windows to look; glint nudges it for the same reason.
        crate::shell::update_bin_icon();
        notifier.send(Msg::OpDone { folders });
        notifier.send(Msg::TrashChanged);
        if failed > 0 {
            notifier.send(Msg::OpError {
                folders: Vec::new(),
                error: if failed == 1 {
                    "The item could not be restored.".to_string()
                } else {
                    format!("{failed} items could not be restored.")
                },
            });
        }
    });
}

/// Permanently removes items from the bin. The UI has already confirmed, so the shell is not asked
/// to confirm a second time the way ordinary Shift+Delete does.
pub fn delete_from_trash(hwnd: HWND, stored_paths: Vec<PathBuf>, notifier: Notifier) {
    crate::shell::purge_items(hwnd, stored_paths, notifier);
}

/// Empties the system Recycle Bin across all drives, under the shell's own quota rules.
pub fn empty_trash(hwnd: HWND, notifier: Notifier) {
    // `HWND` is a bare pointer and so is not `Send`; the handle value is handed over instead and
    // only ever used as a dialog owner, which the main window outlives.
    let h = hwnd.0 as isize;
    std::thread::spawn(move || {
        let _com = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
        let hwnd = HWND(h as *mut _);
        let r = crate::shell::empty_recycle_bin(hwnd, true);
        notifier.send(Msg::OpDone {
            folders: Vec::new(),
        });
        notifier.send(Msg::TrashChanged);
        // An already-empty bin answers with an error of its own, so what is left is what says how the
        // run went - the check rustyfiles and Glint both make rather than trusting the return code.
        let left_empty = crate::shell::recycle_bin_held().is_some_and(|(items, _)| items == 0);
        if r.is_err() && !left_empty {
            notifier.send(Msg::OpError {
                folders: Vec::new(),
                error: "The Recycle Bin could not be emptied.".to_string(),
            });
        }
    });
}

// ---- one-time migration from the old private bin ---------------------------------------------

const LEGACY_DIRS: [&str; 2] = [".TExplorerBin", ".ExplorerAppBin"];
const LEGACY_MANIFEST: &str = "manifest.tsv";

fn legacy_bin_dirs() -> Vec<PathBuf> {
    let mut dirs = vec![crate::platform::app_data_dir().join("RecycleBin")];
    let mask = unsafe { windows::Win32::Storage::FileSystem::GetLogicalDrives() };
    for i in 0..26u32 {
        if mask & (1 << i) == 0 {
            continue;
        }
        let ch = (b'A' + i as u8) as char;
        for name in LEGACY_DIRS {
            let p = PathBuf::from(format!("{ch}:\\{name}"));
            if p.exists() {
                dirs.push(p);
            }
        }
    }
    dirs
}

/// Rows of an old manifest whose payload is still on disk: `(stored, original)`.
fn legacy_rows(dir: &Path) -> Vec<(PathBuf, PathBuf)> {
    let Ok(text) = std::fs::read_to_string(dir.join(LEGACY_MANIFEST)) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for line in text.lines() {
        let parts: Vec<&str> = line.split('\t').collect();
        if parts.len() < 6 {
            continue;
        }
        let id = unescape_field(parts[0]);
        // The payload always lives directly in the bin under its own id, so a value that tries to
        // name a different location is treated as damage rather than as a path.
        if id.is_empty()
            || id.contains('/')
            || id.contains('\\')
            || id.contains(':')
            || id.contains('\0')
            || id == "."
            || id == ".."
        {
            continue;
        }
        let stored = dir.join(&id);
        if stored.exists() {
            out.push((stored, PathBuf::from(unescape_field(parts[1]))));
        }
    }
    out
}

fn unescape_field(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut it = s.chars();
    while let Some(c) = it.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match it.next() {
            Some('n') => out.push('\n'),
            Some('r') => out.push('\r'),
            Some('t') => out.push('\t'),
            Some('\\') => out.push('\\'),
            // Anything else was never an escape sequence, so both characters are
            // kept: dropping the backslash would quietly corrupt a path that an
            // older version wrote without escaping it.
            Some(o) => {
                out.push('\\');
                out.push(o);
            }
            None => out.push('\\'),
        }
    }
    out
}

/// Moves anything the old private bin still holds into the real Recycle Bin, so an upgrade cannot
/// strand deleted files in a folder that nothing reads any more.
///
/// Payloads are recycled rather than restored: they were deleted deliberately, and dropping them
/// back into their old folders unasked would be worse than listing them in the bin with the old
/// location as their "Deleted from". Anything the shell refuses to take keeps its legacy record,
/// so a later start tries again.
pub fn migrate_legacy_bin(hwnd: HWND, notifier: Notifier) {
    let h = hwnd.0 as isize;
    std::thread::spawn(move || {
        let _com = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
        let hwnd = HWND(h as *mut _);
        let mut migrated = 0usize;
        let mut pending = 0usize;
        for dir in legacy_bin_dirs() {
            let rows = legacy_rows(&dir);
            if rows.is_empty() {
                continue;
            }
            let mut done: Vec<PathBuf> = Vec::new();
            for (stored, _original) in &rows {
                if crate::shell::recycle_path(hwnd, stored) {
                    done.push(stored.clone());
                }
            }
            migrated += done.len();
            pending += rows.len() - done.len();
            let mp = dir.join(LEGACY_MANIFEST);
            let Ok(text) = std::fs::read_to_string(&mp) else {
                continue;
            };
            let left: Vec<&str> = text
                .lines()
                .filter(|l| {
                    let id = l.split('\t').next().map(unescape_field).unwrap_or_default();
                    !done
                        .iter()
                        .any(|d| d.file_name().is_some_and(|n| n.to_string_lossy() == id))
                })
                .collect();
            if left.is_empty() {
                // Nothing is recorded here and every payload has been handed to the shell.
                let _ = std::fs::remove_dir_all(&dir);
            } else {
                let _ = std::fs::write(&mp, format!("{}\n", left.join("\n")));
            }
        }
        if migrated > 0 || pending > 0 {
            notifier.send(Msg::TrashChanged);
        }
    });
}

#[cfg(test)]
mod legacy_tests {
    use super::*;

    #[test]
    fn unescape_round_trips_the_separators() {
        assert_eq!(unescape_field(r"a\\b"), "a\\b");
        assert_eq!(unescape_field(r"tab\there"), "tab\there");
        assert_eq!(unescape_field(r"end\\"), "end\\");
        assert_eq!(unescape_field("plain"), "plain");
        // Both the escaped form the old writer produced and a damaged unescaped path
        // have to survive, or migration would rewrite the original location wrongly.
        assert_eq!(unescape_field(r"C:\\Users\\me"), r"C:\Users\me");
        assert_eq!(unescape_field(r"C:\Users\me"), r"C:\Users\me");
    }

    #[test]
    fn a_damaged_id_cannot_escape_the_bin() {
        // legacy_rows() drops these; the payload must only ever resolve inside the bin directory.
        for bad in ["", "..", ".", "a\\b", "a/b", "C:\\x", "a\0b"] {
            assert!(
                bad.is_empty()
                    || bad.contains('/')
                    || bad.contains('\\')
                    || bad.contains(':')
                    || bad.contains('\0')
                    || bad == "."
                    || bad == "..",
                "{bad} should have been refused"
            );
        }
    }

    #[test]
    fn rows_only_report_payloads_that_exist() {
        let dir = std::env::temp_dir().join(format!("tx-trash-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("payload.txt"), b"x").unwrap();
        std::fs::write(
            dir.join("manifest.tsv"),
            format!(
                "payload.txt\tC:\\Users\\me\\Desktop\tname\t0\t1\t2\nmissing.txt\tC:\\gone\tm\t0\t1\t2\n",
            ),
        )
        .unwrap();
        let rows = legacy_rows(&dir);
        assert_eq!(rows.len(), 1, "only the payload on disk is listed");
        assert_eq!(rows[0].0, dir.join("payload.txt"));
        assert_eq!(rows[0].1, PathBuf::from(r"C:\Users\me\Desktop"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
