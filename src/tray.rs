//! System tray icon (`Shell_NotifyIconW`) and lightweight low-level keyboard hook
//! (`WH_KEYBOARD_LL`) that intercepts `Win+V` (Clipboard History) and `Win+.` (Emoji Picker)
//! cleanly even when `TextInputHost.exe` is disabled.

use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};

use windows::core::w;
use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYEVENTF_KEYUP,
    VIRTUAL_KEY, VK_CONTROL, VK_LWIN, VK_MENU, VK_OEM_PERIOD, VK_RWIN, VK_SHIFT,
};
use windows::Win32::UI::Shell::{
    Shell_NotifyIconW, NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_MODIFY,
    NOTIFYICONDATAW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CallNextHookEx, CreatePopupMenu, DestroyMenu, GetCursorPos, PostMessageW,
    RegisterWindowMessageW, SetForegroundWindow, SetWindowsHookExW, TrackPopupMenuEx,
    UnhookWindowsHookEx, HHOOK, HICON, KBDLLHOOKSTRUCT, MF_SEPARATOR, MF_STRING, TPM_BOTTOMALIGN,
    TPM_LEFTALIGN, TPM_RETURNCMD, TPM_RIGHTBUTTON, WH_KEYBOARD_LL, WM_APP, WM_KEYDOWN, WM_KEYUP,
    WM_NULL, WM_SYSKEYDOWN, WM_SYSKEYUP,
};

pub const WM_TRAY_ICON: u32 = WM_APP + 20;
pub const WM_SHOW_CLIPBOARD: u32 = WM_APP + 21;
pub const WM_SHOW_EMOJI: u32 = WM_APP + 22;

pub const TRAY_CMD_OPEN: u32 = 1;
pub const TRAY_CMD_CLIPBOARD: u32 = 2;
pub const TRAY_CMD_EMOJI: u32 = 3;
pub const TRAY_CMD_SETTINGS: u32 = 4;
pub const TRAY_CMD_QUIT: u32 = 5;

const TRAY_UID: u32 = 1001;

static TARGET_HWND: AtomicIsize = AtomicIsize::new(0);
static KEY_HOOK: AtomicIsize = AtomicIsize::new(0);
static LWIN_DOWN: AtomicBool = AtomicBool::new(false);
static RWIN_DOWN: AtomicBool = AtomicBool::new(false);

fn tip_buf(s: &str) -> [u16; 128] {
    let mut buf = [0u16; 128];
    for (i, u) in s.encode_utf16().take(127).enumerate() {
        buf[i] = u;
    }
    buf
}

/// Registered `TaskbarCreated` message ID so we re-add the tray icon if Explorer restarts.
pub fn taskbar_created_msg() -> u32 {
    static MSG: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
    *MSG.get_or_init(|| unsafe { RegisterWindowMessageW(w!("TaskbarCreated")) })
}

pub fn add_tray_icon(hwnd: HWND, icon: HICON) {
    let nid = NOTIFYICONDATAW {
        cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: TRAY_UID,
        uFlags: NIF_ICON | NIF_MESSAGE | NIF_TIP,
        uCallbackMessage: WM_TRAY_ICON,
        hIcon: icon,
        szTip: tip_buf("T-explorer"),
        ..Default::default()
    };
    unsafe {
        if !Shell_NotifyIconW(NIM_ADD, &nid).as_bool() {
            let _ = Shell_NotifyIconW(NIM_MODIFY, &nid);
        }
    }
}

pub fn remove_tray_icon(hwnd: HWND) {
    let nid = NOTIFYICONDATAW {
        cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: TRAY_UID,
        ..Default::default()
    };
    unsafe {
        let _ = Shell_NotifyIconW(NIM_DELETE, &nid);
    }
}

/// Shows the system tray context menu and returns the chosen `TRAY_CMD_*` id.
pub fn show_tray_menu(hwnd: HWND) -> Option<u32> {
    unsafe {
        let menu = CreatePopupMenu().ok()?;
        let _ = AppendMenuW(menu, MF_STRING, TRAY_CMD_OPEN as usize, w!("Open T-explorer"));
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, None);
        let _ = AppendMenuW(
            menu,
            MF_STRING,
            TRAY_CMD_CLIPBOARD as usize,
            w!("Clipboard History\tWin+V"),
        );
        let _ = AppendMenuW(
            menu,
            MF_STRING,
            TRAY_CMD_EMOJI as usize,
            w!("Emoji Picker\tWin+."),
        );
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, None);
        let _ = AppendMenuW(menu, MF_STRING, TRAY_CMD_SETTINGS as usize, w!("Settings"));
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, None);
        let _ = AppendMenuW(menu, MF_STRING, TRAY_CMD_QUIT as usize, w!("Quit"));

        let mut pt = POINT::default();
        let _ = GetCursorPos(&mut pt);
        let _ = SetForegroundWindow(hwnd);
        let cmd = TrackPopupMenuEx(
            menu,
            (TPM_RETURNCMD | TPM_RIGHTBUTTON | TPM_LEFTALIGN | TPM_BOTTOMALIGN).0,
            pt.x,
            pt.y,
            hwnd,
            None,
        );
        let _ = PostMessageW(Some(hwnd), WM_NULL, WPARAM(0), LPARAM(0));
        let _ = DestroyMenu(menu);
        (cmd.0 > 0).then_some(cmd.0 as u32)
    }
}

/// Sends a harmless dummy key tap (`0xFF`) so Windows suppresses opening the Start menu
/// when the user releases the `Win` key after pressing `Win+V` or `Win+.`.
unsafe fn suppress_start_menu() {
    let inputs = [
        INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: VIRTUAL_KEY(0xFF),
                    ..Default::default()
                },
            },
        },
        INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: VIRTUAL_KEY(0xFF),
                    dwFlags: KEYEVENTF_KEYUP,
                    ..Default::default()
                },
            },
        },
    ];
    let _ = SendInput(&inputs, std::mem::size_of::<INPUT>() as i32);
}

unsafe extern "system" fn kb_hook_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code >= 0 && lparam.0 != 0 {
        let msg = wparam.0 as u32;
        let kb = &*(lparam.0 as *const KBDLLHOOKSTRUCT);
        let is_down = matches!(msg, WM_KEYDOWN | WM_SYSKEYDOWN);
        let is_up = matches!(msg, WM_KEYUP | WM_SYSKEYUP);
        if kb.vkCode == VK_LWIN.0 as u32 {
            LWIN_DOWN.store(is_down && !is_up, Ordering::Relaxed);
        } else if kb.vkCode == VK_RWIN.0 as u32 {
            RWIN_DOWN.store(is_down && !is_up, Ordering::Relaxed);
        } else if is_down {
            // Rely on live hardware/OS state to avoid stuck Win flags after Win+L / UAC desktop switches.
            let lwin_async = GetAsyncKeyState(VK_LWIN.0 as i32) < 0;
            let rwin_async = GetAsyncKeyState(VK_RWIN.0 as i32) < 0;
            if !lwin_async {
                LWIN_DOWN.store(false, Ordering::Relaxed);
            }
            if !rwin_async {
                RWIN_DOWN.store(false, Ordering::Relaxed);
            }
            let win_down = lwin_async || rwin_async;
            if win_down {
                let ctrl = GetAsyncKeyState(VK_CONTROL.0 as i32) < 0;
                let alt = GetAsyncKeyState(VK_MENU.0 as i32) < 0;
                let shift = GetAsyncKeyState(VK_SHIFT.0 as i32) < 0;
                if !ctrl && !alt && !shift {
                    let target = HWND(TARGET_HWND.load(Ordering::Relaxed) as *mut _);
                    if !target.0.is_null() {
                        if kb.vkCode == b'V' as u32 {
                            suppress_start_menu();
                            let _ =
                                PostMessageW(Some(target), WM_SHOW_CLIPBOARD, WPARAM(0), LPARAM(0));
                            return LRESULT(1);
                        }
                        if kb.vkCode == VK_OEM_PERIOD.0 as u32 {
                            suppress_start_menu();
                            let _ = PostMessageW(Some(target), WM_SHOW_EMOJI, WPARAM(0), LPARAM(0));
                            return LRESULT(1);
                        }
                    }
                }
            }
        }
    }
    let hh = HHOOK(KEY_HOOK.load(Ordering::Relaxed) as *mut _);
    CallNextHookEx(Some(hh), code, wparam, lparam)
}

/// Installs the lightweight in-process `WH_KEYBOARD_LL` hook for `Win+V` and `Win+.`.
/// Uses zero DLL injection and 0% idle CPU.
pub fn install_hotkeys(hwnd: HWND, instance: HINSTANCE) {
    uninstall_hotkeys();
    TARGET_HWND.store(hwnd.0 as isize, Ordering::Relaxed);
    unsafe {
        if let Ok(hh) = SetWindowsHookExW(WH_KEYBOARD_LL, Some(kb_hook_proc), Some(instance), 0) {
            KEY_HOOK.store(hh.0 as isize, Ordering::Relaxed);
        }
    }
}

pub fn uninstall_hotkeys() {
    let raw = KEY_HOOK.swap(0, Ordering::Relaxed);
    if raw != 0 {
        unsafe {
            let _ = UnhookWindowsHookEx(HHOOK(raw as *mut _));
        }
    }
}
