//! System tray icon (`Shell_NotifyIconW`) and lightweight low-level keyboard hook
//! (`WH_KEYBOARD_LL`) that intercepts `Win+V` (Clipboard History) and `Win+.` (Emoji Picker)
//! cleanly even when `TextInputHost.exe` is disabled.

use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU32, Ordering};

use windows::core::w;
use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYEVENTF_KEYUP,
    VIRTUAL_KEY, VK_CONTROL, VK_LWIN, VK_MENU, VK_OEM_PERIOD, VK_RWIN, VK_SHIFT,
};
use windows::Win32::UI::Shell::{
    Shell_NotifyIconW, NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_MODIFY,
    NIM_SETVERSION, NOTIFYICONDATAW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CallNextHookEx, CreatePopupMenu, DestroyMenu, GetCursorPos, GetMessageW, IsWindow,
    PostMessageW, PostThreadMessageW, RegisterWindowMessageW, SetForegroundWindow,
    SetWindowsHookExW, TrackPopupMenuEx, UnhookWindowsHookEx, HHOOK, HICON, KBDLLHOOKSTRUCT,
    MF_SEPARATOR, MF_STRING, TPM_BOTTOMALIGN, TPM_LEFTALIGN, TPM_RETURNCMD, TPM_RIGHTBUTTON,
    WH_KEYBOARD_LL, WM_APP, WM_KEYDOWN, WM_KEYUP, WM_NULL, WM_QUIT, WM_SYSKEYDOWN, WM_SYSKEYUP,
};

pub const WM_TRAY_ICON: u32 = WM_APP + 20;
pub const WM_SHOW_CLIPBOARD: u32 = WM_APP + 21;
pub const WM_SHOW_EMOJI: u32 = WM_APP + 22;

/// Version-4 tray notifications: a click arrives as `NIN_SELECT` in the low word of `lParam`.
pub const NIN_SELECT: u32 = 0x0400;
pub const NIN_KEYSELECT: u32 = 0x0401;

pub const TRAY_CMD_OPEN: u32 = 1;
pub const TRAY_CMD_CLIPBOARD: u32 = 2;
pub const TRAY_CMD_EMOJI: u32 = 3;
pub const TRAY_CMD_SETTINGS: u32 = 4;
pub const TRAY_CMD_QUIT: u32 = 5;

const TRAY_UID: u32 = 1001;

static TARGET_HWND: AtomicIsize = AtomicIsize::new(0);
static KEY_HOOK: AtomicIsize = AtomicIsize::new(0);
/// Window + module handed to us at startup, so a settings change can bring the hook back without
/// the UI having to keep track of either.
static HOST_HWND: AtomicIsize = AtomicIsize::new(0);
static HOST_MODULE: AtomicIsize = AtomicIsize::new(0);
/// Which chord each switch in Settings controls. Both off means no hook is installed at all.
static HK_CLIPBOARD: AtomicBool = AtomicBool::new(true);
static HK_EMOJI: AtomicBool = AtomicBool::new(true);
/// Whether the hook is supposed to be running, so repeated applies stay cheap and a race with the
/// hook thread's own state cannot install a second hook.
static HOOK_WANTED: AtomicBool = AtomicBool::new(false);
/// Thread id of the thread that owns the keyboard hook (0 = none).
static HOOK_THREAD: AtomicU32 = AtomicU32::new(0);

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
        // Opt into version-4 callbacks: they are the modern ones and arrive with the event code
        // in the low word, which window.rs already reads. The shell requires this call after add.
        let mut ver = NOTIFYICONDATAW {
            cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: hwnd,
            uID: TRAY_UID,
            ..Default::default()
        };
        ver.Anonymous.uVersion = 4;
        let _ = Shell_NotifyIconW(NIM_SETVERSION, &ver);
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
        let _ = AppendMenuW(
            menu,
            MF_STRING,
            TRAY_CMD_OPEN as usize,
            w!("Open T-explorer"),
        );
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
        // Win state comes from live OS state (GetAsyncKeyState), so it cannot get stuck after
        // Win+L or a UAC desktop switch.
        if is_down && kb.vkCode != VK_LWIN.0 as u32 && kb.vkCode != VK_RWIN.0 as u32 {
            let lwin_async = GetAsyncKeyState(VK_LWIN.0 as i32) < 0;
            let rwin_async = GetAsyncKeyState(VK_RWIN.0 as i32) < 0;
            let win_down = lwin_async || rwin_async;
            if win_down {
                let ctrl = GetAsyncKeyState(VK_CONTROL.0 as i32) < 0;
                let alt = GetAsyncKeyState(VK_MENU.0 as i32) < 0;
                let shift = GetAsyncKeyState(VK_SHIFT.0 as i32) < 0;
                if !ctrl && !alt && !shift {
                    let target = HWND(TARGET_HWND.load(Ordering::Relaxed) as *mut _);
                    // The window behind this handle can be gone while the process lives on (close to
                    // tray, a second instance exiting). Swallowing the key then would leave Win+V and
                    // Win+. dead for the user with nothing shown in their place, so a stale handle is
                    // cleared and the keystroke goes through to Windows as if we were not running.
                    if !target.0.is_null() && IsWindow(Some(target)).as_bool() {
                        if kb.vkCode == b'V' as u32 && HK_CLIPBOARD.load(Ordering::Acquire) {
                            suppress_start_menu();
                            let _ =
                                PostMessageW(Some(target), WM_SHOW_CLIPBOARD, WPARAM(0), LPARAM(0));
                            return LRESULT(1);
                        }
                        if kb.vkCode == VK_OEM_PERIOD.0 as u32 && HK_EMOJI.load(Ordering::Acquire) {
                            suppress_start_menu();
                            let _ = PostMessageW(Some(target), WM_SHOW_EMOJI, WPARAM(0), LPARAM(0));
                            return LRESULT(1);
                        }
                    } else if !target.0.is_null() {
                        TARGET_HWND.store(0, Ordering::Relaxed);
                    }
                }
            }
        }
    }
    let hh = HHOOK(KEY_HOOK.load(Ordering::Relaxed) as *mut _);
    CallNextHookEx(Some(hh), code, wparam, lparam)
}

/// Installs the lightweight in-process `WH_KEYBOARD_LL` hook for `Win+V` and `Win+.`.
///
/// The hook lives on its own thread with a message loop. Windows calls a low-level hook back on
/// the thread that installed it, and drops the hook if that thread is slow to answer. Running it
/// on the UI thread would let a busy UI (a big folder listing, a repaint) make the system drop
/// the hook silently, so it runs on a dedicated thread that does nothing else.
pub fn install_hotkeys(hwnd: HWND, instance: HINSTANCE, clipboard: bool, emoji: bool) {
    HOST_HWND.store(hwnd.0 as isize, Ordering::Release);
    HOST_MODULE.store(instance.0 as isize, Ordering::Release);
    apply_hotkeys(clipboard, emoji);
}

/// Turns the two global chords on or off, independently.
///
/// With both off the low-level hook is removed entirely rather than left installed and ignoring
/// keys: no keyboard event on the machine passes through this process, Windows' own Clipboard
/// History and Emoji panel keep working, and the hook thread exits.
pub fn apply_hotkeys(clipboard: bool, emoji: bool) {
    HK_CLIPBOARD.store(clipboard, Ordering::Release);
    HK_EMOJI.store(emoji, Ordering::Release);
    let want = clipboard || emoji;
    if HOOK_WANTED.swap(want, Ordering::AcqRel) == want {
        return;
    }
    if !want {
        uninstall_hotkeys();
        return;
    }
    let (hwnd, module) = (
        HOST_HWND.load(Ordering::Acquire),
        HOST_MODULE.load(Ordering::Acquire),
    );
    if hwnd == 0 {
        // Started from Settings before the window existed; install_hotkeys applies again later.
        HOOK_WANTED.store(false, Ordering::Release);
        return;
    }
    let instance_raw = module;
    TARGET_HWND.store(hwnd, Ordering::Relaxed);
    std::thread::spawn(move || unsafe {
        let module = HINSTANCE(instance_raw as *mut _);
        let Ok(hh) = SetWindowsHookExW(WH_KEYBOARD_LL, Some(kb_hook_proc), Some(module), 0) else {
            // Let the next apply() try again instead of believing a hook is running.
            HOOK_WANTED.store(false, Ordering::Release);
            TARGET_HWND.store(0, Ordering::Relaxed);
            return;
        };
        KEY_HOOK.store(hh.0 as isize, Ordering::Relaxed);
        HOOK_THREAD.store(GetCurrentThreadId(), Ordering::Relaxed);
        // Pump messages until uninstall posts WM_QUIT. The hook is called during this loop.
        let mut msg = windows::Win32::UI::WindowsAndMessaging::MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).0 > 0 {}
        // Only clear the shared state if it still refers to this hook.
        let _ = KEY_HOOK.compare_exchange(hh.0 as isize, 0, Ordering::Relaxed, Ordering::Relaxed);
        let _ = HOOK_THREAD.compare_exchange(
            GetCurrentThreadId(),
            0,
            Ordering::Relaxed,
            Ordering::Relaxed,
        );
        let _ = UnhookWindowsHookEx(hh);
    });
}

pub fn uninstall_hotkeys() {
    // Stop intercepting before anything else: with no target the hook must not swallow keys.
    HOOK_WANTED.store(false, Ordering::Release);
    TARGET_HWND.store(0, Ordering::Relaxed);
    let tid = HOOK_THREAD.swap(0, Ordering::Relaxed);
    if tid != 0 {
        unsafe {
            let _ = PostThreadMessageW(tid, WM_QUIT, WPARAM(0), LPARAM(0));
        }
    }
}
