//! Shell integration: the real context menus (with every installed extension), IFileOperation for
//! copy/move/delete/rename (native progress, conflict and UAC dialogs), the clipboard, properties,
//! opening files, and OLE drag & drop that delegates to the shell's own drop targets.

use std::cell::RefCell;
use std::ffi::OsString;
use std::os::windows::ffi::OsStringExt;
use std::path::{Path, PathBuf};

use windows::core::{implement, s, w, Interface, Ref, Result, PCSTR, PCWSTR, PSTR};
use windows::Win32::Foundation::{
    GlobalFree, HANDLE, HGLOBAL, HWND, LPARAM, LRESULT, POINT, POINTL, WPARAM,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, IDataObject,
    CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED,
};
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, GetClipboardData, IsClipboardFormatAvailable, OpenClipboard,
    RegisterClipboardFormatW, SetClipboardData,
};
use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
use windows::Win32::System::Memory::{
    GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock, GMEM_MOVEABLE,
};
use windows::Win32::System::Ole::{
    IDropTarget, IDropTarget_Impl, CF_HDROP, DROPEFFECT, DROPEFFECT_COPY, DROPEFFECT_LINK,
    DROPEFFECT_MOVE, DROPEFFECT_NONE,
};
use windows::Win32::System::SystemServices::MODIFIERKEYS_FLAGS;
use windows::Win32::UI::Shell::Common::ITEMIDLIST;
use windows::Win32::UI::Shell::*;
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::msg::{Msg, Notifier};
use crate::platform::{path_from_wide, wide};

struct ComGuard(bool);

impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.0 {
            unsafe {
                CoUninitialize();
            }
        }
    }
}

/// Shell item for a filesystem path.
pub fn item(path: &Path) -> Result<IShellItem> {
    unsafe { SHCreateItemFromParsingName(PCWSTR(wide(path).as_ptr()), None) }
}

/// Shell item array for paths (must share a parent folder for context menus).
pub fn item_array(paths: &[PathBuf]) -> Result<IShellItemArray> {
    unsafe {
        let mut owned: Vec<Vec<u8>> = Vec::new();
        let mut pidls: Vec<*const ITEMIDLIST> = Vec::with_capacity(paths.len());
        let mut to_free: Vec<*mut ITEMIDLIST> = Vec::new();
        for p in paths {
            let ps = p.to_string_lossy();
            if ps.starts_with("::") {
                if let Some(bytes) = cached_shell_pidl(&ps) {
                    owned.push(bytes);
                    continue;
                }
            }
            let mut pidl: *mut ITEMIDLIST = std::ptr::null_mut();
            if SHParseDisplayName(PCWSTR(wide(p).as_ptr()), None, &mut pidl, 0, None).is_ok()
                && !pidl.is_null()
            {
                pidls.push(pidl);
                to_free.push(pidl);
            }
        }
        for b in &owned {
            pidls.push(b.as_ptr() as *const ITEMIDLIST);
        }
        if pidls.is_empty() {
            return Err(windows::core::Error::empty());
        }
        let r = SHCreateShellItemArrayFromIDLists(&pidls);
        for p in to_free {
            CoTaskMemFree(Some(p as _));
        }
        r
    }
}

/// Opens a file with its default handler (or runs it).
pub fn open(hwnd: HWND, path: &Path) {
    let file = wide(path);
    let dir = path.parent().map(wide);
    let mut sei = SHELLEXECUTEINFOW {
        cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_INVOKEIDLIST | SEE_MASK_FLAG_LOG_USAGE,
        hwnd,
        lpFile: PCWSTR(file.as_ptr()),
        lpDirectory: dir
            .as_ref()
            .map(|d| PCWSTR(d.as_ptr()))
            .unwrap_or(PCWSTR::null()),
        nShow: SW_SHOWNORMAL.0,
        ..Default::default()
    };
    unsafe {
        let _ = ShellExecuteExW(&mut sei);
    }
}

/// Launches an executable or script elevated via native Windows UAC (`runas`).
pub fn run_as_admin(hwnd: HWND, path: &Path) {
    let file = wide(path);
    let dir = path.parent().map(wide);
    unsafe {
        let _ = ShellExecuteW(
            Some(hwnd),
            w!("runas"),
            PCWSTR(file.as_ptr()),
            PCWSTR::null(),
            dir.as_ref()
                .map(|d| PCWSTR(d.as_ptr()))
                .unwrap_or(PCWSTR::null()),
            SW_SHOWNORMAL,
        );
    }
}

pub fn open_with(hwnd: HWND, path: &Path) {
    let file = wide(path);
    let info = OPENASINFO {
        pcszFile: PCWSTR(file.as_ptr()),
        pcszClass: PCWSTR::null(),
        oaifInFlags: OAIF_ALLOW_REGISTRATION | OAIF_EXEC,
    };
    unsafe {
        let _ = SHOpenWithDialog(Some(hwnd), &info);
    }
}

pub fn open_terminal(dir: &Path) {
    let cleaned = dir.to_string_lossy().replace('"', "");
    let d = cleaned.trim_end_matches('\\');
    let d = if d.ends_with(':') {
        format!("{d}\\\\")
    } else {
        d.to_string()
    };
    let args = wide(format!("-d \"{d}\""));
    let dirw = wide(dir);
    unsafe {
        let r = ShellExecuteW(
            None,
            w!("open"),
            w!("wt.exe"),
            PCWSTR(args.as_ptr()),
            PCWSTR(dirw.as_ptr()),
            SW_SHOWNORMAL,
        );
        if r.0 as isize <= 32 {
            let _ = ShellExecuteW(
                None,
                w!("open"),
                w!("powershell.exe"),
                PCWSTR::null(),
                PCWSTR(dirw.as_ptr()),
                SW_SHOWNORMAL,
            );
        }
    }
}

/// Target of a `.lnk` shortcut, if it points at a filesystem path.
pub fn resolve_link(path: &Path) -> Option<PathBuf> {
    unsafe {
        let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER).ok()?;
        let pf: windows::Win32::System::Com::IPersistFile = link.cast().ok()?;
        pf.Load(
            PCWSTR(wide(path).as_ptr()),
            windows::Win32::System::Com::STGM_READ,
        )
        .ok()?;
        let mut buf = [0u16; 1024];
        link.GetPath(&mut buf, std::ptr::null_mut(), 0).ok()?;
        let p = path_from_wide(&buf);
        (!p.as_os_str().is_empty()).then_some(p)
    }
}

pub fn properties(hwnd: HWND, paths: &[PathBuf]) {
    unsafe {
        if paths.len() == 1 && !is_shell_path(&paths[0]) {
            let _ = SHObjectProperties(
                Some(hwnd),
                SHOP_FILEPATH,
                PCWSTR(wide(&paths[0]).as_ptr()),
                PCWSTR::null(),
            );
        } else if let Ok(arr) = item_array(paths) {
            if paths.len() == 1 && is_shell_path(&paths[0]) {
                if let Ok(cm) = arr.BindToHandler::<_, IContextMenu>(None, &BHID_SFUIObject) {
                    let info = CMINVOKECOMMANDINFOEX {
                        cbSize: std::mem::size_of::<CMINVOKECOMMANDINFOEX>() as u32,
                        fMask: SEE_MASK_UNICODE,
                        hwnd,
                        lpVerb: PCSTR(c"properties".as_ptr() as *const u8),
                        lpVerbW: w!("properties"),
                        nShow: SW_SHOWNORMAL.0,
                        ..Default::default()
                    };
                    if cm
                        .InvokeCommand(&info as *const _ as *const CMINVOKECOMMANDINFO)
                        .is_ok()
                    {
                        return;
                    }
                }
            }
            if let Ok(data) = arr.BindToHandler::<_, IDataObject>(None, &BHID_DataObject) {
                let _ = SHMultiFileProperties(&data, 0);
            }
        }
    }
}

// ---- context menus ------------------------------------------------------------------------------

thread_local! {
    /// The shell menu being tracked; owner-drawn submenus (Open with, Send to, New) need their
    /// messages forwarded to it.
    static ACTIVE_MENU: RefCell<Option<IContextMenu>> = const { RefCell::new(None) };
}

/// Forwards menu messages to an active shell context menu. Returns Some if it handled the message.
pub fn forward_menu_msg(msg: u32, wparam: WPARAM, lparam: LPARAM) -> Option<LRESULT> {
    if !matches!(
        msg,
        WM_INITMENUPOPUP | WM_DRAWITEM | WM_MEASUREITEM | WM_MENUCHAR | WM_MENUSELECT
    ) {
        return None;
    }
    let cm = ACTIVE_MENU.with(|m| m.borrow().clone())?;
    unsafe {
        if let Ok(cm3) = cm.cast::<IContextMenu3>() {
            let mut result = LRESULT(0);
            if cm3
                .HandleMenuMsg2(msg, wparam, lparam, Some(&mut result))
                .is_ok()
            {
                return Some(result);
            }
        } else if let Ok(cm2) = cm.cast::<IContextMenu2>() {
            if cm2.HandleMenuMsg(msg, wparam, lparam).is_ok() {
                return Some(LRESULT(0));
            }
        }
    }
    None
}

fn verb_of(cm: &IContextMenu, id: u32) -> String {
    let mut buf = [0u8; 128];
    unsafe {
        if cm
            .GetCommandString(
                id as usize,
                GCS_VERBA,
                None,
                PSTR(buf.as_mut_ptr()),
                buf.len() as u32,
            )
            .is_ok()
        {
            let len = buf.iter().position(|&c| c == 0).unwrap_or(0);
            return String::from_utf8_lossy(&buf[..len]).to_lowercase();
        }
    }
    String::new()
}

fn invoke(cm: &IContextMenu, hwnd: HWND, id: u32, pt: POINT, dir: Option<&Path>) {
    let dirw = dir.map(wide);
    let dir_a: Option<Vec<u8>> = dir.map(|d| {
        let mut v = d.to_string_lossy().into_owned().into_bytes();
        v.push(0);
        v
    });
    // CMIC_MASK_UNICODE has the same value as SEE_MASK_UNICODE.
    let mut mask = SEE_MASK_UNICODE | CMIC_MASK_PTINVOKE;
    unsafe {
        use windows::Win32::UI::Input::KeyboardAndMouse::{GetKeyState, VK_CONTROL, VK_SHIFT};
        if GetKeyState(VK_CONTROL.0 as i32) < 0 {
            mask |= CMIC_MASK_CONTROL_DOWN;
        }
        if GetKeyState(VK_SHIFT.0 as i32) < 0 {
            mask |= CMIC_MASK_SHIFT_DOWN;
        }
    }
    let info = CMINVOKECOMMANDINFOEX {
        cbSize: std::mem::size_of::<CMINVOKECOMMANDINFOEX>() as u32,
        fMask: mask,
        hwnd,
        lpVerb: PCSTR(id as usize as *const u8),
        lpVerbW: PCWSTR(id as usize as *const u16),
        lpDirectory: dir_a
            .as_ref()
            .map(|d| PCSTR(d.as_ptr()))
            .unwrap_or(PCSTR::null()),
        lpDirectoryW: dirw
            .as_ref()
            .map(|d| PCWSTR(d.as_ptr()))
            .unwrap_or(PCWSTR::null()),
        nShow: SW_SHOWNORMAL.0,
        ptInvoke: pt,
        ..Default::default()
    };
    unsafe {
        let _ = cm.InvokeCommand(&info as *const _ as *const CMINVOKECOMMANDINFO);
    }
}

fn track(menu: HMENU, cm: Option<&IContextMenu>, hwnd: HWND, pt: POINT) -> u32 {
    let prev = ACTIVE_MENU.with(|m| m.replace(cm.cloned()));
    let id = unsafe {
        let _ = SetForegroundWindow(hwnd);
        let r = TrackPopupMenuEx(
            menu,
            (TPM_RETURNCMD | TPM_RIGHTBUTTON).0,
            pt.x,
            pt.y,
            hwnd,
            None,
        );
        let _ = PostMessageW(Some(hwnd), WM_NULL, WPARAM(0), LPARAM(0));
        r
    };
    ACTIVE_MENU.with(|m| *m.borrow_mut() = prev);
    id.0 as u32
}

pub enum MenuResult {
    None,
    /// The user picked the shell's Rename verb; we rename inline instead.
    Rename,
    /// The user picked the shell's Delete verb (routes to our Recycle Bin or permanent Shift+Delete).
    Delete {
        permanent: bool,
    },
    /// Something likely changed (delete, paste, new...).
    Changed,
    /// One of our own items (ids >= OWN_BASE) was chosen.
    Own(u32),
}

pub const OWN_BASE: u32 = 0x8000;
const SHELL_LAST: u32 = 0x7FFF;

/// The full classic shell context menu for items (Open with, Send to, 7-Zip, Properties...).
/// `own` items are prepended (id, label; label "-" = separator).
pub fn item_menu(
    hwnd: HWND,
    paths: &[PathBuf],
    pt: POINT,
    extended: bool,
    own: &[(u32, &str)],
) -> MenuResult {
    let Ok(arr) = item_array(paths) else {
        return MenuResult::None;
    };
    unsafe {
        let Ok(cm) = arr.BindToHandler::<_, IContextMenu>(None, &BHID_SFUIObject) else {
            return MenuResult::None;
        };
        let Ok(menu) = CreatePopupMenu() else {
            return MenuResult::None;
        };
        let mut flags = CMF_NORMAL | CMF_EXPLORE | CMF_CANRENAME;
        if extended {
            flags |= CMF_EXTENDEDVERBS;
        }
        let _ = cm.QueryContextMenu(menu, 0, 1, SHELL_LAST, flags);
        if !own.is_empty() {
            // Insert app-specific extras cleanly right at the top (matching Explorer ordering)
            // instead of stranding them beneath Properties.
            let mut pos = 0u32;
            for (id, label) in own {
                let l = wide(label);
                let _ = InsertMenuW(
                    menu,
                    pos,
                    MF_BYPOSITION | MF_STRING,
                    *id as usize,
                    PCWSTR(l.as_ptr()),
                );
                pos += 1;
            }
            let _ = InsertMenuW(menu, pos, MF_BYPOSITION | MF_SEPARATOR, 0, None);
        }
        let is_shell = paths.first().is_some_and(|p| is_shell_path(p));
        let id = track(menu, Some(&cm), hwnd, pt);
        let result = if id >= OWN_BASE {
            MenuResult::Own(id)
        } else if id >= 1 {
            let verb = verb_of(&cm, id - 1);
            if !is_shell && verb == "rename" {
                MenuResult::Rename
            } else if !is_shell && verb == "delete" {
                let shift_now = windows::Win32::UI::Input::KeyboardAndMouse::GetKeyState(
                    windows::Win32::UI::Input::KeyboardAndMouse::VK_SHIFT.0 as i32,
                ) < 0;
                MenuResult::Delete {
                    permanent: extended || shift_now,
                }
            } else {
                let dir = if is_shell {
                    None
                } else {
                    paths.first().and_then(|p| p.parent())
                };
                invoke(&cm, hwnd, id - 1, pt, dir);
                MenuResult::Changed
            }
        } else {
            MenuResult::None
        };
        let _ = DestroyMenu(menu);
        result
    }
}

fn append_own(menu: HMENU, own: &[(u32, &str)], at_end: bool) {
    unsafe {
        if at_end && !own.is_empty() && GetMenuItemCount(Some(menu)) > 0 {
            let _ = AppendMenuW(menu, MF_SEPARATOR, 0, None);
        }
        for (id, label) in own {
            if *label == "-" {
                let _ = AppendMenuW(menu, MF_SEPARATOR, 0, None);
            } else {
                let l = wide(label);
                let _ = AppendMenuW(menu, MF_STRING, *id as usize, PCWSTR(l.as_ptr()));
            }
        }
    }
}

/// Our own submenu: (label, items (id, label, checked)).
pub type Submenu<'a> = (&'a str, Vec<(u32, String, bool)>);

/// Folder background menu: our View/Sort submenus and items, then the shell's background menu
/// (New ▸ with every registered type, Paste, Open in Terminal, Properties...).
pub fn background_menu(
    hwnd: HWND,
    folder: Option<&Path>,
    pt: POINT,
    subs: &[Submenu],
    own: &[(u32, &str)],
) -> MenuResult {
    unsafe {
        let Ok(menu) = CreatePopupMenu() else {
            return MenuResult::None;
        };
        for (label, items) in subs {
            if let Ok(sub) = CreatePopupMenu() {
                for (id, text, checked) in items {
                    if text == "-" {
                        let _ = AppendMenuW(sub, MF_SEPARATOR, 0, None);
                        continue;
                    }
                    let t = wide(text);
                    let flags = if *checked {
                        MF_STRING | MF_CHECKED
                    } else {
                        MF_STRING
                    };
                    let _ = AppendMenuW(sub, flags, *id as usize, PCWSTR(t.as_ptr()));
                }
                let l = wide(label);
                if AppendMenuW(menu, MF_POPUP, sub.0 as usize, PCWSTR(l.as_ptr())).is_err() {
                    let _ = DestroyMenu(sub);
                }
            }
        }
        append_own(menu, own, false);
        let cm = folder.and_then(|f| background_cm(hwnd, f));
        if let Some(cm) = &cm {
            let _ = AppendMenuW(menu, MF_SEPARATOR, 0, None);
            let n = GetMenuItemCount(Some(menu)).max(0) as u32;
            let _ = cm.QueryContextMenu(menu, n, 1, SHELL_LAST, CMF_NORMAL | CMF_EXPLORE);
        }
        let id = track(menu, cm.as_ref(), hwnd, pt);
        let result = if id >= OWN_BASE {
            MenuResult::Own(id)
        } else if id >= 1 {
            if let Some(cm) = &cm {
                invoke(cm, hwnd, id - 1, pt, folder);
            }
            MenuResult::Changed
        } else {
            MenuResult::None
        };
        let _ = DestroyMenu(menu);
        result
    }
}

fn background_cm(hwnd: HWND, folder: &Path) -> Option<IContextMenu> {
    unsafe {
        let it = item(folder).ok()?;
        let sf: IShellFolder = it.BindToHandler(None, &BHID_SFObject).ok()?;
        sf.CreateViewObject(hwnd).ok()
    }
}

/// A popup menu of (id, label, checked, enabled); returns the chosen id.
/// Labels: "-" is a separator, ">Title" opens a submenu, "<" closes it.
pub fn popup(hwnd: HWND, pt: POINT, items: &[(u32, String, bool, bool)]) -> Option<u32> {
    unsafe {
        let root = CreatePopupMenu().ok()?;
        let mut stack = vec![root];
        for (id, text, checked, enabled) in items {
            let Some(&menu) = stack.last() else {
                break;
            };
            if text == "-" {
                let _ = AppendMenuW(menu, MF_SEPARATOR, 0, None);
                continue;
            }
            if let Some(title) = text.strip_prefix('>') {
                if let Ok(sub) = CreatePopupMenu() {
                    let t = wide(title);
                    if AppendMenuW(menu, MF_POPUP, sub.0 as usize, PCWSTR(t.as_ptr())).is_ok() {
                        stack.push(sub);
                    } else {
                        let _ = DestroyMenu(sub);
                    }
                }
                continue;
            }
            if text == "<" {
                if stack.len() > 1 {
                    stack.pop();
                }
                continue;
            }
            let t = wide(text);
            let mut flags = MF_STRING;
            if *checked {
                flags |= MF_CHECKED;
            }
            if !*enabled {
                flags |= MF_GRAYED;
            }
            let _ = AppendMenuW(menu, flags, *id as usize, PCWSTR(t.as_ptr()));
        }
        let id = track(root, None, hwnd, pt);
        let _ = DestroyMenu(root);
        (id > 0).then_some(id)
    }
}

// ---- file operations ----------------------------------------------------------------------------

pub enum Op {
    Copy(Vec<PathBuf>, PathBuf),
    Move(Vec<PathBuf>, PathBuf),
    Delete(Vec<PathBuf>, bool),
    /// `replace` is set only after the user answered Explorer's "An item named ... already exists
    /// in this location. Do you want to replace it?" prompt.
    Rename(PathBuf, String, bool),
}

/// Runs Copy / Move through our multithreaded `fast_io` engine (instant same-volume moves,
/// parallel Win32 `CopyFileExW` copies). Delete uses native `IFileOperation` for UAC / confirmation.
pub fn run_op(hwnd: HWND, op: Op, notifier: Notifier) {
    match op {
        Op::Copy(src, dst) => {
            crate::fast_io::fast_copy(src, dst, notifier);
            return;
        }
        Op::Move(src, dst) => {
            crate::fast_io::fast_move(src, dst, notifier);
            return;
        }
        _ => {}
    }
    let h = hwnd.0 as isize;
    std::thread::spawn(move || unsafe {
        let _com = ComGuard(CoInitializeEx(None, COINIT_APARTMENTTHREADED).is_ok());
        let hwnd = HWND(h as *mut _);
        let mut folders: Vec<PathBuf> = Vec::new();
        // `std::fs::rename` (and `IFileOperation::RenameItem` with these flags) replaces an
        // existing destination on Windows without asking. Explorer asks first, and the UI only sets
        // `replace` after the user agreed, so an unconfirmed clash is still refused here. A folder
        // can never be replaced this way.
        let refused: Option<String> = match &op {
            Op::Rename(path, name, replace) => path.parent().and_then(|parent| {
                let dst = parent.join(name);
                if same_win_path(&dst, path) || std::fs::symlink_metadata(&dst).is_err() {
                    return None;
                }
                if dst.is_dir() != path.is_dir() {
                    // Explorer distinguishes these two instead of offering a replace.
                    return Some(format!(
                        "There is already {} with the same name as the {} name you specified.",
                        if dst.is_dir() { "a folder" } else { "a file" },
                        if path.is_dir() { "folder" } else { "file" },
                    ));
                }
                if *replace {
                    if std::fs::remove_file(&dst).is_err() {
                        return Some(format!(
                            "The existing file \"{name}\" could not be replaced."
                        ));
                    }
                    return None;
                }
                Some(format!(
                    "An item named \"{name}\" already exists in this location. Rename failed."
                ))
            }),
            _ => None,
        };
        let r = (|| -> Result<()> {
            if refused.is_some() {
                return Ok(());
            }
            let fo: IFileOperation = CoCreateInstance(&FileOperation, None, CLSCTX_INPROC_SERVER)?;
            fo.SetOwnerWindow(hwnd)?;
            let mut flags = FOF_ALLOWUNDO | FOF_NOCONFIRMMKDIR;
            match &op {
                // Copy and Move return early above and run on `fast_io`, so they never get here.
                Op::Copy(..) | Op::Move(..) => {}
                Op::Delete(paths, permanent) => {
                    if !permanent {
                        flags |= FOFX_RECYCLEONDELETE | FOF_NOCONFIRMATION;
                    } else {
                        flags &= !FOF_ALLOWUNDO;
                        flags |= FOF_WANTNUKEWARNING;
                    }
                    fo.SetOperationFlags(flags)?;
                    fo.DeleteItems(&item_array(paths)?)?;
                    folders.extend(
                        paths
                            .iter()
                            .filter_map(|p| p.parent().map(Path::to_path_buf)),
                    );
                }
                Op::Rename(path, name, _) => {
                    if let Some(parent) = path.parent() {
                        let dst = parent.join(name);
                        if std::fs::rename(path, &dst).is_ok() {
                            folders.push(parent.to_path_buf());
                            return Ok(());
                        }
                    }
                    fo.SetOperationFlags(flags)?;
                    fo.RenameItem(&item(path)?, PCWSTR(wide(name).as_ptr()), None)?;
                    folders.extend(path.parent().map(Path::to_path_buf));
                }
            }
            fo.PerformOperations()?;
            Ok(())
        })();
        let _ = r;
        match refused {
            Some(error) => notifier.send(Msg::OpError { folders, error }),
            None => notifier.send(Msg::OpDone { folders }),
        }
    });
}

/// Case-insensitive Windows path equality, ignoring `\\?\` prefixes and trailing separators.
/// Renaming `A.txt` to `a.txt` is the same file, not a collision.
fn same_win_path(a: &Path, b: &Path) -> bool {
    let norm = |p: &Path| -> String {
        let s = p.to_string_lossy().replace('/', "\\").to_lowercase();
        let s = s.strip_prefix(r"\\?\").unwrap_or(&s);
        s.trim_end_matches('\\').to_string()
    };
    norm(a) == norm(b)
}

pub fn new_folder(dir: &Path) -> std::io::Result<String> {
    let mut name = "New folder".to_string();
    let mut n = 2;
    while dir.join(&name).exists() {
        name = format!("New folder ({n})");
        n += 1;
    }
    std::fs::create_dir(dir.join(&name))?;
    Ok(name)
}

// ---- clipboard ----------------------------------------------------------------------------------

fn drop_effect_format() -> u32 {
    unsafe { RegisterClipboardFormatW(w!("Preferred DropEffect")) }
}

fn global_from(bytes: &[u8]) -> Option<HGLOBAL> {
    unsafe {
        let h = GlobalAlloc(GMEM_MOVEABLE, bytes.len()).ok()?;
        let p = GlobalLock(h) as *mut u8;
        if p.is_null() {
            let _ = GlobalFree(Some(h));
            return None;
        }
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), p, bytes.len());
        let _ = GlobalUnlock(h);
        Some(h)
    }
}

fn open_clipboard(hwnd: HWND) -> bool {
    (0..8).any(|i| {
        if i > 0 {
            std::thread::sleep(std::time::Duration::from_millis(12));
        }
        unsafe { OpenClipboard(Some(hwnd)).is_ok() }
    })
}

/// Puts files on the clipboard (CF_HDROP + Preferred DropEffect), as Explorer's Copy/Cut do.
pub fn set_clipboard_files(hwnd: HWND, paths: &[PathBuf], cut: bool) -> bool {
    if paths.is_empty() {
        return false;
    }
    // DROPFILES header (20 bytes) followed by double-null-terminated UTF-16 paths.
    let mut bytes = Vec::new();
    bytes.extend_from_slice(&20u32.to_le_bytes()); // pFiles
    bytes.extend_from_slice(&0i32.to_le_bytes()); // pt.x
    bytes.extend_from_slice(&0i32.to_le_bytes()); // pt.y
    bytes.extend_from_slice(&0u32.to_le_bytes()); // fNC
    bytes.extend_from_slice(&1u32.to_le_bytes()); // fWide
    for p in paths {
        for u in wide(p) {
            bytes.extend_from_slice(&u.to_le_bytes());
        }
    }
    bytes.extend_from_slice(&0u16.to_le_bytes());
    let effect = if cut {
        DROPEFFECT_MOVE.0
    } else {
        DROPEFFECT_COPY.0
    };
    let (Some(hdrop), Some(heffect)) = (global_from(&bytes), global_from(&effect.to_le_bytes()))
    else {
        return false;
    };
    if !open_clipboard(hwnd) {
        unsafe {
            let _ = GlobalFree(Some(hdrop));
            let _ = GlobalFree(Some(heffect));
        }
        return false;
    }
    unsafe {
        let _ = EmptyClipboard();
        let ok = SetClipboardData(CF_HDROP.0 as u32, Some(HANDLE(hdrop.0))).is_ok();
        if !ok {
            let _ = GlobalFree(Some(hdrop));
        }
        let eff_fmt = drop_effect_format();
        if eff_fmt == 0 || SetClipboardData(eff_fmt, Some(HANDLE(heffect.0))).is_err() {
            let _ = GlobalFree(Some(heffect));
        }
        let _ = CloseClipboard();
        ok
    }
}

pub fn clipboard_has_files() -> bool {
    unsafe { IsClipboardFormatAvailable(CF_HDROP.0 as u32).is_ok() }
}

fn shell_idlist_format() -> u32 {
    unsafe { RegisterClipboardFormatW(w!("Shell IDList Array")) }
}

/// True when the clipboard holds filesystem files (`CF_HDROP`) OR virtual shell items
/// (e.g. files copied from an MTP phone via `Shell IDList Array`).
pub fn clipboard_has_any_items() -> bool {
    clipboard_has_files() || unsafe { IsClipboardFormatAvailable(shell_idlist_format()).is_ok() }
}

/// Reads the `Preferred DropEffect` from an OLE `IDataObject` (copy vs move/cut).
unsafe fn data_object_is_cut(data: &IDataObject) -> Option<bool> {
    use windows::Win32::System::Com::{DVASPECT_CONTENT, FORMATETC, TYMED_HGLOBAL};
    let fmt = FORMATETC {
        cfFormat: drop_effect_format() as u16,
        ptd: std::ptr::null_mut(),
        dwAspect: DVASPECT_CONTENT.0,
        lindex: -1,
        tymed: TYMED_HGLOBAL.0 as u32,
    };
    let mut med = data.GetData(&fmt).ok()?;
    let mut is_cut = None;
    if med.tymed == TYMED_HGLOBAL.0 as u32 {
        let h = HGLOBAL(med.u.hGlobal.0);
        if !h.0.is_null() && GlobalSize(h) >= std::mem::size_of::<u32>() {
            let p = GlobalLock(h) as *const u32;
            if !p.is_null() {
                is_cut = Some((*p & DROPEFFECT_MOVE.0) != 0);
                let _ = GlobalUnlock(h);
            }
        }
    }
    windows::Win32::System::Ole::ReleaseStgMedium(&mut med);
    is_cut
}

/// Puts virtual shell items (e.g. MTP phone files/folders) on the OLE clipboard using the
/// shell's own `IDataObject` — matching default Windows Explorer exactly.
pub fn set_clipboard_shell_items(hwnd: HWND, paths: &[PathBuf], cut: bool) -> bool {
    let _ = hwnd;
    let Ok(arr) = item_array(paths) else {
        return false;
    };
    unsafe {
        let Ok(data) = arr.BindToHandler::<_, IDataObject>(None, &BHID_DataObject) else {
            return false;
        };
        // Best-effort hint for Cut vs Copy; some MTP providers ignore SetData so callers also
        // keep a local fallback flag.
        let effect = if cut {
            DROPEFFECT_MOVE.0
        } else {
            DROPEFFECT_COPY.0
        };
        if let Some(heffect) = global_from(&effect.to_le_bytes()) {
            use windows::Win32::System::Com::{
                DVASPECT_CONTENT, FORMATETC, STGMEDIUM, STGMEDIUM_0, TYMED_HGLOBAL,
            };
            let fmt = FORMATETC {
                cfFormat: drop_effect_format() as u16,
                ptd: std::ptr::null_mut(),
                dwAspect: DVASPECT_CONTENT.0,
                lindex: -1,
                tymed: TYMED_HGLOBAL.0 as u32,
            };
            let med = STGMEDIUM {
                tymed: TYMED_HGLOBAL.0 as u32,
                u: STGMEDIUM_0 { hGlobal: heffect },
                pUnkForRelease: std::mem::ManuallyDrop::new(None),
            };
            if data.SetData(&fmt, &med, true).is_err() {
                let _ = GlobalFree(Some(heffect));
            }
        }
        windows::Win32::System::Ole::OleSetClipboard(&data).is_ok()
    }
}

/// Pastes OLE clipboard items (e.g. files copied from an MTP phone) into a normal PC folder.
pub fn paste_from_ole_clipboard(hwnd: HWND, dest_dir: PathBuf, cut_hint: bool, notifier: Notifier) {
    let h = hwnd.0 as isize;
    std::thread::spawn(move || unsafe {
        let _com = ComGuard(CoInitializeEx(None, COINIT_APARTMENTTHREADED).is_ok());
        let hwnd = HWND(h as *mut _);
        let r = (|| -> Result<()> {
            let data = windows::Win32::System::Ole::OleGetClipboard()?;
            let is_cut = data_object_is_cut(&data).unwrap_or(cut_hint);
            let fo: IFileOperation = CoCreateInstance(&FileOperation, None, CLSCTX_INPROC_SERVER)?;
            fo.SetOwnerWindow(hwnd)?;
            fo.SetOperationFlags(FOF_ALLOWUNDO | FOF_NOCONFIRMMKDIR)?;
            let dest = item(&dest_dir)?;
            if is_cut {
                fo.MoveItems(&data, &dest)?;
            } else {
                fo.CopyItems(&data, &dest)?;
            }
            fo.PerformOperations()?;
            Ok(())
        })();
        let _ = r;
        notifier.send(Msg::OpDone {
            folders: vec![dest_dir],
        });
    });
}

/// Files on the clipboard and whether they were cut.
pub fn get_clipboard_files(hwnd: HWND) -> Option<(Vec<PathBuf>, bool)> {
    if !clipboard_has_files() || !open_clipboard(hwnd) {
        return None;
    }
    let result = unsafe {
        (|| {
            let h = GetClipboardData(CF_HDROP.0 as u32).ok()?;
            let hdrop = HDROP(h.0);
            let n = DragQueryFileW(hdrop, u32::MAX, None).min(100_000);
            let mut files = Vec::with_capacity(n as usize);
            for i in 0..n {
                let len = DragQueryFileW(hdrop, i, None);
                let mut buf = vec![0u16; len as usize + 1];
                DragQueryFileW(hdrop, i, Some(&mut buf));
                files.push(PathBuf::from(OsString::from_wide(&buf[..len as usize])));
            }
            let mut cut = false;
            if let Ok(he) = GetClipboardData(drop_effect_format()) {
                let hg = HGLOBAL(he.0);
                if GlobalSize(hg) >= std::mem::size_of::<u32>() {
                    let p = GlobalLock(hg) as *const u32;
                    if !p.is_null() {
                        cut = *p & DROPEFFECT_MOVE.0 != 0;
                        let _ = GlobalUnlock(hg);
                    }
                }
            }
            Some((files, cut))
        })()
    };
    unsafe {
        let _ = CloseClipboard();
    }
    result
}

pub fn clear_clipboard(hwnd: HWND) {
    if open_clipboard(hwnd) {
        unsafe {
            let _ = EmptyClipboard();
            let _ = CloseClipboard();
        }
    }
}

// ---- drag & drop --------------------------------------------------------------------------------

/// Starts a shell drag of the given items (drag images, all drop targets, any app). Blocks until
/// the drop finishes; call with no UI state borrowed.
pub fn drag(hwnd: HWND, paths: &[PathBuf]) -> Option<DROPEFFECT> {
    unsafe {
        let arr = item_array(paths).ok()?;
        let data: IDataObject = arr.BindToHandler(None, &BHID_DataObject).ok()?;
        let effect = SHDoDragDrop(
            Some(hwnd),
            &data,
            None,
            DROPEFFECT_COPY | DROPEFFECT_MOVE | DROPEFFECT_LINK,
        )
        .ok()?;
        Some(effect)
    }
}

/// What the window under a drag offers: the folder (or item) to drop onto at a screen point.
pub trait DropHost {
    fn target_at(&self, pt: POINT) -> Option<PathBuf>;
    fn set_drop_highlight(&self, target: Option<&Path>);
    fn dropped(&self);
}

/// Our IDropTarget: forwards everything to the shell's drop target for whatever folder (or file,
/// e.g. an .exe or .zip) is under the cursor, so drops behave exactly like in Explorer.
#[implement(IDropTarget)]
pub struct DropTarget {
    hwnd: HWND,
    host: Box<dyn DropHost>,
    helper: Option<IDropTargetHelper>,
    state: RefCell<DropState>,
}

#[derive(Default)]
struct DropState {
    data: Option<IDataObject>,
    path: Option<PathBuf>,
    target: Option<IDropTarget>,
}

impl DropTarget {
    pub fn new(hwnd: HWND, host: Box<dyn DropHost>) -> DropTarget {
        let helper =
            unsafe { CoCreateInstance(&CLSID_DragDropHelper, None, CLSCTX_INPROC_SERVER).ok() };
        DropTarget {
            hwnd,
            host,
            helper,
            state: RefCell::new(DropState::default()),
        }
    }
}

fn shell_drop_target(hwnd: HWND, path: &Path) -> Option<IDropTarget> {
    unsafe {
        let it = item(path).ok()?;
        let _ = hwnd;
        it.BindToHandler(None, &BHID_SFUIObject).ok()
    }
}

impl DropTarget_Impl {
    /// Switches the delegate when the cursor moves onto a different folder.
    fn retarget(&self, keys: MODIFIERKEYS_FLAGS, pt: &POINTL, effect: *mut DROPEFFECT) {
        if effect.is_null() {
            return;
        }
        let p = POINT { x: pt.x, y: pt.y };
        let path = self.host.target_at(p);
        let mut highlight_update: Option<Option<PathBuf>> = None;
        {
            let mut st = self.state.borrow_mut();
            if st.path != path {
                if let Some(t) = st.target.take() {
                    unsafe {
                        let _ = t.DragLeave();
                    }
                }
                st.path = path.clone();
                if let (Some(path), Some(data)) = (&path, st.data.clone()) {
                    if let Some(t) = shell_drop_target(self.hwnd, path) {
                        let mut e = unsafe { *effect };
                        unsafe {
                            let _ = t.DragEnter(&data, keys, *pt, &mut e);
                        }
                        st.target = Some(t);
                    }
                }
                highlight_update = Some(path);
            }
            unsafe {
                if let Some(t) = &st.target {
                    let _ = t.DragOver(keys, *pt, effect);
                } else {
                    *effect = DROPEFFECT_NONE;
                }
            }
        }
        if let Some(hp) = highlight_update {
            self.host.set_drop_highlight(hp.as_deref());
        }
    }
}

impl IDropTarget_Impl for DropTarget_Impl {
    fn DragEnter(
        &self,
        pdataobj: Ref<'_, IDataObject>,
        grfkeystate: MODIFIERKEYS_FLAGS,
        pt: &POINTL,
        pdweffect: *mut DROPEFFECT,
    ) -> Result<()> {
        if pdweffect.is_null() {
            return Ok(());
        }
        let data = pdataobj.ok()?.clone();
        {
            let mut st = self.state.borrow_mut();
            *st = DropState {
                data: Some(data.clone()),
                ..Default::default()
            };
        }
        let allowed = unsafe { *pdweffect };
        self.retarget(grfkeystate, pt, pdweffect);
        if let Some(h) = &self.helper {
            let p = POINT { x: pt.x, y: pt.y };
            unsafe {
                let _ = h.DragEnter(self.hwnd, &data, &p, *pdweffect);
            }
        }
        let _ = allowed;
        Ok(())
    }

    fn DragOver(
        &self,
        grfkeystate: MODIFIERKEYS_FLAGS,
        pt: &POINTL,
        pdweffect: *mut DROPEFFECT,
    ) -> Result<()> {
        if pdweffect.is_null() {
            return Ok(());
        }
        self.retarget(grfkeystate, pt, pdweffect);
        if let Some(h) = &self.helper {
            let p = POINT { x: pt.x, y: pt.y };
            unsafe {
                let _ = h.DragOver(&p, *pdweffect);
            }
        }
        Ok(())
    }

    fn DragLeave(&self) -> Result<()> {
        let mut st = self.state.borrow_mut();
        if let Some(t) = st.target.take() {
            unsafe {
                let _ = t.DragLeave();
            }
        }
        *st = DropState::default();
        drop(st);
        self.host.set_drop_highlight(None);
        if let Some(h) = &self.helper {
            unsafe {
                let _ = h.DragLeave();
            }
        }
        Ok(())
    }

    fn Drop(
        &self,
        pdataobj: Ref<'_, IDataObject>,
        grfkeystate: MODIFIERKEYS_FLAGS,
        pt: &POINTL,
        pdweffect: *mut DROPEFFECT,
    ) -> Result<()> {
        if pdweffect.is_null() {
            return Ok(());
        }
        self.retarget(grfkeystate, pt, pdweffect);
        let target = self.state.borrow_mut().target.take();
        if let Some(h) = &self.helper {
            if let Ok(data) = pdataobj.ok() {
                let p = POINT { x: pt.x, y: pt.y };
                unsafe {
                    let _ = h.Drop(data, &p, *pdweffect);
                }
            }
        }
        match (target, pdataobj.ok()) {
            (Some(t), Ok(data)) => unsafe {
                let _ = t.Drop(data, grfkeystate, *pt, pdweffect);
            },
            _ => unsafe { *pdweffect = DROPEFFECT_NONE },
        }
        *self.state.borrow_mut() = DropState::default();
        self.host.set_drop_highlight(None);
        self.host.dropped();
        Ok(())
    }
}

pub fn register_drop_target(hwnd: HWND, host: Box<dyn DropHost>) {
    let target: IDropTarget = DropTarget::new(hwnd, host).into();
    unsafe {
        let _ = windows::Win32::System::Ole::RegisterDragDrop(hwnd, &target);
    }
}

// ---- Quick access -------------------------------------------------------------------------------

/// Windows' own Quick access pins (the list File Explorer shows), as (path, display name).
/// Only pinned filesystem folders are returned (not "frequent" ones). None if the shell
/// namespace isn't available, so callers can fall back to the known folders.
pub fn quick_access() -> Option<Vec<(PathBuf, String)>> {
    use windows::Win32::Foundation::PROPERTYKEY;
    use windows::Win32::UI::Shell::PropertiesSystem::PSGetPropertyKeyFromName;
    unsafe {
        let home: IShellItem =
            SHCreateItemFromParsingName(w!("shell:::{679f85cb-0220-4080-b29b-5540cc05aab6}"), None)
                .ok()?;
        let items: IEnumShellItems = home.BindToHandler(None, &BHID_EnumItems).ok()?;
        let mut pinned_key = PROPERTYKEY::default();
        let has_key = PSGetPropertyKeyFromName(w!("System.Home.IsPinned"), &mut pinned_key).is_ok();
        let mut out = Vec::new();
        loop {
            let mut batch: [Option<IShellItem>; 1] = [None];
            let mut fetched = 0u32;
            if items.Next(&mut batch, Some(&mut fetched)).is_err() || fetched == 0 {
                break;
            }
            let Some(it) = batch[0].take() else { break };
            if has_key {
                if let Ok(i2) = it.cast::<IShellItem2>() {
                    if let Ok(pinned) = i2.GetBool(&pinned_key) {
                        if !pinned.as_bool() {
                            continue;
                        }
                    }
                }
            }
            let Ok(p) = it.GetDisplayName(SIGDN_FILESYSPATH) else {
                continue;
            };
            let path = PathBuf::from(OsString::from_wide(p.as_wide()));
            CoTaskMemFree(Some(p.0 as _));
            let name = match it.GetDisplayName(SIGDN_NORMALDISPLAY) {
                Ok(n) => {
                    let s = String::from_utf16_lossy(n.as_wide());
                    CoTaskMemFree(Some(n.0 as _));
                    s
                }
                Err(_) => crate::ui::tab::folder_name(&path),
            };
            if path.is_dir() {
                out.push((path, name));
            }
        }
        Some(out)
    }
}

/// Invokes a canonical shell verb ("pintohome", "unpinfromhome", ...) on a path.
/// On Windows 11, "unpinfromhome" only works reliably on the Quick access / Home namespace
/// item (`shell:::{679f85cb-0220-4080-b29b-5540cc05aab6}`), not on the raw filesystem path.
pub fn invoke_verb(hwnd: HWND, path: &Path, verb: &str) -> bool {
    if verb.eq_ignore_ascii_case("unpinfromhome") && unpin_from_home_namespace(hwnd, path) {
        return true;
    }
    let Ok(arr) = item_array(&[path.to_path_buf()]) else {
        return false;
    };
    unsafe {
        let Ok(cm) = arr.BindToHandler::<_, IContextMenu>(None, &BHID_SFUIObject) else {
            return false;
        };
        if let Ok(menu) = CreatePopupMenu() {
            let _ = cm.QueryContextMenu(menu, 0, 1, SHELL_LAST, CMF_NORMAL);
            let _ = DestroyMenu(menu);
        }
        let mut verb_a = verb.as_bytes().to_vec();
        verb_a.push(0);
        let verb_w = wide(verb);
        let info = CMINVOKECOMMANDINFOEX {
            cbSize: std::mem::size_of::<CMINVOKECOMMANDINFOEX>() as u32,
            fMask: SEE_MASK_UNICODE | SEE_MASK_FLAG_NO_UI,
            hwnd,
            lpVerb: PCSTR(verb_a.as_ptr()),
            lpVerbW: PCWSTR(verb_w.as_ptr()),
            nShow: SW_SHOWNORMAL.0,
            ..Default::default()
        };
        cm.InvokeCommand(&info as *const _ as *const CMINVOKECOMMANDINFO)
            .is_ok()
    }
}

fn unpin_from_home_namespace(hwnd: HWND, target: &Path) -> bool {
    let target_key = crate::platform::folder_key(target);
    unsafe {
        let Ok(home) = SHCreateItemFromParsingName::<_, _, IShellItem>(
            w!("shell:::{679f85cb-0220-4080-b29b-5540cc05aab6}"),
            None,
        ) else {
            return false;
        };
        let Ok(items) = home.BindToHandler::<_, IEnumShellItems>(None, &BHID_EnumItems) else {
            return false;
        };
        loop {
            let mut batch: [Option<IShellItem>; 1] = [None];
            let mut fetched = 0u32;
            if items.Next(&mut batch, Some(&mut fetched)).is_err() || fetched == 0 {
                break;
            }
            let Some(it) = batch[0].take() else { break };
            let Ok(p) = it.GetDisplayName(SIGDN_FILESYSPATH) else {
                continue;
            };
            let item_path = PathBuf::from(OsString::from_wide(p.as_wide()));
            CoTaskMemFree(Some(p.0 as _));
            if crate::platform::folder_key(&item_path) != target_key {
                continue;
            }
            let Ok(cm) = it.BindToHandler::<_, IContextMenu>(None, &BHID_SFUIObject) else {
                continue;
            };
            let Ok(menu) = CreatePopupMenu() else {
                continue;
            };
            let _ = cm.QueryContextMenu(menu, 0, 1, SHELL_LAST, CMF_NORMAL | CMF_EXPLORE);
            // Look up the menu command id matching canonical verb "unpinfromhome" or label "Unpin...".
            let mut chosen_id: Option<u32> = None;
            let count = GetMenuItemCount(Some(menu));
            for idx in 0..count {
                let id = GetMenuItemID(menu, idx);
                if id == u32::MAX || id == 0 {
                    continue;
                }
                let verb = verb_of(&cm, id - 1);
                if verb == "unpinfromhome" {
                    chosen_id = Some(id - 1);
                    break;
                }
                let mut label_buf = [0u16; 128];
                let len = GetMenuStringW(menu, id, Some(&mut label_buf), MF_BYCOMMAND);
                if len > 0 {
                    let lbl = crate::platform::from_wide(&label_buf[..len as usize]).to_lowercase();
                    if lbl.contains("unpin") {
                        chosen_id = Some(id - 1);
                        break;
                    }
                }
            }
            let ok = if let Some(cmd_id) = chosen_id {
                let info = CMINVOKECOMMANDINFOEX {
                    cbSize: std::mem::size_of::<CMINVOKECOMMANDINFOEX>() as u32,
                    fMask: SEE_MASK_UNICODE | SEE_MASK_FLAG_NO_UI,
                    hwnd,
                    lpVerb: PCSTR(cmd_id as usize as *const u8),
                    lpVerbW: PCWSTR(cmd_id as usize as *const u16),
                    nShow: SW_SHOWNORMAL.0,
                    ..Default::default()
                };
                cm.InvokeCommand(&info as *const _ as *const CMINVOKECOMMANDINFO)
                    .is_ok()
            } else {
                let info = CMINVOKECOMMANDINFOEX {
                    cbSize: std::mem::size_of::<CMINVOKECOMMANDINFOEX>() as u32,
                    fMask: SEE_MASK_UNICODE | SEE_MASK_FLAG_NO_UI,
                    hwnd,
                    lpVerb: PCSTR(c"unpinfromhome".as_ptr() as *const u8),
                    lpVerbW: w!("unpinfromhome"),
                    nShow: SW_SHOWNORMAL.0,
                    ..Default::default()
                };
                cm.InvokeCommand(&info as *const _ as *const CMINVOKECOMMANDINFO)
                    .is_ok()
            };
            let _ = DestroyMenu(menu);
            if ok {
                SHChangeNotify(SHCNE_UPDATEDIR, SHCNF_PATHW, None, None);
                return true;
            }
        }
    }
    false
}

// ---- portable devices (MTP / WPD / virtual This PC namespace items) ---------------------------

pub const THIS_PC_PARSING: &str = "::{20D04FE0-3AEA-1069-A2D8-08002B30309D}";

/// What the address box of File Explorer shows for a phone: `This PC\Pixel 8\DCIM`. Typed or pasted
/// here, that text is turned into a path the shell can parse.
///
/// WHY. Windows parses those words nowhere else. `This PC` is the display name of a namespace folder,
/// not a directory, so the text is not a path: `SHCreateItemFromParsingName` on it finds nothing, and
/// a plain `PathBuf` of it resolves against the current directory. glint (`shell::device::from_explorer`)
/// takes the same text, "as File Explorer shows a path out of a phone, which is what a user pastes" —
/// and it keeps the segment Windows itself shows, because the parsing name is asked to start at This PC
/// with a segment that must not be dropped.
///
/// HOW. `This PC\` and `Computer\` are English, which covers an English system without this app having
/// to know its language at compile time; the display name of the Computer folder covers every other
/// one. Slashes are made backslashes, since a path copied out of Explorer's box has them (glint notes
/// the same for Windows).
pub fn device_path_from_text(text: &str) -> Option<String> {
    rewrite_device_text(text, computer_display_name())
}

/// [`device_path_from_text`] with the display name given, so the rule is testable without a shell.
fn rewrite_device_text(text: &str, display: Option<&str>) -> Option<String> {
    let text = text.trim().trim_matches('"').replace('/', "\\");
    let (head, rest) = text.split_once('\\')?;
    let head = head.trim();
    let is_this_pc = head.eq_ignore_ascii_case("this pc")
        || head.eq_ignore_ascii_case("computer")
        || display.is_some_and(|d| d.eq_ignore_ascii_case(head));
    if !is_this_pc || rest.trim().is_empty() {
        return None;
    }
    Some(format!("{THIS_PC_PARSING}\\{}", rest.trim()))
}

/// The name Windows shows for This PC in the user's own language, asked once.
fn computer_display_name() -> Option<&'static str> {
    static N: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    N.get_or_init(|| {
        let form = wide("shell:::{20D04FE0-3AEA-1069-A2D8-08002B30309D}");
        unsafe {
            SHCreateItemFromParsingName::<_, _, IShellItem>(PCWSTR(form.as_ptr()), None)
                .ok()
                .and_then(|it| item_display_name(&it, SIGDN_NORMALDISPLAY))
        }
    })
    .as_deref()
}

#[derive(Default)]
struct ShellMetaCache {
    names: std::collections::HashMap<String, String>,
    parents: std::collections::HashMap<String, Option<String>>,
    icons: std::collections::HashMap<String, i32>,
    /// Exact binary PIDLs from enumeration — required because Windows WPD/MTP fails
    /// `SHCreateItemFromParsingName` on deep `SID-{...}` and child object paths.
    pidls: std::collections::HashMap<String, Vec<u8>>,
}

/// Drop everything remembered about shell devices and shell paths.
///
/// WHY. Windows fires the device message as soon as a phone's driver runs, and what the shell said
/// about that phone before then — its names, and above all the exact PIDLs cached at
/// [`ShellMetaCache::pidls`] because WPD refuses to re-parse them — belongs to the device that was
/// unplugged. An MTP phone numbers its files afresh each time it connects (`System.ItemName` is
/// assigned by the device, not by a directory), so a PIDL kept from the old session points at a
/// different object, or at nothing. glint's `shell::device::forget()` is called for exactly this on
/// every plug-in and removal: "drop what is remembered about a device, as much of it goes stale as
/// the phone comes and goes, and a phone may number its files anew".
///
/// Nothing but a re-query is lost: the maps fill again the next time a shell path is looked at. The
/// one thing kept is nothing here — no shell object outlives this cache.
pub fn forget_devices() {
    let mut c = match shell_meta().lock() {
        Ok(c) => c,
        Err(e) => e.into_inner(),
    };
    c.names.clear();
    c.parents.clear();
    c.icons.clear();
    c.pidls.clear();
}

fn shell_meta() -> &'static std::sync::Mutex<ShellMetaCache> {
    static C: std::sync::OnceLock<std::sync::Mutex<ShellMetaCache>> = std::sync::OnceLock::new();
    C.get_or_init(Default::default)
}

unsafe fn pidl_to_bytes(pidl: *const ITEMIDLIST) -> Vec<u8> {
    if pidl.is_null() {
        return Vec::new();
    }
    let mut cur = pidl as *const u8;
    let mut total = 0usize;
    loop {
        let cb = u16::from_le_bytes([*cur, *cur.add(1)]) as usize;
        if cb == 0 {
            total += 2;
            break;
        }
        if cb < 2 || total + cb > 65_536 {
            return Vec::new();
        }
        total += cb;
        cur = cur.add(cb);
    }
    std::slice::from_raw_parts(pidl as *const u8, total).to_vec()
}

fn cached_shell_pidl(parsing: &str) -> Option<Vec<u8>> {
    shell_meta()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .pidls
        .get(parsing)
        .cloned()
}

/// Resolves an `IShellItem` from a shell parsing path, preferring the cached exact PIDL
/// so MTP/WPD storage volumes (`SID-{...}`) and nested phone folders always bind reliably.
fn resolve_shell_item(parsing: &str) -> std::result::Result<IShellItem, ()> {
    unsafe {
        if let Some(bytes) = cached_shell_pidl(parsing) {
            if let Ok(it) =
                SHCreateItemFromIDList::<IShellItem>(bytes.as_ptr() as *const ITEMIDLIST)
            {
                return Ok(it);
            }
        }
        let pw = wide(parsing);
        SHCreateItemFromParsingName::<_, _, IShellItem>(PCWSTR(pw.as_ptr()), None).map_err(|_| ())
    }
}

/// True for Windows Shell namespace parsing paths (such as MTP phones under This PC).
pub fn is_shell_path(p: &Path) -> bool {
    let s = p.to_string_lossy();
    s.starts_with("::")
}

/// True when `parsing` refers to the This PC root namespace.
pub fn is_this_pc_parsing(parsing: &str) -> bool {
    parsing.eq_ignore_ascii_case(THIS_PC_PARSING)
}

fn cache_shell_meta(
    parsing: &str,
    name: &str,
    parent: Option<String>,
    icon: i32,
    pidl: Option<Vec<u8>>,
) {
    let mut c = shell_meta().lock().unwrap_or_else(|e| e.into_inner());
    if !name.is_empty() {
        c.names.insert(parsing.to_string(), name.to_string());
    }
    c.parents.insert(parsing.to_string(), parent);
    if icon >= 0 {
        c.icons.insert(parsing.to_string(), icon);
    }
    if let Some(b) = pidl {
        if !b.is_empty() {
            c.pidls.insert(parsing.to_string(), b);
        }
    }
}

fn item_display_name(it: &IShellItem, form: SIGDN) -> Option<String> {
    unsafe {
        let p = it.GetDisplayName(form).ok()?;
        let s = String::from_utf16_lossy(p.as_wide());
        CoTaskMemFree(Some(p.0 as _));
        Some(s)
    }
}

fn item_pidl_icon_type(it: &IShellItem) -> (i32, String, Option<Vec<u8>>) {
    use windows::Win32::Storage::FileSystem::FILE_FLAGS_AND_ATTRIBUTES;
    unsafe {
        let Ok(pidl) = SHGetIDListFromObject(it) else {
            return (crate::icons::folder_icon(), String::new(), None);
        };
        let bytes = pidl_to_bytes(pidl);
        let mut sfi = SHFILEINFOW::default();
        let ok = SHGetFileInfoW(
            PCWSTR(pidl as *const u16),
            FILE_FLAGS_AND_ATTRIBUTES(0),
            Some(&mut sfi),
            std::mem::size_of::<SHFILEINFOW>() as u32,
            SHGFI_PIDL | SHGFI_SYSICONINDEX | SHGFI_TYPENAME,
        );
        CoTaskMemFree(Some(pidl as _));
        let pidl_opt = (!bytes.is_empty()).then_some(bytes);
        if ok != 0 {
            let ty = crate::platform::from_wide(&sfi.szTypeName);
            (sfi.iIcon, ty, pidl_opt)
        } else {
            (crate::icons::folder_icon(), String::new(), pidl_opt)
        }
    }
}

fn item_storage_space(it: &IShellItem) -> Option<(u64, u64)> {
    use windows::Win32::Foundation::PROPERTYKEY;
    use windows::Win32::UI::Shell::PropertiesSystem::PSGetPropertyKeyFromName;
    unsafe {
        let i2: IShellItem2 = it.cast().ok()?;
        let mut cap_key = PROPERTYKEY::default();
        let mut free_key = PROPERTYKEY::default();
        if PSGetPropertyKeyFromName(w!("System.Capacity"), &mut cap_key).is_err()
            || PSGetPropertyKeyFromName(w!("System.FreeSpace"), &mut free_key).is_err()
        {
            return None;
        }
        let total = i2.GetUInt64(&cap_key).ok()?;
        if total == 0 {
            return None;
        }
        let free = i2.GetUInt64(&free_key).unwrap_or(0).min(total);
        Some((total, free))
    }
}

fn item_size_and_mtime(it: &IShellItem) -> (u64, u64) {
    use windows::Win32::Foundation::PROPERTYKEY;
    use windows::Win32::UI::Shell::PropertiesSystem::PSGetPropertyKeyFromName;
    unsafe {
        let Ok(i2) = it.cast::<IShellItem2>() else {
            return (0, 0);
        };
        let mut sz_key = PROPERTYKEY::default();
        let size = if PSGetPropertyKeyFromName(w!("System.Size"), &mut sz_key).is_ok() {
            i2.GetUInt64(&sz_key).unwrap_or(0)
        } else {
            0
        };
        let mut dt_key = PROPERTYKEY::default();
        let mtime = if PSGetPropertyKeyFromName(w!("System.DateModified"), &mut dt_key).is_ok() {
            match i2.GetFileTime(&dt_key) {
                Ok(ft) => {
                    let v = (ft.dwHighDateTime as u64) << 32 | ft.dwLowDateTime as u64;
                    // MTP often reports 1899-12-30 (or 0) for folders/items without timestamps.
                    if v < 94_354_848_000_000_000 {
                        0
                    } else {
                        v
                    }
                }
                Err(_) => 0,
            }
        } else {
            0
        };
        (size, mtime)
    }
}

/// Whether a shell row is a volume Windows would report a capacity for. Both references ask only
/// where Windows keeps the number: `rf-win/src/drives.rs` reads it from a drive root, `glint-win`'s
/// `shell::device` from a device's storage entry — the rows This PC lists, and the `SID-{…}` rows under
/// a phone. Nothing else: a namespace path carries its ancestors, so `…\SID-{…}-Phone\DCIM` looks like a
/// storage entry to a substring test while it is a directory, and a directory of the Recycle Bin is one
/// too — which is what made every deleted folder report the capacity of its drive (449 GB where Explorer
/// says the size it had when it was recycled), however gladly the property system answers
/// `System.Capacity` for any folder on a disk.
fn reports_volume(parent: Option<&str>, parsing: &str) -> bool {
    let name = parsing.rsplit('\\').next().unwrap_or_default();
    match parent {
        // listed by `list_portable_devices`, which asks for the children of This PC itself
        None => true,
        Some(p) => is_this_pc_parsing(p) || name.starts_with("SID-"),
    }
}

fn entry_from_shell_item(
    it: &IShellItem,
    parent_parsing: Option<String>,
    require_namespace_path: bool,
) -> Option<crate::fs::Entry> {
    use windows::Win32::Storage::FileSystem::FILE_ATTRIBUTE_DIRECTORY;
    use windows::Win32::System::SystemServices::{
        SFGAO_FOLDER, SFGAO_HIDDEN, SFGAO_NONENUMERATED, SFGAO_STREAM,
    };
    unsafe {
        let mask = SFGAO_FOLDER | SFGAO_STREAM | SFGAO_HIDDEN | SFGAO_NONENUMERATED;
        let attrs = it.GetAttributes(mask).unwrap_or_default();
        if attrs.0 & SFGAO_NONENUMERATED.0 != 0 {
            return None;
        }
        let parsing = item_display_name(it, SIGDN_DESKTOPABSOLUTEPARSING)?;
        if require_namespace_path && !parsing.starts_with("::") {
            return None;
        }
        // The Recycle Bin hands back an item's *full original path* as its normal display name - the
        // same thing rustyfiles strips in `read_item` - while Explorer's bin shows the file name. A
        // shell display name never legally contains a backslash, so taking the last component leaves
        // every other folder listed through here exactly as it was.
        let raw = item_display_name(it, SIGDN_NORMALDISPLAY).unwrap_or_else(|| parsing.clone());
        let name: String = raw
            .rsplit('\\')
            .next()
            .filter(|s| !s.is_empty())
            .unwrap_or(&raw)
            .to_string();
        let is_dir = (attrs.0 & SFGAO_FOLDER.0 != 0) && (attrs.0 & SFGAO_STREAM.0 == 0);
        let (icon, mut type_name, pidl_bytes) = item_pidl_icon_type(it);
        if type_name.is_empty() {
            type_name = if is_dir {
                "File folder".into()
            } else {
                "File".into()
            };
        }
        // `System.Capacity` is a volume's property, but the property system answers it for ANY folder
        // on a disk with the capacity of that disk — so asking every folder is what made a deleted
        // folder in the Recycle Bin report 449 GB where Explorer says the size it had when it was
        // recycled. Only the rows that are volumes get the ask: This PC's own children, and the storage
        // entries under a device (the `SID-{…}` form), which is where Explorer writes "x GB free of y GB".
        let volume = reports_volume(parent_parsing.as_deref(), &parsing);
        let drive = if is_dir && volume {
            item_storage_space(it)
        } else {
            None
        };
        let (raw_size, modified) = item_size_and_mtime(it);
        let size = drive.map(|(t, _)| t).unwrap_or(raw_size);
        let ext = if is_dir {
            String::new()
        } else {
            match name.rfind('.') {
                Some(i) if i > 0 || name.len() > 1 => name[i..].to_lowercase(),
                _ => String::new(),
            }
        };
        cache_shell_meta(&parsing, &name, parent_parsing, icon, pidl_bytes);
        let fs_attrs = if is_dir {
            FILE_ATTRIBUTE_DIRECTORY.0
        } else {
            0
        } | if attrs.0 & SFGAO_HIDDEN.0 != 0 {
            windows::Win32::Storage::FileSystem::FILE_ATTRIBUTE_HIDDEN.0
        } else {
            0
        };
        Some(crate::fs::Entry {
            name,
            path: PathBuf::from(parsing),
            is_dir,
            size,
            size_known: !is_dir || drive.is_some() || size > 0,
            modified,
            attrs: fs_attrs,
            type_name: type_name.into(),
            icon,
            is_admin: false,
            aspect: 1.55,
            thumb: crate::fs::Thumb::Unknown,
            drive,
            ext,
        })
    }
}

/// Whether a device name is really the debug file of a driver, which is what Windows falls back to
/// for a device it cannot name (glint: "This pc does not show such a device, as it has no name: it
/// gives the file of symbols of the driver that owns it instead").
fn named_like_a_debug_file(name: &str) -> bool {
    std::path::Path::new(name)
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("pdb"))
}

/// Non-filesystem devices under This PC (MTP phones, PTP cameras, tablets, etc.).
pub fn list_portable_devices() -> Vec<crate::fs::Entry> {
    use windows::Win32::System::SystemServices::SFGAO_FILESYSTEM;
    unsafe {
        let Ok(pc) = SHCreateItemFromParsingName::<_, _, IShellItem>(
            w!("shell:::{20D04FE0-3AEA-1069-A2D8-08002B30309D}"),
            None,
        ) else {
            return Vec::new();
        };
        let Ok(items) = pc.BindToHandler::<_, IEnumShellItems>(None, &BHID_EnumItems) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        loop {
            let mut batch: [Option<IShellItem>; 1] = [None];
            let mut fetched = 0u32;
            if items.Next(&mut batch, Some(&mut fetched)).is_err() || fetched == 0 {
                break;
            }
            let Some(it) = batch[0].take() else { break };
            let attrs = it.GetAttributes(SFGAO_FILESYSTEM).unwrap_or_default();
            // Skip normal drive letters (C:\, D:\, ...) — those come from GetLogicalDrives.
            if attrs.0 & SFGAO_FILESYSTEM.0 != 0 {
                continue;
            }
            if let Some(entry) = entry_from_shell_item(&it, None, true) {
                // glint's `is_hidden_device`: a device Windows never named is shown by This PC as a
                // debug file of the driver that owns it — "System.pdb" — because that is the string the
                // driver answered with. Explorer leaves those out, and so do we.
                if !entry.hidden() && !named_like_a_debug_file(&entry.name) {
                    out.push(entry);
                }
            }
        }
        out
    }
}

/// Lists children of a virtual shell folder (portable device, storage volume, or subfolder).
pub fn list_shell_folder(
    parsing: &str,
    cancel: &std::sync::atomic::AtomicBool,
) -> std::result::Result<Vec<crate::fs::Entry>, String> {
    unsafe {
        let folder = resolve_shell_item(parsing)
            .map_err(|_| "This device is no longer available.".to_string())?;
        // Ensure the folder itself is cached with its real name/icon/parent/pidl.
        let self_name = item_display_name(&folder, SIGDN_NORMALDISPLAY).unwrap_or_default();
        let self_parent = folder
            .GetParent()
            .ok()
            .and_then(|p| item_display_name(&p, SIGDN_DESKTOPABSOLUTEPARSING))
            .filter(|s| !is_this_pc_parsing(s) && s.starts_with("::"));
        let (self_icon, _, self_pidl) = item_pidl_icon_type(&folder);
        cache_shell_meta(parsing, &self_name, self_parent, self_icon, self_pidl);

        let items = folder
            .BindToHandler::<_, IEnumShellItems>(None, &BHID_EnumItems)
            .map_err(|_| "This device cannot be opened right now. Make sure it is unlocked and set to File Transfer mode.".to_string())?;
        let mut out = Vec::new();
        loop {
            if cancel.load(std::sync::atomic::Ordering::Relaxed) {
                break;
            }
            let mut batch: [Option<IShellItem>; 1] = [None];
            let mut fetched = 0u32;
            if items.Next(&mut batch, Some(&mut fetched)).is_err() || fetched == 0 {
                break;
            }
            let Some(it) = batch[0].take() else { break };
            if let Some(entry) = entry_from_shell_item(&it, Some(parsing.to_string()), true) {
                out.push(entry);
            }
        }
        Ok(out)
    }
}

/// The system Recycle Bin, as the shell namespace folder Explorer itself shows. Deleting with
/// `IFileOperation` + `FOF_ALLOWUNDO` and reading this folder back means both applications look at
/// and change the same per-drive `$RECYCLE.BIN` store, with the same metadata and quota.
pub const RECYCLE_BIN_PARSING: &str = r"::{645ff040-5081-101b-9f08-00aa002f9456}";

/// Lists the system Recycle Bin and, in the same pass, where each item came from and when it was
/// deleted. One enumeration only: the Folder column is filled from this result, never by a second
/// query.
pub fn list_recycle_bin(
    cancel: &std::sync::atomic::AtomicBool,
) -> std::result::Result<
    (
        Vec<crate::fs::Entry>,
        std::collections::HashMap<PathBuf, String>,
    ),
    String,
> {
    use windows::Win32::Foundation::PROPERTYKEY;
    use windows::Win32::UI::Shell::PropertiesSystem::PSGetPropertyKeyFromName;
    let mut out: Vec<crate::fs::Entry> = Vec::new();
    let mut origins: std::collections::HashMap<PathBuf, String> = std::collections::HashMap::new();
    let mut skipped = 0usize;
    unsafe {
        // This is called straight from a listing thread, which has no COM apartment of its own.
        // Without it every shell call below fails and the bin simply looks empty - the items are
        // still in Windows' bin, so nothing else hints that anything went wrong.
        let _com = ComGuard(CoInitializeEx(None, COINIT_APARTMENTTHREADED).is_ok());
        let folder = bin_folder_item()?;
        // `BHID_EnumItems` is the handler this file uses for every other shell folder, and the
        // Recycle Bin does not implement it: the view reported "would not hand over its item list"
        // while Explorer listed the same items. The documented enumeration of the bin - the one
        // Explorer itself uses - walks `IShellFolder::EnumObjects` over child PIDLs, so try the fast
        // handler and fall back to the documented one instead of giving up on the first refusal.
        let mut children: Vec<IShellItem> = Vec::new();
        let mut why = String::new();
        match folder.BindToHandler::<_, IEnumShellItems>(None, &BHID_EnumItems) {
            Ok(items) => loop {
                if cancel.load(std::sync::atomic::Ordering::Relaxed) {
                    break;
                }
                let mut batch: [Option<IShellItem>; 1] = [None];
                let mut fetched = 0u32;
                if items.Next(&mut batch, Some(&mut fetched)).is_err() || fetched == 0 {
                    break;
                }
                match batch[0].take() {
                    Some(it) => children.push(it),
                    None => break,
                }
            },
            Err(e) => why = format!("BHID_EnumItems 0x{:08X}", e.code().0 as u32),
        }
        // `children.is_empty()` alone cannot tell an empty bin from a refused enumeration, so the
        // disk read only has to confirm the same emptiness; it never duplicates a listed item.
        if children.is_empty() {
            match bin_children() {
                Ok(v) => children = v,
                Err(e) => {
                    // Both shell routes refused. Read the per-drive bin folders directly before
                    // reporting anything: an empty view while Explorer lists the same items is the
                    // failure this has to end.
                    let (disk, unread) = bin_entries_fallback(cancel, &mut origins);
                    if !disk.is_empty() {
                        return Ok((disk, origins));
                    }
                    let mut detail = e;
                    if unread > 0 {
                        detail.push_str(&format!(", and {unread} bin folder(s) could not be read"));
                    }
                    let why = if why.is_empty() {
                        detail
                    } else {
                        format!("{why}; {detail}")
                    };
                    return Err(format!("Recycle Bin: Windows would not list it ({why})."));
                }
            }
        }
        // Canonical names, resolved by the shell itself: no hardcoded property GUIDs to get wrong.
        let mut from_key = PROPERTYKEY::default();
        let have_from =
            PSGetPropertyKeyFromName(w!("System.Recycle.DeletedFrom"), &mut from_key).is_ok();
        let mut date_key = PROPERTYKEY::default();
        let have_date =
            PSGetPropertyKeyFromName(w!("System.Recycle.DateDeleted"), &mut date_key).is_ok();
        for it in children {
            if cancel.load(std::sync::atomic::Ordering::Relaxed) {
                break;
            }
            // The bin reports its children however it likes - a `::{...}\$R...` namespace path or a
            // real `C:\$Recycle.Bin\...` path - and dropping either one silently is what made the
            // view look empty while Explorer listed the same items.
            let Some(mut entry) =
                entry_from_shell_item(&it, Some(RECYCLE_BIN_PARSING.to_string()), false)
            else {
                skipped += 1;
                continue;
            };
            if let Ok(i2) = it.cast::<IShellItem2>() {
                if have_from {
                    if let Ok(p) = i2.GetString(&from_key) {
                        let origin = String::from_utf16_lossy(p.as_wide());
                        CoTaskMemFree(Some(p.0 as _));
                        if !origin.trim().is_empty() {
                            origins.insert(entry.path.clone(), origin);
                        }
                    }
                }
                if have_date {
                    // Explorer's bin sorts and labels by the deletion time, not the old
                    // last-write time, so the Details view has to agree with it.
                    if let Ok(ft) = i2.GetFileTime(&date_key) {
                        let v = ((ft.dwHighDateTime as u64) << 32) | ft.dwLowDateTime as u64;
                        if v != 0 {
                            entry.modified = v;
                        }
                    }
                }
            }
            out.push(entry);
        }
    }
    if out.is_empty() {
        // Nothing came of the shell routes, whether they refused or agreed the bin is empty. Ask the
        // drives directly before showing an empty bin: rustyfiles cross-checks the shell's answer the
        // same way, and an empty view over items Explorer lists is the failure this app keeps hitting.
        let (disk, _) = bin_entries_fallback(cancel, &mut origins);
        if !disk.is_empty() {
            return Ok((disk, origins));
        }
    }
    if out.is_empty() && skipped > 0 {
        return Err(format!(
            "Recycle Bin: Windows reported {skipped} item(s) but none could be read."
        ));
    }
    Ok((out, origins))
}

/// What a `$I…` record says about its item: the size it had when recycled (a folder's is everything
/// that was inside it), the deletion time as a FILETIME, and the full path it was deleted from.
/// Windows writes version 1 (Vista to 8.1) with the path in a fixed 260-character field and version 2
/// (10 onwards) with its length first - the two layouts both reference file managers read.
struct BinRecord {
    size: u64,
    deleted: u64,
    original: String,
}

fn bin_record(bytes: &[u8]) -> Option<BinRecord> {
    let word = |at: usize| Some(u64::from_le_bytes(bytes.get(at..at + 8)?.try_into().ok()?));
    let version = word(0)?;
    let size = word(8)?;
    let deleted = word(16)?;
    let units: &[u8] = match version {
        2 => {
            let n = u32::from_le_bytes(bytes.get(24..28)?.try_into().ok()?) as usize;
            bytes.get(28..28usize.checked_add(n.checked_mul(2)?)?)?
        }
        1 => bytes.get(24..24 + 260 * 2)?,
        _ => return None,
    };
    let wide: Vec<u16> = units
        .chunks_exact(2)
        .map(|c| u16::from_le_bytes([c[0], c[1]]))
        .collect();
    let end = wide.iter().position(|&u| u == 0).unwrap_or(wide.len());
    let original = String::from_utf16_lossy(&wide[..end]);
    (!original.is_empty()).then_some(BinRecord {
        size,
        deleted,
        original,
    })
}

/// A record's path as the bin should show it: (the folder it came from, the item's own name). A drive
/// root keeps its backslash, since the folder a root item came from reads as `D:\`, not `D:`.
fn bin_split(original: &str) -> (String, String) {
    match original.rsplit_once('\\') {
        Some((folder, name)) => (
            if folder.ends_with(':') {
                format!("{folder}\\")
            } else {
                folder.to_string()
            },
            name.to_string(),
        ),
        None => (String::new(), original.to_string()),
    }
}

/// The bin read straight from disk - how rustyfiles checks the shell's answer - for when the shell
/// gives nothing: each drive's `$Recycle.Bin`, every `$R…` payload named from the `$I…` record beside
/// it. FAT, FAT32 and exFAT keep their records in the bin's own root, with no per-account folders,
/// while NTFS and ReFS put them under the account's `<SID>` folder, so both are read. Other accounts'
/// folders answer "access denied" without elevation, so none of their items are picked up. Size and
/// date come from the record: a folder's size is what it held, and the bin orders by deletion, not by
/// the old write time.
fn bin_entries_fallback(
    cancel: &std::sync::atomic::AtomicBool,
    origins: &mut std::collections::HashMap<PathBuf, String>,
) -> (Vec<crate::fs::Entry>, usize) {
    let mut out = Vec::new();
    let mut unread = 0usize;
    for root in drive_roots() {
        if cancel.load(std::sync::atomic::Ordering::Relaxed) {
            break;
        }
        let bin = PathBuf::from(format!("{root}$Recycle.Bin"));
        // A drive with no bin folder is not a failure worth reporting.
        let Ok(top) = std::fs::read_dir(&bin) else {
            continue;
        };
        let mut dirs = vec![bin.clone()];
        dirs.extend(top.flatten().map(|e| e.path()).filter(|p| p.is_dir()));
        for dir in dirs {
            let entries = match crate::fs::list_dir(&dir, cancel) {
                Ok(v) => v,
                // Kept separate from "empty", so a drive that could not be read cannot be reported
                // as a bin that holds nothing.
                Err(_) => {
                    unread += 1;
                    continue;
                }
            };
            for mut e in entries {
                let Some(rest) = e
                    .name
                    .strip_prefix("$R")
                    .or_else(|| e.name.strip_prefix("$r"))
                else {
                    continue; // `$I…` records and desktop.ini are not items
                };
                if let Some(rec) = std::fs::read(dir.join(format!("$I{rest}")))
                    .ok()
                    .and_then(|b| bin_record(&b))
                {
                    let (folder, real) = bin_split(&rec.original);
                    if !real.is_empty() {
                        e.name = real;
                    }
                    if !folder.is_empty() {
                        origins.insert(e.path.clone(), folder);
                    }
                    if rec.size != 0 {
                        e.size = rec.size;
                        e.size_known = true;
                    }
                    if rec.deleted != 0 {
                        // FILETIME ticks, the encoding the shell route stores for Date deleted.
                        e.modified = rec.deleted;
                    }
                }
                out.push(e);
            }
        }
    }
    (out, unread)
}

/// Drive roots to look for a bin on, from the filesystem layer's drive list (fixed and removable
/// alike - a stick's bin holds items too, and exFAT sticks are where the no-SID layout shows up).
fn drive_roots() -> Vec<String> {
    crate::fs::list_this_pc()
        .into_iter()
        .filter(|e| e.drive.is_some())
        .map(|e| e.path.display().to_string())
        .map(|mut p| {
            if !p.ends_with('\\') {
                p.push('\\');
            }
            p
        })
        .collect()
}

/// Has the desktop's Recycle Bin icon switch between its full and empty pictures. Glint calls this
/// because Windows does not do it for items another program recycled or restored, and `SHChangeNotify`
/// does not either; the function is undocumented, so it is looked up rather than linked, and a system
/// without it simply keeps the icon it had.
pub fn update_bin_icon() {
    type Update = unsafe extern "system" fn();
    unsafe {
        let found = GetModuleHandleW(w!("shell32.dll"))
            .ok()
            .and_then(|shell| GetProcAddress(shell, s!("SHUpdateRecycleBinIcon")));
        if let Some(addr) = found {
            // FARPROC is `Option<unsafe extern "system" fn() -> isize>`; the real function takes
            // nothing and returns nothing, so it is rebound to its actual shape before the call.
            let update: Update = std::mem::transmute(addr);
            update();
        }
    }
}

/// How much the Recycle Bin holds - (items, bytes) - as Windows counts it across every drive, or
/// `None` when it will not say. Both reference file managers re-query after emptying, because
/// `SHEmptyRecycleBinW` answers with an error of its own when the bin was empty already: what is left
/// is what says how the run went, not the return code.
pub fn recycle_bin_held() -> Option<(u64, u64)> {
    unsafe {
        let mut info = SHQUERYRBINFO::default();
        info.cbSize = std::mem::size_of::<SHQUERYRBINFO>() as u32;
        SHQueryRecycleBinW(PCWSTR::null(), &mut info).ok()?;
        Some((info.i64NumItems.max(0) as u64, info.i64Size.max(0) as u64))
    }
}

/// The bin folder's own absolute PIDL: the known-folder id first, its parsing name second. Free the
/// result with `CoTaskMemFree` - it comes from the task allocator, as in both reference file managers.
fn bin_absolute_pidl() -> std::result::Result<*mut ITEMIDLIST, String> {
    unsafe {
        if let Ok(p) =
            SHGetKnownFolderIDList(&FOLDERID_RecycleBinFolder, KF_FLAG_DEFAULT.0 as u32, None)
        {
            return Ok(p);
        }
        for form in [
            r"shell:::{B7534046-3ECB-4C18-BE4E-64CD4CB7D6AC}",
            RECYCLE_BIN_PARSING,
        ] {
            let pw = wide(form);
            let mut p: *mut ITEMIDLIST = std::ptr::null_mut();
            if SHParseDisplayName(PCWSTR(pw.as_ptr()), None, &mut p, 0, None).is_ok()
                && !p.is_null()
            {
                return Ok(p);
            }
        }
        Err("no PIDL for the bin folder".to_string())
    }
}

/// Children of the Recycle Bin through the classic `IShellFolder::EnumObjects` route.
///
/// The folder comes from `SHBindToObject(None, pidl, None)` - binding an absolute PIDL with no parent
/// folder, which is how rustyfiles reaches the bin's `IShellFolder` and does not depend on the item
/// exposing any handler. Each child PIDL the enumerator returns is relative, so it is combined with
/// the folder PIDL and turned back into an `IShellItem`, keeping icons, properties, verbs and the
/// Folder column on the same code path as every other listing.
fn bin_children() -> std::result::Result<Vec<IShellItem>, String> {
    unsafe {
        let abs = bin_absolute_pidl()?;
        let free = |p: *mut ITEMIDLIST| CoTaskMemFree(Some(p as _));
        let sf: IShellFolder =
            match SHBindToObject::<_, _, IShellFolder>(None, abs as *const ITEMIDLIST, None) {
                Ok(sf) => sf,
                Err(e) => {
                    free(abs);
                    return Err(format!("bind 0x{:08X}", e.code().0 as u32));
                }
            };
        // _SHCONTF is a bare i32 tuple with no BitOr in this crate version.
        let flags = (SHCONTF_FOLDERS.0 | SHCONTF_NONFOLDERS.0 | SHCONTF_INCLUDEHIDDEN.0) as u32;
        let mut en: Option<IEnumIDList> = None;
        let hr = sf.EnumObjects(HWND::default(), flags, &mut en);
        if hr.is_err() {
            free(abs);
            return Err(format!("EnumObjects 0x{:08X}", hr.0 as u32));
        }
        // S_FALSE hands back no enumerator: the bin is simply empty, which is not a failure.
        let Some(en) = en else {
            free(abs);
            return Ok(Vec::new());
        };
        let mut out: Vec<IShellItem> = Vec::new();
        loop {
            let mut rel: [*mut ITEMIDLIST; 1] = [std::ptr::null_mut()];
            let mut fetched = 0u32;
            if en.Next(&mut rel, Some(&mut fetched)).is_err() || fetched == 0 || rel[0].is_null() {
                break;
            }
            let child = ILCombine(
                Some(abs as *const ITEMIDLIST),
                Some(rel[0] as *const ITEMIDLIST),
            );
            if !child.is_null() {
                if let Ok(it) = SHCreateItemFromIDList::<IShellItem>(child) {
                    out.push(it);
                }
                ILFree(Some(child as *const ITEMIDLIST));
            }
            // The enumerator's own PIDLs are task-allocated, like the folder's.
            free(rel[0]);
        }
        free(abs);
        Ok(out)
    }
}

/// The Recycle Bin folder, in whichever spelling this Windows build is willing to resolve.
///
/// `SHCreateItemFromParsingName` is picky about known-folder names: every other shell lookup in this
/// file uses the `shell:::{GUID}` form, and that one works, while a bare `::{GUID}` was the only
/// spelling tried here and a failure returned an empty listing. Try both, then find the bin as a
/// child of This PC, which is an enumeration this app is known to get right. The reasons are
/// reported into the view: an empty Recycle Bin and an unreadable one must never look the same.
fn bin_folder_item() -> std::result::Result<IShellItem, String> {
    const GUID: &str = "645ff040-5081-101b-9f08-00aa002f9456";
    let mut why = Vec::new();
    unsafe {
        // Rustyfiles and Glint both open the bin through the known-folder id, never a parsing name,
        // and that is the difference that matters here. `SHGetKnownFolderItem` hands back the folder
        // Explorer itself enumerates - one that answers `BHID_EnumItems` - while the classic
        // `::{645FF040-…}` parsing name resolves to an item that refuses it, which is exactly the
        // "would not hand over its item list" the view reported.
        match SHGetKnownFolderItem::<IShellItem>(&FOLDERID_RecycleBinFolder, KF_FLAG_DEFAULT, None)
        {
            Ok(it) => return Ok(it),
            Err(e) => why.push(format!("known folder 0x{:08X}", e.code().0 as u32)),
        }
        for (label, form) in [
            (
                "known guid",
                "shell:::{B7534046-3ECB-4C18-BE4E-64CD4CB7D6AC}".to_string(),
            ),
            ("shell:::", format!("shell:::{{{GUID}}}")),
            ("::", format!("::{{{GUID}}}")),
        ] {
            let pw = wide(&form);
            match SHCreateItemFromParsingName::<_, _, IShellItem>(PCWSTR(pw.as_ptr()), None) {
                Ok(it) => return Ok(it),
                Err(e) => why.push(format!("{label} 0x{:08X}", e.code().0 as u32)),
            }
        }
        // Last resort: enumerate This PC and take the child that is the bin.
        let pc = format!("shell:::{{20D04FE0-3AEA-1069-A2D8-08002B30309D}}");
        let pw = wide(&pc);
        if let Ok(this_pc) =
            SHCreateItemFromParsingName::<_, _, IShellItem>(PCWSTR(pw.as_ptr()), None)
        {
            if let Ok(en) = this_pc.BindToHandler::<_, IEnumShellItems>(None, &BHID_EnumItems) {
                loop {
                    let mut batch: [Option<IShellItem>; 1] = [None];
                    let mut got = 0u32;
                    if en.Next(&mut batch, Some(&mut got)).is_err() || got == 0 {
                        break;
                    }
                    let Some(it) = batch[0].take() else { break };
                    let raw = item_display_name(&it, SIGDN_DESKTOPABSOLUTEPARSING)
                        .unwrap_or_default()
                        .to_lowercase();
                    if raw.contains(GUID) {
                        return Ok(it);
                    }
                }
                why.push("This PC has no bin child".to_string());
            } else {
                why.push("This PC could not be enumerated".to_string());
            }
        } else {
            why.push("This PC could not be opened".to_string());
        }
    }
    Err(format!(
        "Recycle Bin: Windows would not open it ({}).",
        why.join(", ")
    ))
}

/// Emptying through the shell, so every drive's bin is emptied under the shell's own quota and
/// retention rules, exactly as Explorer's "Empty Recycle Bin" does. `silent` skips the OS
/// confirmation for callers that already asked.
pub fn empty_recycle_bin(hwnd: HWND, silent: bool) -> Result<()> {
    unsafe {
        use windows::Win32::UI::Shell::{
            SHEmptyRecycleBinW, SHERB_NOCONFIRMATION, SHERB_NOPROGRESSUI,
        };
        let mut flags = SHERB_NOPROGRESSUI;
        if silent {
            flags |= SHERB_NOCONFIRMATION;
        }
        // ERROR_NO_WORK_DONE (0x8000FFFF family) simply means the bin was already empty.
        let r = SHEmptyRecycleBinW(Some(hwnd), PCWSTR::null(), flags);
        match r {
            Ok(()) => Ok(()),
            Err(e) if e.code().0 == 0x8007_0091u32 as i32 => Ok(()),
            Err(e) => Err(e),
        }
    }
}

/// Recycles one path through the shell. Used only to hand the old private bin's contents over to
/// the real one, so it reports success truthfully: the payload must actually be gone.
pub fn recycle_path(hwnd: HWND, path: &Path) -> bool {
    unsafe {
        let Ok(fo): windows::core::Result<IFileOperation> =
            CoCreateInstance(&FileOperation, None, CLSCTX_INPROC_SERVER)
        else {
            return false;
        };
        let _ = fo.SetOwnerWindow(hwnd);
        let flags = FOF_ALLOWUNDO
            | FOFX_RECYCLEONDELETE
            | FOF_SILENT
            | FOF_NOCONFIRMATION
            | FOF_NOCONFIRMMKDIR;
        if fo.SetOperationFlags(flags).is_err() {
            return false;
        }
        let Ok(arr) = item_array(&[path.to_path_buf()]) else {
            return false;
        };
        if fo.DeleteItems(&arr).is_err() {
            return false;
        }
        fo.PerformOperations().is_ok() && !path.exists()
    }
}

/// Permanently removes items that are already in the bin, without a second confirmation: the UI
/// has already asked, and `Op::Delete(.., true)` deliberately adds the OS nuke warning for
/// ordinary Shift+Delete instead.
pub fn purge_items(hwnd: HWND, paths: Vec<PathBuf>, notifier: Notifier) {
    let h = hwnd.0 as isize;
    std::thread::spawn(move || unsafe {
        let _com = ComGuard(CoInitializeEx(None, COINIT_APARTMENTTHREADED).is_ok());
        let hwnd = HWND(h as *mut _);
        let folders: Vec<PathBuf> = paths
            .iter()
            .filter_map(|p| p.parent().map(Path::to_path_buf))
            .collect();
        let r = (|| -> Result<()> {
            let fo: IFileOperation = CoCreateInstance(&FileOperation, None, CLSCTX_INPROC_SERVER)?;
            fo.SetOwnerWindow(hwnd)?;
            fo.SetOperationFlags(FOF_SILENT | FOF_NOCONFIRMATION | FOF_NOCONFIRMMKDIR)?;
            fo.DeleteItems(&item_array(&paths)?)?;
            fo.PerformOperations()
        })();
        let _ = r;
        // The bin's desktop picture does not follow a purge this program asked for.
        update_bin_icon();
        notifier.send(Msg::OpDone { folders });
        notifier.send(Msg::TrashChanged);
    });
}

/// Cached (or queried) display name for a shell parsing path.
pub fn shell_display_name(parsing: &str) -> String {
    if let Some(n) = shell_meta()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .names
        .get(parsing)
        .cloned()
    {
        return n;
    }
    unsafe {
        if let Ok(it) = resolve_shell_item(parsing) {
            if let Some(n) = item_display_name(&it, SIGDN_NORMALDISPLAY) {
                let (ic, _, pidl) = item_pidl_icon_type(&it);
                let par = it
                    .GetParent()
                    .ok()
                    .and_then(|p| item_display_name(&p, SIGDN_DESKTOPABSOLUTEPARSING))
                    .filter(|s| !is_this_pc_parsing(s) && s.starts_with("::"));
                cache_shell_meta(parsing, &n, par, ic, pidl);
                return n;
            }
        }
    }
    "Device".into()
}

/// Cached (or queried) system image list icon index for a shell parsing path.
pub fn shell_icon(parsing: &str) -> i32 {
    if let Some(&ic) = shell_meta()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .icons
        .get(parsing)
    {
        return ic;
    }
    unsafe {
        if let Ok(it) = resolve_shell_item(parsing) {
            let (ic, _, pidl) = item_pidl_icon_type(&it);
            let n = item_display_name(&it, SIGDN_NORMALDISPLAY).unwrap_or_default();
            let par = it
                .GetParent()
                .ok()
                .and_then(|p| item_display_name(&p, SIGDN_DESKTOPABSOLUTEPARSING))
                .filter(|s| !is_this_pc_parsing(s) && s.starts_with("::"));
            cache_shell_meta(parsing, &n, par, ic, pidl);
            return ic;
        }
    }
    crate::icons::folder_icon()
}

/// Parent parsing path inside the shell namespace, or `None` when directly under This PC.
pub fn shell_parent(parsing: &str) -> Option<String> {
    if let Some(par) = shell_meta()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .parents
        .get(parsing)
        .cloned()
    {
        return par;
    }
    unsafe {
        let it = resolve_shell_item(parsing).ok()?;
        let par = it
            .GetParent()
            .ok()
            .and_then(|p| item_display_name(&p, SIGDN_DESKTOPABSOLUTEPARSING))
            .filter(|s| !is_this_pc_parsing(s) && s.starts_with("::"));
        let n = item_display_name(&it, SIGDN_NORMALDISPLAY).unwrap_or_default();
        cache_shell_meta(parsing, &n, par.clone(), -1, None);
        par
    }
}

/// Ancestor chain `[(parsing, display_name), ...]` from the top portable device down to `parsing`.
pub fn shell_ancestors(parsing: &str) -> Vec<(String, String)> {
    let mut chain = Vec::new();
    let mut cur = Some(parsing.to_string());
    let mut seen = 0usize;
    while let Some(p) = cur {
        if seen >= 32 {
            break;
        }
        seen += 1;
        let name = shell_display_name(&p);
        let par = shell_parent(&p);
        chain.push((p, name));
        cur = par;
    }
    chain.reverse();
    chain
}

/// Opens a file stored inside a non-filesystem shell location (e.g. an MTP phone).
pub fn open_shell_item(hwnd: HWND, parsing: &str) {
    unsafe {
        if let Some(bytes) = cached_shell_pidl(parsing) {
            let mut sei = SHELLEXECUTEINFOW {
                cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
                fMask: SEE_MASK_IDLIST | SEE_MASK_INVOKEIDLIST,
                hwnd,
                lpIDList: bytes.as_ptr() as _,
                nShow: SW_SHOWNORMAL.0,
                ..Default::default()
            };
            let _ = ShellExecuteExW(&mut sei);
            return;
        }
        let pw = wide(parsing);
        let mut pidl: *mut ITEMIDLIST = std::ptr::null_mut();
        if SHParseDisplayName(PCWSTR(pw.as_ptr()), None, &mut pidl, 0, None).is_ok()
            && !pidl.is_null()
        {
            let mut sei = SHELLEXECUTEINFOW {
                cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
                fMask: SEE_MASK_IDLIST | SEE_MASK_INVOKEIDLIST,
                hwnd,
                lpIDList: pidl as _,
                nShow: SW_SHOWNORMAL.0,
                ..Default::default()
            };
            let _ = ShellExecuteExW(&mut sei);
            CoTaskMemFree(Some(pidl as _));
        }
    }
}

/// Creates a new folder inside a virtual shell folder (e.g. MTP phone storage) using
/// Windows' native `IFileOperation::NewItem`.
pub fn shell_new_folder(
    hwnd: HWND,
    parent_parsing: String,
    existing_names: Vec<String>,
    notifier: Notifier,
) {
    let h = hwnd.0 as isize;
    std::thread::spawn(move || unsafe {
        let _com = ComGuard(CoInitializeEx(None, COINIT_APARTMENTTHREADED).is_ok());
        let hwnd = HWND(h as *mut _);
        let mut name = "New folder".to_string();
        let mut n = 2;
        while existing_names.iter().any(|e| e.eq_ignore_ascii_case(&name)) {
            name = format!("New folder ({n})");
            n += 1;
        }
        let r = (|| -> Result<()> {
            let parent =
                resolve_shell_item(&parent_parsing).map_err(|_| windows::core::Error::empty())?;
            let fo: IFileOperation = CoCreateInstance(&FileOperation, None, CLSCTX_INPROC_SERVER)?;
            fo.SetOwnerWindow(hwnd)?;
            fo.SetOperationFlags(FOF_NOCONFIRMMKDIR)?;
            fo.NewItem(
                &parent,
                windows::Win32::Storage::FileSystem::FILE_ATTRIBUTE_DIRECTORY.0,
                PCWSTR(wide(&name).as_ptr()),
                PCWSTR::null(),
                None,
            )?;
            fo.PerformOperations()?;
            Ok(())
        })();
        let _ = r;
        notifier.send(Msg::ShellChanged(parent_parsing));
    });
}

/// Renames an item inside a virtual shell folder (e.g. MTP phone storage).
pub fn shell_rename(
    hwnd: HWND,
    item_parsing: String,
    parent_parsing: String,
    new_name: String,
    notifier: Notifier,
) {
    let h = hwnd.0 as isize;
    std::thread::spawn(move || unsafe {
        let _com = ComGuard(CoInitializeEx(None, COINIT_APARTMENTTHREADED).is_ok());
        let hwnd = HWND(h as *mut _);
        let r = (|| -> Result<()> {
            let it =
                resolve_shell_item(&item_parsing).map_err(|_| windows::core::Error::empty())?;
            let fo: IFileOperation = CoCreateInstance(&FileOperation, None, CLSCTX_INPROC_SERVER)?;
            fo.SetOwnerWindow(hwnd)?;
            fo.SetOperationFlags(FOF_NOCONFIRMMKDIR)?;
            fo.RenameItem(&it, PCWSTR(wide(&new_name).as_ptr()), None)?;
            fo.PerformOperations()?;
            Ok(())
        })();
        let _ = r;
        notifier.send(Msg::ShellChanged(parent_parsing));
    });
}

/// Deletes items inside a virtual shell folder (MTP devices have no Recycle Bin, so Windows
/// displays its native permanent-delete confirmation dialog just like File Explorer).
pub fn shell_delete(hwnd: HWND, paths: Vec<PathBuf>, parent_parsing: String, notifier: Notifier) {
    let h = hwnd.0 as isize;
    std::thread::spawn(move || unsafe {
        let _com = ComGuard(CoInitializeEx(None, COINIT_APARTMENTTHREADED).is_ok());
        let hwnd = HWND(h as *mut _);
        let r = (|| -> Result<()> {
            let arr = item_array(&paths)?;
            let fo: IFileOperation = CoCreateInstance(&FileOperation, None, CLSCTX_INPROC_SERVER)?;
            fo.SetOwnerWindow(hwnd)?;
            fo.SetOperationFlags(FOF_NOCONFIRMMKDIR)?;
            fo.DeleteItems(&arr)?;
            fo.PerformOperations()?;
            Ok(())
        })();
        let _ = r;
        notifier.send(Msg::ShellChanged(parent_parsing));
    });
}

/// Pastes clipboard items (PC files or MTP items) into a virtual shell folder via `IFileOperation`.
pub fn shell_paste(hwnd: HWND, dest_parsing: String, cut_hint: bool, notifier: Notifier) {
    let h = hwnd.0 as isize;
    std::thread::spawn(move || unsafe {
        let _com = ComGuard(CoInitializeEx(None, COINIT_APARTMENTTHREADED).is_ok());
        let hwnd = HWND(h as *mut _);
        let r = (|| -> Result<()> {
            let data = windows::Win32::System::Ole::OleGetClipboard()?;
            let is_cut = data_object_is_cut(&data).unwrap_or(cut_hint);
            let dest =
                resolve_shell_item(&dest_parsing).map_err(|_| windows::core::Error::empty())?;
            let fo: IFileOperation = CoCreateInstance(&FileOperation, None, CLSCTX_INPROC_SERVER)?;
            fo.SetOwnerWindow(hwnd)?;
            fo.SetOperationFlags(FOF_NOCONFIRMMKDIR)?;
            if is_cut {
                fo.MoveItems(&data, &dest)?;
            } else {
                fo.CopyItems(&data, &dest)?;
            }
            fo.PerformOperations()?;
            Ok(())
        })();
        let _ = r;
        notifier.send(Msg::ShellChanged(dest_parsing));
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A phone's path as Explorer shows it, and every spelling a user can reach it by.
    #[test]
    fn explorers_this_pc_text_becomes_a_shell_path() {
        let parsed = |t: &str| rewrite_device_text(t, Some("Dieser PC"));
        assert_eq!(
            parsed(r"This PC\Pixel 8\DCIM").as_deref(),
            Some("::{20D04FE0-3AEA-1069-A2D8-08002B30309D}\\Pixel 8\\DCIM")
        );
        // slashes, as a path copied out of Explorer's box has them
        assert_eq!(
            parsed(r"This PC/Pixel 8/DCIM").as_deref(),
            Some("::{20D04FE0-3AEA-1069-A2D8-08002B30309D}\\Pixel 8\\DCIM")
        );
        // the name Windows shows, in the language of the system it was copied from
        assert_eq!(
            parsed(r"Dieser PC\Pixel 8").as_deref(),
            Some("::{20D04FE0-3AEA-1069-A2D8-08002B30309D}\\Pixel 8")
        );
        assert_eq!(
            parsed(r"Computer\Pixel 8").as_deref(),
            Some("::{20D04FE0-3AEA-1069-A2D8-08002B30309D}\\Pixel 8")
        );
        // quotes, which "Copy as path" adds
        assert!(parsed(r#""This PC\Pixel 8""#).is_some());
        // not devices: a folder someone named like This PC, a drive, a share, a bare This PC
        assert_eq!(parsed(r"C:\Users"), None);
        assert_eq!(parsed(r"\\nas\media"), None);
        assert_eq!(parsed("This PC"), None);
        assert_eq!(parsed(r"This PC\"), None);
        assert_eq!(parsed(r"Docs\This PC\Notes"), None);
    }

    /// A deleted folder is not a volume, however Windows answers its capacity property.
    #[test]
    fn only_this_pc_and_a_devices_storage_rows_are_volumes() {
        let bin = super::RECYCLE_BIN_PARSING;
        assert!(reports_volume(
            None,
            "::\\{20D04FE0-3AEA-1069-A2D8-08002B30309D}\\"
        ));
        assert!(reports_volume(Some(THIS_PC_PARSING), bin));
        // a folder of the Recycle Bin, and a folder inside a phone's storage
        assert!(!reports_volume(
            Some(bin),
            r"::{S-1-5-21-1}\C:\$Recycle.Bin\S-1-5-21\$RABC123"
        ));
        assert!(!reports_volume(
            Some(r"::\{20D04FE0}\SID-{1234}\Phone"),
            r"::\{20D04FE0}\SID-{1234}\Phone\DCIM"
        ));
        // the storage entry itself, by its SID form
        assert!(reports_volume(
            Some(r"::\{20D04FE0}\SID-{1234}-0-Pixel 8"),
            r"::\{20D04FE0}\SID-{1234}-0-Pixel 8\SID-{5678}-0-Internal storage"
        ));
    }

    /// A phone named by a person stays; the device Windows names after a driver's symbols does not.
    #[test]
    fn a_device_named_by_a_debug_file_is_not_this_pc() {
        assert!(named_like_a_debug_file("System.pdb"));
        assert!(named_like_a_debug_file("glint.pdb"));
        assert!(!named_like_a_debug_file("Pixel 8"));
        assert!(!named_like_a_debug_file("Internal storage"));
        assert!(!named_like_a_debug_file("pdb"));
    }

    /// The rename collision guard must treat a case-only rename as the same item, and must not
    /// let `\\?\` or a trailing separator hide a real clash.
    #[test]
    fn same_win_path_compares_like_the_windows_shell() {
        assert!(same_win_path(
            Path::new(r"C:\Dir\A.txt"),
            Path::new(r"c:\dir\a.txt")
        ));
        assert!(same_win_path(
            Path::new(r"\\?\C:\Dir\photo.jpg"),
            Path::new(r"C:\dir\PHOTO.JPG")
        ));
        assert!(same_win_path(
            Path::new(r"C:\Dir\x\\"),
            Path::new(r"c:/dir/x")
        ));
        assert!(!same_win_path(
            Path::new(r"C:\Dir\a.txt"),
            Path::new(r"C:\Dir\b.txt")
        ));
        assert!(!same_win_path(
            Path::new(r"C:\Dir\a"),
            Path::new(r"C:\Dir\ab")
        ));
        assert!(!same_win_path(
            Path::new(r"C:\a.txt"),
            Path::new(r"D:\a.txt")
        ));
    }

    #[test]
    #[ignore]
    fn live_portable_devices() {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        }
        let devs = list_portable_devices();
        println!("Portable devices: {}", devs.len());
        for d in &devs {
            let p = d.path.to_string_lossy();
            println!(
                "  DEV: {} | type={} | icon={} | path={p}",
                d.name, d.type_name, d.icon
            );
            let cancel = std::sync::atomic::AtomicBool::new(false);
            let children = list_shell_folder(&p, &cancel).expect("list device");
            for c in &children {
                let cp = c.path.to_string_lossy();
                println!(
                    "    CHILD: {} | type={} | icon={} | drive={:?} | path={cp}",
                    c.name, c.type_name, c.icon, c.drive
                );
                match list_shell_folder(&cp, &cancel) {
                    Ok(sub) => {
                        println!("      OPENED OK: {} items", sub.len());
                        if let Some(first_dir) = sub.iter().find(|e| e.is_dir) {
                            let fp = first_dir.path.to_string_lossy();
                            match list_shell_folder(&fp, &cancel) {
                                Ok(deep) => println!(
                                    "        DEEP '{}' OK: {} items",
                                    first_dir.name,
                                    deep.len()
                                ),
                                Err(e) => println!("        DEEP '{}' ERR: {e}", first_dir.name),
                            }
                        }
                    }
                    Err(e) => println!("      OPENED ERR: {e}"),
                }
            }
        }
        assert!(
            !devs.is_empty(),
            "Expected at least one connected portable device"
        );
    }
}

#[cfg(test)]
mod bin_tests {
    use super::{bin_record, bin_split};
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;

    /// A `$I` record as Windows writes it: version 1 keeps a fixed 260 characters for the path,
    /// version 2 gives its length (NUL counted) first.
    fn record(version: u64, size: u64, deleted: u64, path: &str) -> Vec<u8> {
        let mut bytes = [version, size, deleted]
            .iter()
            .flat_map(|n| n.to_le_bytes())
            .collect::<Vec<u8>>();
        let mut wide: Vec<u16> = OsStr::new(path).encode_wide().chain([0]).collect();
        if version == 1 {
            wide.resize(260, 0);
        } else {
            bytes.extend(u32::try_from(wide.len()).unwrap().to_le_bytes());
        }
        bytes.extend(wide.iter().flat_map(|u| u.to_le_bytes()));
        bytes
    }

    #[test]
    fn a_version_two_record_gives_size_date_and_the_original_path() {
        let rec = bin_record(&record(
            2,
            4096,
            13_000_000_000_000_000,
            r"C:\Users\me\Documents\notes.txt",
        ))
        .expect("the record reads");
        assert_eq!(rec.size, 4096);
        assert_eq!(rec.deleted, 13_000_000_000_000_000);
        assert_eq!(rec.original, r"C:\Users\me\Documents\notes.txt");
    }

    #[test]
    fn a_version_one_record_keeps_the_fixed_path_field() {
        let rec = bin_record(&record(1, 7, 5, r"D:\report.pdf")).expect("the record reads");
        assert_eq!(rec.original, r"D:\report.pdf");
        assert_eq!(rec.size, 7);
    }

    #[test]
    fn what_is_not_a_known_record_version_is_not_a_record() {
        assert!(bin_record(&record(3, 1, 1, r"C:\x.txt")).is_none());
        assert!(bin_record(&[0u8; 8]).is_none());
        assert!(bin_record(&[]).is_none());
    }

    #[test]
    fn a_drive_root_original_keeps_its_backslash() {
        assert_eq!(
            bin_split(r"D:\report.pdf"),
            ("D:\\".to_string(), "report.pdf".to_string())
        );
        assert_eq!(
            bin_split(r"C:\a\b\notes.txt"),
            ("C:\\a\\b".to_string(), "notes.txt".to_string())
        );
        assert_eq!(
            bin_split("notes.txt"),
            (String::new(), "notes.txt".to_string())
        );
    }
}
