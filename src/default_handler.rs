//! Safe per-user "Set as Default File Explorer" handler strictly under
//! `HKEY_CURRENT_USER` (no admin elevation required, never touches `Winlogon\Shell`,
//! `HKLM`, `explorer.exe` desktop/taskbar, or global DLL injection).
//!
//! Also parses Windows Explorer command-line flags (`/select,"<file>"`, file paths,
//! folder paths, and `--background` / `--new-window`) consistently for both startup
//! and single-instance `WM_COPYDATA` handoff.

use std::path::PathBuf;

use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::ERROR_SUCCESS;
use windows::Win32::System::Registry::{
    RegCloseKey, RegCreateKeyExW, RegDeleteKeyExW, RegDeleteTreeW, RegDeleteValueW, RegGetValueW,
    RegOpenKeyExW, RegSetValueExW, HKEY, HKEY_CURRENT_USER, KEY_SET_VALUE, KEY_WOW64_64KEY,
    REG_OPTION_NON_VOLATILE, REG_SZ, RRF_RT_REG_SZ,
};

use crate::platform::{from_wide, wide};

const KEY_FOLDER_OPEN: PCWSTR = w!(r"SOFTWARE\Classes\Folder\shell\open\command");
const KEY_FOLDER_EXPLORE: PCWSTR = w!(r"SOFTWARE\Classes\Folder\shell\explore\command");
const KEY_DIRECTORY_OPEN: PCWSTR = w!(r"SOFTWARE\Classes\Directory\shell\open\command");
const KEY_DIRECTORY_EXPLORE: PCWSTR = w!(r"SOFTWARE\Classes\Directory\shell\explore\command");
const KEY_DRIVE_OPEN: PCWSTR = w!(r"SOFTWARE\Classes\Drive\shell\open\command");
const KEY_WINE: PCWSTR = w!(
    r"SOFTWARE\Classes\CLSID\{52205fd8-5dfb-447d-801a-d0b52f2e83e1}\shell\opennewwindow\command"
);
const KEY_WINE_ROOT: PCWSTR = w!(r"SOFTWARE\Classes\CLSID\{52205fd8-5dfb-447d-801a-d0b52f2e83e1}");
const KEY_WINE_SHELL: PCWSTR =
    w!(r"SOFTWARE\Classes\CLSID\{52205fd8-5dfb-447d-801a-d0b52f2e83e1}\shell");
const KEY_WINE_PARENT: PCWSTR =
    w!(r"SOFTWARE\Classes\CLSID\{52205fd8-5dfb-447d-801a-d0b52f2e83e1}\shell\opennewwindow");
const KEY_APP_PATHS: PCWSTR =
    w!(r"SOFTWARE\Microsoft\Windows\CurrentVersion\App Paths\T-explorer.exe");
const KEY_REGISTERED_APPS: PCWSTR = w!(r"SOFTWARE\RegisteredApplications");
const REG_APP_NAME: PCWSTR = w!("T-explorer");
const KEY_CAPABILITIES: PCWSTR = w!(r"SOFTWARE\T-explorer\Capabilities");
const KEY_CAPABILITIES_ROOT: PCWSTR = w!(r"SOFTWARE\T-explorer");
const KEY_BACKUP: PCWSTR = w!(r"SOFTWARE\T-explorer\Backup");
/// Glint's menu entries (its `docs/explorer-integration.md` table): its own verb on folders, on the
/// empty space inside a folder, and on drives - label, `Icon`, and a `command` of `"<exe>" "%V"`.
/// They are separate from the default-handler override below because that one replaces Explorer's own
/// `open`/`explore` commands, which leaves no way to open a folder in T-explorer *without* making it
/// the default, and no entry a user can see.
const VERB_KEYS: [(&str, &str); 3] = [
    (
        r"SOFTWARE\Classes\Directory\shell\T-explorer",
        r"SOFTWARE\Classes\Directory\shell\T-explorer\command",
    ),
    (
        r"SOFTWARE\Classes\Directory\Background\shell\T-explorer",
        r"SOFTWARE\Classes\Directory\Background\shell\T-explorer\command",
    ),
    (
        r"SOFTWARE\Classes\Drive\shell\T-explorer",
        r"SOFTWARE\Classes\Drive\shell\T-explorer\command",
    ),
];
/// The label the entry shows, in the same shape as glint's "Open in Glint".
const VERB_LABEL: &str = "Open in T-explorer";
const KEY_RUN: PCWSTR = w!(r"SOFTWARE\Microsoft\Windows\CurrentVersion\Run");
const RUN_VALUE: PCWSTR = w!("T-explorer");

/// `(subkey, backup_prefix, is_wine_root)` for the HKCU default-explorer override keys.
const DEFAULT_KEYS: [(PCWSTR, &str, bool); 6] = [
    (KEY_FOLDER_OPEN, "FolderOpen", false),
    (KEY_FOLDER_EXPLORE, "FolderExplore", false),
    (KEY_DIRECTORY_OPEN, "DirectoryOpen", false),
    (KEY_DIRECTORY_EXPLORE, "DirectoryExplore", false),
    (KEY_DRIVE_OPEN, "DriveOpen", false),
    (KEY_WINE, "WinE", true),
];

/// Parsed launch intent from command line or single-instance IPC.
#[derive(Clone, Debug, Default)]
pub struct LaunchIntent {
    pub background: bool,
    pub new_window: bool,
    /// Folder to open (or parent folder when `select_file` is set).
    pub folder: Option<PathBuf>,
    /// File name to scroll to and highlight/select inside `folder`.
    pub select_file: Option<String>,
    /// Raw payload string suitable for forwarding via `WM_COPYDATA`.
    pub raw_target: String,
}

/// Parses a single target string that may be a folder path, a file path, or `/select,"<path>"`.
pub fn parse_target_str(raw: &str) -> (Option<PathBuf>, Option<String>) {
    let s = raw.trim();
    if s.is_empty() {
        return (None, None);
    }
    let (force_select, cleaned) = if let Some(rest) = s
        .strip_prefix("/select,")
        .or_else(|| s.strip_prefix("/SELECT,"))
        .or_else(|| s.strip_prefix("/Select,"))
    {
        (true, rest.trim().trim_matches('"').trim())
    } else if let Some(rest) = s
        .strip_prefix("/e,")
        .or_else(|| s.strip_prefix("/E,"))
        .or_else(|| s.strip_prefix("/root,"))
        .or_else(|| s.strip_prefix("/ROOT,"))
    {
        (false, rest.trim().trim_matches('"').trim())
    } else {
        (false, s.trim_matches('"').trim())
    };
    if cleaned.is_empty() {
        return (None, None);
    }
    let p = PathBuf::from(cleaned);
    let abs = std::path::absolute(&p).unwrap_or(p);
    if force_select || (abs.exists() && abs.is_file()) {
        let parent = abs.parent().map(PathBuf::from);
        let name = abs.file_name().map(|n| n.to_string_lossy().into_owned());
        return (parent, name);
    }
    if abs.is_dir() {
        return (Some(abs), None);
    }
    // Non-existent path: if it has a parent that exists, select if filename-like.
    if let Some(parent) = abs.parent() {
        if parent.is_dir() && force_select {
            return (
                Some(parent.to_path_buf()),
                abs.file_name().map(|n| n.to_string_lossy().into_owned()),
            );
        }
    }
    (Some(abs), None)
}

/// Parses process command-line arguments safely (supporting `/select,"<file>"` even when
/// Windows splits `/select,` and the path into separate argv entries).
pub fn parse_args() -> LaunchIntent {
    let mut intent = LaunchIntent::default();
    let args: Vec<String> = std::env::args_os()
        .skip(1)
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    let mut i = 0;
    let mut pending_select = false;
    while i < args.len() {
        let a = args[i].trim();
        let lower = a.to_ascii_lowercase();
        if lower == "--background" || lower == "--tray" {
            intent.background = true;
        } else if lower == "--new-window" {
            intent.new_window = true;
        } else if lower == "/select," || lower == "/select" {
            pending_select = true;
        } else if lower.starts_with("/select,")
            || lower.starts_with("/e,")
            || lower.starts_with("/root,")
        {
            intent.raw_target = a.to_string();
            let (folder, select) = parse_target_str(a);
            intent.folder = folder;
            intent.select_file = select;
        } else if pending_select {
            let combined = format!("/select,\"{}\"", a.trim_matches('"'));
            intent.raw_target = combined.clone();
            let (folder, select) = parse_target_str(&combined);
            intent.folder = folder;
            intent.select_file = select;
            pending_select = false;
        } else if intent.folder.is_none() && !a.is_empty() && !a.starts_with("--") {
            intent.raw_target = a.to_string();
            let (folder, select) = parse_target_str(a);
            intent.folder = folder;
            intent.select_file = select;
        }
        i += 1;
    }
    intent
}

fn current_exe_str() -> Option<String> {
    std::env::current_exe()
        .ok()
        .map(|p| p.to_string_lossy().into_owned())
}

fn read_value(subkey: PCWSTR, name: PCWSTR) -> Option<String> {
    let mut size: u32 = 0;
    let status = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            subkey,
            name,
            RRF_RT_REG_SZ,
            None,
            None,
            Some(&mut size),
        )
    };
    if status != ERROR_SUCCESS || size == 0 || size > 65_536 {
        return None;
    }
    let count = (size as usize).div_ceil(2);
    let mut buf = vec![0u16; count];
    let mut actual = (count * 2) as u32;
    let status = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            subkey,
            name,
            RRF_RT_REG_SZ,
            None,
            Some(buf.as_mut_ptr() as *mut _),
            Some(&mut actual),
        )
    };
    if status != ERROR_SUCCESS {
        return None;
    }
    let valid_u16 = (actual as usize / 2).min(buf.len());
    Some(from_wide(&buf[..valid_u16]))
}

fn set_sz_value(
    subkey: PCWSTR,
    name: PCWSTR,
    value: &str,
    delete_delegate: bool,
) -> Result<(), String> {
    let mut hkey = HKEY::default();
    let status = unsafe {
        RegCreateKeyExW(
            HKEY_CURRENT_USER,
            subkey,
            None,
            None,
            REG_OPTION_NON_VOLATILE,
            KEY_SET_VALUE,
            None,
            &mut hkey,
            None,
        )
    };
    if status != ERROR_SUCCESS {
        return Err(format!("Registry create failed (code {})", status.0));
    }
    let wval = wide(value);
    let set_status = unsafe {
        let bytes = std::slice::from_raw_parts(wval.as_ptr() as *const u8, wval.len() * 2);
        let r = RegSetValueExW(hkey, name, None, REG_SZ, Some(bytes));
        if delete_delegate {
            let _ = RegDeleteValueW(hkey, w!("DelegateExecute"));
        }
        let _ = RegCloseKey(hkey);
        r
    };
    if set_status != ERROR_SUCCESS {
        return Err(format!("Registry write failed (code {})", set_status.0));
    }
    Ok(())
}

fn delete_key_tree(subkey: PCWSTR) {
    unsafe {
        let _ = RegDeleteTreeW(HKEY_CURRENT_USER, subkey);
    }
}

/// Removes a key only if it is empty, so cleaning up our own keys can never take anything of the
/// user's with it. `RegDeleteKeyExW` refuses a key that still has sub-keys, which is exactly the
/// check wanted here; values that belong to the key go with it, and any key we did not create
/// survives because it is not empty.
fn delete_key_if_empty(subkey: PCWSTR) {
    unsafe {
        let _ = RegDeleteKeyExW(HKEY_CURRENT_USER, subkey, KEY_WOW64_64KEY.0, None);
    }
}

fn delete_value(subkey: PCWSTR, name: PCWSTR) {
    let mut hkey = HKEY::default();
    unsafe {
        if RegOpenKeyExW(HKEY_CURRENT_USER, subkey, None, KEY_SET_VALUE, &mut hkey) == ERROR_SUCCESS
        {
            let _ = RegDeleteValueW(hkey, name);
            let _ = RegCloseKey(hkey);
        }
    }
}

fn value_matches_exe(value: &str, exe_lower: &str) -> bool {
    let v = value.trim().to_lowercase();
    let quoted = format!("\"{exe_lower}\"");
    v == quoted
        || v.starts_with(&format!("{quoted} "))
        || v == exe_lower
        || v.starts_with(&format!("{exe_lower} "))
}

/// True when a handler points at *any* T-explorer build, not only the running one.
///
/// A portable install can be moved or renamed while the override is on. Without this, enabling
/// again from the new location treats the dead old path as "the handler that was there before",
/// backs it up, and a later disable then restores a command pointing at a file that no longer
/// exists - which leaves folders unopenable until the registry is repaired by hand.
fn value_is_ours(value: &str) -> bool {
    let v = value.trim().to_lowercase();
    let prog = v
        .strip_prefix('"')
        .and_then(|r| r.split('"').next())
        .unwrap_or_else(|| v.split(' ').next().unwrap_or(&v));
    PathBuf::from(prog)
        .file_name()
        .is_some_and(|n| n.to_string_lossy() == "t-explorer.exe")
}

fn backup_previous_values(exe_lower: &str) {
    for (subkey, prefix, _) in DEFAULT_KEYS {
        if let Some(prev) = read_value(subkey, PCWSTR::null()) {
            if !value_matches_exe(&prev, exe_lower) && !value_is_ours(&prev) {
                let name = wide(format!("{prefix}_Default"));
                let _ = set_sz_value(KEY_BACKUP, PCWSTR(name.as_ptr()), &prev, false);
            }
        }
        if let Some(prev_del) = read_value(subkey, w!("DelegateExecute")) {
            let name = wide(format!("{prefix}_DelegateExecute"));
            let _ = set_sz_value(KEY_BACKUP, PCWSTR(name.as_ptr()), &prev_del, false);
        }
    }
}

fn restore_or_delete_default_keys() {
    for (subkey, prefix, is_wine) in DEFAULT_KEYS {
        let def_name = wide(format!("{prefix}_Default"));
        let del_name = wide(format!("{prefix}_DelegateExecute"));
        let prev_def = read_value(KEY_BACKUP, PCWSTR(def_name.as_ptr()));
        let prev_del = read_value(KEY_BACKUP, PCWSTR(del_name.as_ptr()));
        if prev_def.is_some() || prev_del.is_some() {
            if let Some(v) = prev_def {
                let _ = set_sz_value(subkey, PCWSTR::null(), &v, false);
            } else {
                delete_value(subkey, PCWSTR::null());
            }
            if let Some(d) = prev_del {
                let _ = set_sz_value(subkey, w!("DelegateExecute"), &d, false);
            } else {
                delete_value(subkey, w!("DelegateExecute"));
            }
        } else if is_wine {
            // Only the command key was ever written here. Its parents are removed solely while
            // they are empty, so per-user settings for this CLSID that came from elsewhere stay.
            delete_key_tree(KEY_WINE);
            delete_key_if_empty(KEY_WINE_PARENT);
            delete_key_if_empty(KEY_WINE_SHELL);
            delete_key_if_empty(KEY_WINE_ROOT);
        } else {
            delete_key_tree(subkey);
        }
        // The saved values have been applied (or there were none). Remove them so a later
        // enable/disable cycle does not restore values captured long ago.
        delete_value(KEY_BACKUP, PCWSTR(def_name.as_ptr()));
        delete_value(KEY_BACKUP, PCWSTR(del_name.as_ptr()));
    }
}

/// Checks the live `HKCU\SOFTWARE\Classes` state to determine whether this
/// executable is currently registered as the default Windows file manager.
pub fn is_default_explorer() -> bool {
    let Some(exe) = current_exe_str() else {
        return false;
    };
    let exe_lower = exe.to_lowercase();
    let folder_ok = read_value(KEY_FOLDER_OPEN, PCWSTR::null())
        .is_some_and(|v| value_matches_exe(&v, &exe_lower));
    let wine_ok =
        read_value(KEY_WINE, PCWSTR::null()).is_some_and(|v| value_matches_exe(&v, &exe_lower));
    folder_ok && wine_ok
}

/// Enables or disables the safe per-user default file manager override keys.
pub fn set_default_explorer(enable: bool) -> Result<(), String> {
    if enable {
        let exe = current_exe_str()
            .ok_or_else(|| "Unable to determine current executable path".to_string())?;
        if exe.contains('"') || exe.chars().any(char::is_control) {
            return Err("Current executable path contains invalid characters".to_string());
        }
        let exe_lower = exe.to_lowercase();
        // Preserve any prior non-T-explorer HKCU handlers before overwriting.
        backup_previous_values(&exe_lower);
        let open_arg = format!("\"{exe}\" \"%1\"");
        let open_new = format!("\"{exe}\"");
        let exe_dir = std::path::Path::new(&exe)
            .parent()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default();
        let res = (|| -> Result<(), String> {
            set_sz_value(KEY_FOLDER_OPEN, PCWSTR::null(), &open_arg, true)?;
            set_sz_value(KEY_FOLDER_EXPLORE, PCWSTR::null(), &open_arg, true)?;
            set_sz_value(KEY_DIRECTORY_OPEN, PCWSTR::null(), &open_arg, true)?;
            set_sz_value(KEY_DIRECTORY_EXPLORE, PCWSTR::null(), &open_arg, true)?;
            set_sz_value(KEY_DRIVE_OPEN, PCWSTR::null(), &open_arg, true)?;
            set_sz_value(KEY_WINE, PCWSTR::null(), &open_new, true)?;
            add_menu_verbs(&exe)?;
            // Register cleanly as a per-user application.
            set_sz_value(KEY_APP_PATHS, PCWSTR::null(), &exe, false)?;
            if !exe_dir.is_empty() {
                set_sz_value(KEY_APP_PATHS, w!("Path"), &exe_dir, false)?;
            }
            set_sz_value(KEY_CAPABILITIES, w!("ApplicationName"), "T-explorer", false)?;
            set_sz_value(
                KEY_CAPABILITIES,
                w!("ApplicationDescription"),
                "Ultra-fast, lightweight native Windows file explorer in Rust",
                false,
            )?;
            set_sz_value(
                KEY_REGISTERED_APPS,
                REG_APP_NAME,
                r"SOFTWARE\T-explorer\Capabilities",
                false,
            )?;
            Ok(())
        })();
        if res.is_err() {
            // Roll back partial writes so the registry is never left half-configured.
            remove_menu_verbs();
            restore_or_delete_default_keys();
            delete_key_tree(KEY_APP_PATHS);
            delete_key_tree(KEY_CAPABILITIES);
            delete_value(KEY_REGISTERED_APPS, REG_APP_NAME);
        }
        res
    } else {
        remove_menu_verbs();
        restore_or_delete_default_keys();
        delete_key_tree(KEY_APP_PATHS);
        delete_key_tree(KEY_CAPABILITIES_ROOT);
        delete_value(KEY_REGISTERED_APPS, REG_APP_NAME);
        Ok(())
    }
}

/// The command line a menu verb runs: the executable quoted (it may sit under `Program Files`) and
/// `%V`, which Explorer fills with the folder, the folder whose empty space was clicked, or the drive.
fn menu_command(exe: &str) -> String {
    format!("\"{exe}\" \"%V\"")
}

/// Writes glint's three "Open in T-explorer" verbs under HKCU (per-user, no administrator rights).
fn add_menu_verbs(exe: &str) -> Result<(), String> {
    let icon = format!("{exe},0");
    let cmd = menu_command(exe);
    for (verb, command) in VERB_KEYS {
        let verb_w = wide(verb);
        let command_w = wide(command);
        let verb = PCWSTR(verb_w.as_ptr());
        set_sz_value(verb, PCWSTR::null(), VERB_LABEL, true)?;
        set_sz_value(verb, w!("Icon"), &icon, false)?;
        set_sz_value(PCWSTR(command_w.as_ptr()), PCWSTR::null(), &cmd, true)?;
    }
    Ok(())
}

/// Takes the menu verbs out again, with their `command` subkeys.
fn remove_menu_verbs() {
    for (verb, _command) in VERB_KEYS {
        let verb_w = wide(verb);
        delete_key_tree(PCWSTR(verb_w.as_ptr()));
    }
}

/// Checks whether T-explorer is configured to start silently in background on Windows sign-in.
pub fn is_autostart_enabled() -> bool {
    let Some(exe) = current_exe_str() else {
        return false;
    };
    let exe_lower = exe.to_lowercase();
    read_value(KEY_RUN, RUN_VALUE).is_some_and(|v| value_matches_exe(&v, &exe_lower))
}

/// Whether an auto-start command launches the app without showing a window. `--background` is what
/// this build writes; `--tray` is the older spelling the argument parser still honours.
fn args_are_silent(value: &str) -> bool {
    let lower = value.to_lowercase();
    lower.contains("--background") || lower.contains("--tray")
}

/// Enables or disables silent background auto-start strictly under `HKCU\...\Run`.
pub fn set_autostart(enable: bool) -> Result<(), String> {
    if enable {
        let exe =
            current_exe_str().ok_or_else(|| "Unable to determine executable path".to_string())?;
        if exe.contains('"') || exe.chars().any(char::is_control) {
            return Err("Current executable path contains invalid characters".to_string());
        }
        let val = format!("\"{exe}\" --background");
        set_sz_value(KEY_RUN, RUN_VALUE, &val, false)
    } else {
        delete_value(KEY_RUN, RUN_VALUE);
        Ok(())
    }
}

/// Repairs an auto-start entry that belongs to this app but would open a window at sign-in.
///
/// Older builds, and the value a manual `reg add` leaves behind, register the bare exe path with no
/// `--background`, so the toggle read "on" while Windows still popped a window every sign-in. The
/// entry is only rewritten when it is ours *and* not silent, and only inside `HKCU`.
pub fn repair_autostart() -> Result<bool, String> {
    let Some(exe) = current_exe_str() else {
        return Ok(false);
    };
    let exe_lower = exe.to_lowercase();
    let Some(value) = read_value(KEY_RUN, RUN_VALUE) else {
        return Ok(false);
    };
    if !value_matches_exe(&value, &exe_lower) || args_are_silent(&value) {
        return Ok(false);
    }
    set_autostart(true)?;
    Ok(true)
}

#[cfg(test)]
mod handler_tests {
    use super::*;

    #[test]
    fn a_moved_install_is_still_recognised_as_ours() {
        // Enabling again from a relocated exe must not save the dead path as the user\'s handler.
        assert!(value_is_ours(r##""D:\old\T-explorer.exe" "%1""##));
        assert!(value_is_ours(r"C:\Users\me\Downloads\t-explorer.exe"));
        assert!(value_is_ours(
            r##""C:\Program Files\T-explorer\T-EXPLORER.EXE" --background"##
        ));
        assert!(!value_is_ours(r##""C:\Windows\explorer.exe" "%1""##));
        assert!(!value_is_ours(r##""D:\tools\notepad.exe""##));
        // A directory that merely happens to be named T-explorer.exe is not our handler.
        assert!(!value_is_ours(
            r##""D:\backups\T-explorer.exe\nested\app.exe""##
        ));
    }

    #[test]
    fn only_a_flagged_command_starts_silently() {
        assert!(args_are_silent(r##""C:\app\T-explorer.exe" --background"##));
        assert!(args_are_silent(r##""C:\app\t-explorer.exe" --Background"##));
    }

    #[test]
    fn the_menu_command_quotes_the_exe_and_passes_the_folder_as_v() {
        // Both reference explorers write `"<exe>" "%V"`; the quoting matters because the exe may live
        // under Program Files, and %V is what Explorer fills in for a folder, a background click or a
        // drive.
        assert_eq!(
            menu_command(r"C:\Program Files\T-explorer\t-explorer.exe"),
            r#""C:\Program Files\T-explorer\t-explorer.exe" "%V""#
        );
    }

    #[test]
    fn every_menu_verb_command_key_hangs_off_its_own_verb() {
        // A typo one level deep would leave the entry present but dead, which is worse than absent.
        for (verb, command) in VERB_KEYS {
            assert!(command.starts_with(verb), "{command} not under {verb}");
            assert!(command.ends_with(r"\command"), "{command}");
            assert!(verb.starts_with(r"SOFTWARE\Classes"), "{verb}");
        }
        assert_eq!(VERB_KEYS.len(), 3);
        assert!(args_are_silent(r##""C:\app\T-explorer.exe" --tray"##));
        assert!(args_are_silent(
            r##""C:\app\T-explorer.exe" --background "%1""##
        ));
        // The bare path an older build registered: Windows would still open a window at
        // sign-in, even though the Settings toggle read as enabled.
        assert!(!args_are_silent(r##""C:\app\T-explorer.exe""##));
        assert!(!args_are_silent(
            r##""C:\app\T-explorer.exe" --new-window""##
        ));
    }

    #[test]
    fn current_path_still_matches_exactly() {
        assert!(value_matches_exe(
            r##""C:\a\T-explorer.exe" "%1""##,
            r"c:\a\t-explorer.exe"
        ));
        assert!(!value_matches_exe(
            r##""C:\a\T-explorer.exe.bak""##,
            r"c:\a\t-explorer.exe"
        ));
    }
}
