//! Win32 host for the UI core: window, custom frame (Snap Layouts keep working), input translation,
//! painting through Direct2D, timers, and executing the UI's effects (menus, shell calls, ...).

use std::path::{Path, PathBuf};
use std::sync::mpsc::channel;
use std::sync::Arc;
use std::time::Instant;

use windows::core::{w, Result, PCWSTR};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Dwm::DwmFlush;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::DataExchange::COPYDATASTRUCT;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::CreateMutexW;
use windows::Win32::UI::HiDpi::{
    AdjustWindowRectExForDpi, GetDpiForWindow, GetSystemMetricsForDpi,
};
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::config::Config;
use crate::icons;
use crate::msg::{Notifier, WM_APP_MSG};
use crate::platform::wide;
use crate::render::Gfx;
use crate::scene::{rgba, ImageKey, ImageStore, Scene};
use crate::shell::{self, MenuResult, Op, OWN_BASE};
use crate::theme;
use crate::ui::layout::TAB_H;
use crate::ui::{App, Button, Cursor, Effect, Hit, Input, Location, Mods};

const TIMER_THEME: usize = 50;
const TIMER_IDLE_TRIM: usize = 51;
const TIMER_DEVICES: usize = 52;
const WM_MOUSELEAVE: u32 = 0x02A3;
const WM_NCMOUSELEAVE: u32 = 0x02A2;
const WM_CLIPBOARDUPDATE: u32 = 0x031D;
const COPYDATA_OPEN_TAB: usize = 0x4558_5054;
const SINGLE_INSTANCE_MUTEX: PCWSTR = w!("Local\\TExplorer_SingleInstance");

/// Acquires the single-instance named mutex. If another instance is already running, forwards
/// the launch intent (`folder`, `file`, or `/select,"file"`) via `WM_COPYDATA` so it opens in
/// a new tab in <15ms, brings the window forward, and returns `None`.
pub fn try_forward_or_claim_instance(
    intent: &crate::default_handler::LaunchIntent,
) -> Option<HANDLE> {
    if intent.background {
        // Silent background launch should not pop open an existing instance.
        unsafe {
            let hmutex = CreateMutexW(None, false, SINGLE_INSTANCE_MUTEX).ok()?;
            if GetLastError() == ERROR_ALREADY_EXISTS {
                let _ = CloseHandle(hmutex);
                return None;
            }
            return Some(hmutex);
        }
    }
    unsafe {
        let hmutex = CreateMutexW(None, false, SINGLE_INSTANCE_MUTEX).ok()?;
        if GetLastError() == ERROR_ALREADY_EXISTS {
            if let Ok(existing) = FindWindowW(w!("TExplorerWindow"), None) {
                if !existing.0.is_null() {
                    let wpath = wide(&intent.raw_target);
                    let cds = COPYDATASTRUCT {
                        dwData: COPYDATA_OPEN_TAB,
                        cbData: (wpath.len() * 2) as u32,
                        lpData: wpath.as_ptr() as *mut _,
                    };
                    let mut res = 0usize;
                    let _ = SendMessageTimeoutW(
                        existing,
                        WM_COPYDATA,
                        WPARAM(0),
                        LPARAM(&cds as *const COPYDATASTRUCT as isize),
                        SMTO_ABORTIFHUNG,
                        1500,
                        Some(&mut res),
                    );
                    let _ = ShowWindow(
                        existing,
                        if IsIconic(existing).as_bool() {
                            SW_RESTORE
                        } else {
                            SW_SHOW
                        },
                    );
                    let _ = SetForegroundWindow(existing);
                    let _ = CloseHandle(hmutex);
                    return None;
                }
            }
        }
        Some(hmutex)
    }
}

struct Host {
    hwnd: HWND,
    app: App,
    gfx: Gfx,
    scene: Scene,
    tracking: bool,
    high_surrogate: Option<u16>,
    /// Native shell preview handler shown in the preview pane.
    native_preview: Option<crate::preview::NativePreview>,
    clipboard: Box<crate::clipboard::ClipboardManager>,
    emoji: Box<crate::emoji_picker::EmojiPicker>,
    /// True only when the user explicitly clicked "Quit" in the tray menu.
    quitting: bool,
    /// Refresh passes still owed after a device came or went. Windows says a device arrived as soon
    /// as its driver runs, while the shell takes longer to list it (glint's `is_one_to_come`), so one
    /// look is often a look too early; the count keeps the looks coming until the list has had its
    /// chance. See `volumes` and `shell::forget_devices`.
    device_passes: u8,
}

unsafe fn host<'a>(hwnd: HWND) -> Option<&'a mut Host> {
    (GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut Host).as_mut()
}

fn lo(l: LPARAM) -> i32 {
    (l.0 & 0xffff) as i16 as i32
}

fn hi(l: LPARAM) -> i32 {
    ((l.0 >> 16) & 0xffff) as i16 as i32
}

fn mods() -> Mods {
    unsafe {
        Mods {
            ctrl: GetKeyState(VK_CONTROL.0 as i32) < 0,
            shift: GetKeyState(VK_SHIFT.0 as i32) < 0,
            alt: GetKeyState(VK_MENU.0 as i32) < 0,
        }
    }
}

pub fn run(intent: crate::default_handler::LaunchIntent) -> Result<()> {
    let cfg = Config::load();
    let theme = theme::load(cfg.theme, cfg.mica);
    let (tx, rx) = channel();
    let notifier = Notifier::new(tx);
    let images = Arc::new(ImageStore::default());

    let start_bg = intent.background;
    // A file argument or /select,"file" opens its parent folder with that exact file selected;
    // otherwise default to Downloads.
    let (loc, select) = match intent.folder {
        Some(p) if p.is_dir() => (Location::Folder(p), intent.select_file),
        Some(p) if p.exists() => (
            p.parent()
                .map(|d| Location::Folder(d.to_path_buf()))
                .unwrap_or(Location::ThisPc),
            p.file_name().map(|n| n.to_string_lossy().into_owned()),
        ),
        _ => crate::platform::known_folder(&windows::Win32::UI::Shell::FOLDERID_Downloads)
            .filter(|p| p.is_dir())
            .map(|p| (Location::Folder(p), None))
            .unwrap_or((Location::ThisPc, None)),
    };

    unsafe {
        // Set process dark mode BEFORE creating any window/menu so Win32 shell popups
        // ("Show more options") always inherit dark mode on Windows 11.
        theme::init_dark_mode(&theme);

        let instance = GetModuleHandleW(None)?;
        let class = w!("TExplorerWindow");
        let bg_brush = CreateSolidBrush(theme::bg_colorref(&theme));
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            style: CS_HREDRAW | CS_VREDRAW | CS_DBLCLKS,
            lpfnWndProc: Some(wndproc),
            hInstance: instance.into(),
            hCursor: LoadCursorW(None, IDC_ARROW)?,
            hbrBackground: bg_brush,
            lpszClassName: class,
            hIcon: app_icon(instance.into(), SM_CXICON),
            hIconSm: app_icon(instance.into(), SM_CXSMICON),
            ..Default::default()
        };
        RegisterClassExW(&wc);

        let (x, y, w, h, maximized) = initial_placement(&cfg);
        let hwnd = CreateWindowExW(
            WINDOW_EX_STYLE::default(),
            class,
            w!("T-explorer"),
            // Clip children so Direct2D never paints over a hosted preview handler.
            WS_OVERLAPPEDWINDOW | WS_CLIPCHILDREN,
            x,
            y,
            w,
            h,
            None,
            None,
            Some(instance.into()),
            None,
        )?;
        crate::platform::set_main_hwnd(hwnd);
        // Lazy indexing only (never eagerly load the 160MB drive index into RAM on startup!).
        // Everything IPC handles instant MFT search with zero memory overhead when running.
        SetTimer(Some(hwnd), TIMER_IDLE_TRIM, 4000, None);
        let _ = SetWindowPos(
            hwnd,
            None,
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED,
        );
        theme::apply_to_window(hwnd, &theme);
        theme::apply_to_menus(&theme);

        let mut gfx = Gfx::new()?;
        gfx.set_text_scale(theme.text_scale);

        // Install system tray icon & global Win+V / Win+. keyboard hook (0% idle CPU).
        crate::tray::add_tray_icon(hwnd, app_icon(instance.into(), SM_CXSMICON));
        crate::tray::install_hotkeys(
            hwnd,
            instance.into(),
            cfg.hotkey_clipboard,
            cfg.hotkey_emoji,
        );
        // Hand anything the old private Recycle Bin still holds over to Windows' own bin, once.
        crate::trash::migrate_legacy_bin(hwnd, notifier.clone());
        // An auto-start entry written by an older build launches the exe with no `--background`, so
        // signing in opened a window even though the Settings toggle looked enabled. Quiet it down.
        if crate::default_handler::repair_autostart().unwrap_or(false) {
            println!("repaired a non-silent auto-start entry");
        }
        let clipboard = crate::clipboard::ClipboardManager::new(
            hwnd,
            theme.clone(),
            cfg.clipboard_clear_on_reboot,
        );
        crate::clipboard::spawn_screenshot_watcher(notifier.clone());
        let emoji = crate::emoji_picker::EmojiPicker::new(theme.clone());
        let ui_scale = cfg.ui_scale;
        let mut app = App::new(cfg, theme, notifier.clone(), rx, images, loc);
        app.scale = (GetDpiForWindow(hwnd) as f32 / 96.0) * ui_scale;
        let mut rc = RECT::default();
        let _ = GetClientRect(hwnd, &mut rc);
        app.size = (
            (rc.right.max(1) as f32) / app.scale,
            (rc.bottom.max(1) as f32) / app.scale,
        );
        if let Some(name) = select {
            app.tab_mut().pending_select = Some((name, false));
        }
        let h_box = Box::new(Host {
            hwnd,
            app,
            gfx,
            scene: Scene::default(),
            tracking: false,
            high_surrogate: None,
            native_preview: None,
            clipboard,
            emoji,
            quitting: false,
            device_passes: 0,
        });
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, Box::into_raw(h_box) as isize);
        notifier.set_hwnd(hwnd);
        shell::register_drop_target(
            hwnd,
            Box::new(DropBridge {
                hwnd: hwnd.0 as isize,
            }),
        );
        if !start_bg {
            // Cloak the window during ShowWindow so Windows never flashes an uninitialized white
            // frame before our dark/OLED Direct2D frame is composited!
            let cloak = windows::core::BOOL(1);
            let _ = windows::Win32::Graphics::Dwm::DwmSetWindowAttribute(
                hwnd,
                windows::Win32::Graphics::Dwm::DWMWA_CLOAK,
                &cloak as *const _ as _,
                4,
            );
            let _ = ShowWindow(
                hwnd,
                if maximized {
                    SW_SHOWMAXIMIZED
                } else {
                    SW_SHOWNORMAL
                },
            );
            if let Some(host_ref) = host(hwnd) {
                host_ref.app.open_anim = 0.0;
                paint(host_ref);
                let _ = DwmFlush();
            }
            flush(hwnd);
            let uncloak = windows::core::BOOL(0);
            let _ = windows::Win32::Graphics::Dwm::DwmSetWindowAttribute(
                hwnd,
                windows::Win32::Graphics::Dwm::DWMWA_CLOAK,
                &uncloak as *const _ as _,
                4,
            );
            let _ = UpdateWindow(hwnd);
        } else {
            // Silent tray start: immediately trim memory.
            crate::platform::trim_working_set();
        }

        let mut msg = MSG::default();
        let mut last_frame = Instant::now();
        let mut was_animating = false;
        'outer: loop {
            let animating = host(hwnd).is_some_and(|h| h.app.is_animating());
            if animating {
                if !was_animating {
                    last_frame = Instant::now();
                }
                while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                    if msg.message == WM_QUIT {
                        break 'outer;
                    }
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
                if let Some(h) = host(hwnd) {
                    let now = Instant::now();
                    let dt = now
                        .duration_since(last_frame)
                        .as_secs_f32()
                        .clamp(1.0 / 240.0, 1.0 / 24.0);
                    let still = h.app.tick_animation(dt);
                    paint(h);
                    h.app.dirty = false;
                    let _ = DwmFlush();
                    last_frame = now;
                    was_animating = still;
                } else {
                    break 'outer;
                }
            } else {
                was_animating = false;
                if !GetMessageW(&mut msg, None, 0, 0).as_bool() {
                    break 'outer;
                }
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
    }
    Ok(())
}

unsafe fn app_icon(instance: HINSTANCE, metric: SYSTEM_METRICS_INDEX) -> HICON {
    let size = GetSystemMetrics(metric);
    LoadImageW(
        Some(instance),
        PCWSTR(1 as _),
        IMAGE_ICON,
        size,
        size,
        LR_DEFAULTCOLOR | LR_SHARED,
    )
    .map(|h| HICON(h.0))
    .unwrap_or_default()
}

/// Saved placement if it's still on a connected monitor, else 80% of the work area, centered.
unsafe fn initial_placement(cfg: &Config) -> (i32, i32, i32, i32, bool) {
    if let Some([l, t, r, b, max]) = cfg.window {
        let rect = RECT {
            left: l + 40,
            top: t,
            right: r - 40,
            bottom: t + 40,
        };
        if r - l >= 400
            && b - t >= 300
            && !MonitorFromRect(&rect, MONITOR_DEFAULTTONULL).is_invalid()
        {
            return (l, t, r - l, b - t, max != 0);
        }
    }
    let mut work = RECT::default();
    let _ = SystemParametersInfoW(
        SPI_GETWORKAREA,
        0,
        Some(&mut work as *mut _ as _),
        SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
    );
    let (ww, wh) = (
        (work.right - work.left).max(800),
        (work.bottom - work.top).max(600),
    );
    let (w, h) = ((ww * 4 / 5).max(560), (wh * 4 / 5).max(360));
    (
        work.left + (ww - w) / 2,
        work.top + (wh - h) / 2,
        w,
        h,
        false,
    )
}

unsafe fn save_placement(hwnd: HWND, cfg: &mut Config) {
    let mut wp = WINDOWPLACEMENT {
        length: std::mem::size_of::<WINDOWPLACEMENT>() as u32,
        ..Default::default()
    };
    if GetWindowPlacement(hwnd, &mut wp).is_err() {
        return;
    }
    let maximized = wp.showCmd == SW_SHOWMAXIMIZED.0 as u32
        || (wp.showCmd == SW_SHOWMINIMIZED.0 as u32
            && (wp.flags.0 & WPF_RESTORETOMAXIMIZED.0) != 0);
    // rcNormalPosition is in workspace coordinates; convert to screen coordinates.
    let mut r = wp.rcNormalPosition;
    let mut mi = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    if GetMonitorInfoW(MonitorFromRect(&r, MONITOR_DEFAULTTONEAREST), &mut mi).as_bool() {
        let (dx, dy) = (
            mi.rcWork.left - mi.rcMonitor.left,
            mi.rcWork.top - mi.rcMonitor.top,
        );
        r = RECT {
            left: r.left + dx,
            top: r.top + dy,
            right: r.right + dx,
            bottom: r.bottom + dy,
        };
    }
    cfg.window = Some([r.left, r.top, r.right, r.bottom, maximized as i32]);
}

/// Provides bitmaps to the renderer: shell icons are extracted on first use, thumbnails come
/// from the workers through the image store.
fn provider(images: &ImageStore) -> impl Fn(&ImageKey) -> Option<Arc<crate::scene::Bitmap>> + '_ {
    move |key| {
        if let Some(b) = images.get(key) {
            return Some(b);
        }
        match *key {
            ImageKey::SysIcon { index, list } => {
                let bmp = icons::extract(index, list)?;
                images.put(*key, bmp);
                images.get(key)
            }
            ImageKey::Thumb(_) | ImageKey::Lightbox(_) => None,
        }
    }
}

unsafe fn paint(h: &mut Host) {
    let Host {
        hwnd,
        app,
        gfx,
        scene,
        ..
    } = h;
    gfx.set_dpi_scale(app.scale);
    app.paint(scene, gfx);
    let clear = if app.theme.mica {
        rgba(0, 0, 0, 0.0)
    } else {
        app.theme.content
    };
    let images = app.images.clone();
    let p = provider(&images);
    if !gfx.draw(*hwnd, scene, app.scale, clear, &p) {
        // Device lost: repaint with a fresh target.
        let _ = InvalidateRect(Some(*hwnd), None, false);
    }
}

extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| unsafe {
        if let Some(r) = shell::forward_menu_msg(msg, wparam, lparam) {
            return r;
        }
        let r = handle(hwnd, msg, wparam, lparam);
        flush(hwnd);
        r
    }))
    .unwrap_or_else(|_| unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) })
}

fn to_input_point(h: &Host, l: LPARAM) -> (f32, f32) {
    (lo(l) as f32 / h.app.scale, hi(l) as f32 / h.app.scale)
}

unsafe fn handle(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    // Remove the standard caption but keep the resize borders; the tab strip is the title bar.
    if msg == WM_NCCALCSIZE && lparam.0 != 0 {
        let style = GetWindowLongPtrW(hwnd, GWL_STYLE) as u32;
        if style & WS_CAPTION.0 == WS_CAPTION.0 {
            let r = if wparam.0 != 0 {
                &mut (*(lparam.0 as *mut NCCALCSIZE_PARAMS)).rgrc[0]
            } else {
                &mut *(lparam.0 as *mut RECT)
            };
            let dpi = GetDpiForWindow(hwnd);
            let pad = GetSystemMetricsForDpi(SM_CXPADDEDBORDER, dpi);
            let fx = GetSystemMetricsForDpi(SM_CXFRAME, dpi) + pad;
            let fy = GetSystemMetricsForDpi(SM_CYFRAME, dpi) + pad;
            r.left += fx;
            r.right -= fx;
            r.bottom -= fy;
            if IsZoomed(hwnd).as_bool() {
                r.top += fy;
            }
            return LRESULT(0);
        }
    }
    if msg == WM_DESTROY {
        let _ = KillTimer(Some(hwnd), TIMER_THEME);
        let _ = KillTimer(Some(hwnd), TIMER_IDLE_TRIM);
        let _ = KillTimer(Some(hwnd), TIMER_DEVICES);
        crate::tray::uninstall_hotkeys();
        crate::tray::remove_tray_icon(hwnd);
        let _ = windows::Win32::System::Ole::RevokeDragDrop(hwnd);
        let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut Host;
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
        if !ptr.is_null() {
            let mut owned = Box::from_raw(ptr);
            save_placement(hwnd, &mut owned.app.cfg);
            owned.app.cfg.save();
            owned.clipboard.shutdown(hwnd);
            owned.emoji.shutdown();
            for t in owned.app.tabs {
                t.close();
            }
        }
        PostQuitMessage(0);
        return LRESULT(0);
    }
    let Some(h) = host(hwnd) else {
        return DefWindowProcW(hwnd, msg, wparam, lparam);
    };
    if msg == crate::tray::taskbar_created_msg() && msg != 0 {
        if let Ok(inst) = GetModuleHandleW(None) {
            crate::tray::add_tray_icon(hwnd, app_icon(inst.into(), SM_CXSMICON));
        }
        return LRESULT(0);
    }
    match msg {
        WM_PAINT => {
            let _ = ValidateRect(Some(hwnd), None);
            paint(h);
            LRESULT(0)
        }
        WM_ERASEBKGND => LRESULT(1),
        WM_SIZE => {
            let (w, ht) = (
                (lparam.0 & 0xffff) as u32,
                ((lparam.0 >> 16) & 0xffff) as u32,
            );
            if wparam.0 == SIZE_MINIMIZED as usize || w == 0 || ht == 0 {
                h.gfx.trim_bitmaps();
                crate::platform::trim_working_set();
                return LRESULT(0);
            }
            let s = h.app.scale.max(0.25);
            h.gfx.resize(w, ht);
            h.app.size = (w as f32 / s, ht as f32 / s);
            h.app.maximized = IsZoomed(hwnd).as_bool();
            h.app.request_thumbnails();
            h.app.invalidate();
            LRESULT(0)
        }
        WM_APP_MSG => {
            h.app.drain();
            if !h.app.pending_clip_shots.is_empty() {
                let shots = std::mem::take(&mut h.app.pending_clip_shots);
                for p in shots {
                    h.clipboard.ingest_screenshot_file(&p);
                }
            }
            LRESULT(0)
        }
        WM_CLIPBOARDUPDATE => {
            h.clipboard.on_clipboard_update(hwnd);
            LRESULT(0)
        }
        crate::tray::WM_SHOW_CLIPBOARD => {
            h.emoji.hide();
            h.clipboard.toggle_popup(hwnd);
            LRESULT(0)
        }
        crate::tray::WM_SHOW_EMOJI => {
            h.clipboard.hide();
            h.emoji.toggle_popup(hwnd);
            LRESULT(0)
        }
        crate::tray::WM_TRAY_ICON => {
            let ev = (lparam.0 & 0xffff) as u32;
            match ev {
                // NIN_SELECT / NIN_KEYSELECT are what version-4 icons send for a click.
                WM_LBUTTONUP
                | WM_LBUTTONDBLCLK
                | crate::tray::NIN_SELECT
                | crate::tray::NIN_KEYSELECT => {
                    show_main_window(hwnd);
                }
                WM_RBUTTONUP | WM_CONTEXTMENU => {
                    if let Some(cmd) = crate::tray::show_tray_menu(hwnd) {
                        match cmd {
                            crate::tray::TRAY_CMD_OPEN => show_main_window(hwnd),
                            crate::tray::TRAY_CMD_CLIPBOARD => {
                                h.emoji.hide();
                                h.clipboard.toggle_popup(hwnd);
                            }
                            crate::tray::TRAY_CMD_EMOJI => {
                                h.clipboard.hide();
                                h.emoji.toggle_popup(hwnd);
                            }
                            crate::tray::TRAY_CMD_SETTINGS => {
                                show_main_window(hwnd);
                                if !h.app.settings_open {
                                    h.app.toggle_settings();
                                }
                            }
                            crate::tray::TRAY_CMD_QUIT => {
                                h.quitting = true;
                                let _ = DestroyWindow(hwnd);
                            }
                            _ => {}
                        }
                    }
                }
                _ => {}
            }
            LRESULT(0)
        }
        WM_CLOSE => {
            if !h.quitting {
                // Close-to-tray: release cached thumbnails & GPU bitmaps so background RAM is minimal.
                save_placement(hwnd, &mut h.app.cfg);
                h.app.cfg.save();
                let _ = ShowWindow(hwnd, SW_HIDE);
                for t in &mut h.app.tabs {
                    for e in &mut t.entries {
                        if matches!(
                            e.thumb,
                            crate::fs::Thumb::Ready(_, _) | crate::fs::Thumb::Pending(_)
                        ) {
                            e.thumb = crate::fs::Thumb::Unknown;
                        }
                    }
                }
                h.app.images.retain_thumbs(|_| false);
                h.gfx.trim_bitmaps();
                crate::platform::trim_working_set();
                return LRESULT(0);
            }
            let _ = DestroyWindow(hwnd);
            LRESULT(0)
        }
        WM_ENDSESSION => {
            if wparam.0 != 0 {
                save_placement(hwnd, &mut h.app.cfg);
                h.app.cfg.save();
            }
            LRESULT(0)
        }
        WM_COPYDATA => {
            let cds = lparam.0 as *const COPYDATASTRUCT;
            if !cds.is_null() && (*cds).dwData == COPYDATA_OPEN_TAB {
                let raw =
                    if !(*cds).lpData.is_null() && (*cds).cbData >= 2 && (*cds).cbData <= 65_536 {
                        let units = std::slice::from_raw_parts(
                            (*cds).lpData as *const u16,
                            ((*cds).cbData as usize) / 2,
                        );
                        crate::platform::from_wide(units)
                    } else {
                        String::new()
                    };
                // Launching T-explorer with NO path (e.g. Start menu / desktop / taskbar)
                // just restores the existing window instead of spawning duplicate Downloads tabs!
                if raw.trim().is_empty() {
                    show_main_window(hwnd);
                    h.app.invalidate();
                    return LRESULT(1);
                }
                let (folder, select) = crate::default_handler::parse_target_str(&raw);
                let loc = folder
                    .filter(|p| p.is_dir())
                    .map(Location::Folder)
                    .unwrap_or(Location::ThisPc);
                // Reuse an existing tab already showing this exact folder instead of duplicating it.
                let existing_idx = if let Location::Folder(ref target_p) = loc {
                    let tk = crate::platform::folder_key(target_p);
                    h.app.tabs.iter().position(|t| match &t.loc {
                        Location::Folder(p) => crate::platform::folder_key(p) == tk,
                        _ => false,
                    })
                } else {
                    None
                };
                if let Some(ti) = existing_idx {
                    h.app.activate_tab(ti);
                    if let Some(name) = select {
                        let pos = h.app.tab().position_of_name(&name);
                        if let Some(p) = pos {
                            h.app.tab_mut().select_only(p);
                            h.app.ensure_visible(p);
                        } else {
                            h.app.tab_mut().pending_select = Some((name, false));
                        }
                    }
                } else {
                    h.app.new_tab(loc);
                    if let Some(name) = select {
                        h.app.tab_mut().pending_select = Some((name, false));
                    }
                }
                show_main_window(hwnd);
                h.app.invalidate();
                return LRESULT(1);
            }
            LRESULT(0)
        }
        WM_MOUSEMOVE => {
            if !h.tracking {
                let mut tme = TRACKMOUSEEVENT {
                    cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                    dwFlags: TME_LEAVE,
                    hwndTrack: hwnd,
                    dwHoverTime: 0,
                };
                let _ = TrackMouseEvent(&mut tme);
                h.tracking = true;
            }
            if h.app.caption_hover != 0 {
                h.app.caption_hover = 0;
                h.app.invalidate();
            }
            let (x, y) = to_input_point(h, lparam);
            let before = (h.app.hover, h.app.cursor());
            h.app.input(Input::Move { x, y }, &h.gfx);
            // Only repaint when something visible changed (hover or a drag in progress).
            if before == (h.app.hover, h.app.cursor())
                && matches!(h.app.drag, crate::ui::Drag::None)
            {
                h.app.dirty = false;
            }
            LRESULT(0)
        }
        WM_MOUSELEAVE => {
            h.tracking = false;
            h.app.input(Input::Leave, &h.gfx);
            LRESULT(0)
        }
        WM_LBUTTONDOWN | WM_LBUTTONDBLCLK | WM_RBUTTONDOWN | WM_MBUTTONDOWN | WM_XBUTTONDOWN => {
            let (x, y) = to_input_point(h, lparam);
            let button = match msg {
                WM_RBUTTONDOWN => Button::Right,
                WM_MBUTTONDOWN => Button::Middle,
                WM_XBUTTONDOWN => {
                    if ((wparam.0 >> 16) & 0xffff) as u16 == XBUTTON1 {
                        Button::Back
                    } else {
                        Button::Forward
                    }
                }
                _ => Button::Left,
            };
            let _ = SetFocus(Some(hwnd));
            h.app.input(
                Input::Down {
                    x,
                    y,
                    button,
                    double: msg == WM_LBUTTONDBLCLK,
                    mods: mods(),
                },
                &h.gfx,
            );
            LRESULT(if msg == WM_XBUTTONDOWN { 1 } else { 0 })
        }
        WM_LBUTTONUP | WM_RBUTTONUP | WM_MBUTTONUP => {
            if msg == WM_LBUTTONUP && h.app.caption_pressed != 0 {
                let pressed = std::mem::take(&mut h.app.caption_pressed);
                let mut pt = POINT {
                    x: lo(lparam),
                    y: hi(lparam),
                };
                let _ = ClientToScreen(hwnd, &mut pt);
                if nc_hit_test(h, pt.x, pt.y) == pressed {
                    perform_caption_action(hwnd, pressed);
                }
                h.app.invalidate();
                return LRESULT(0);
            }
            let (x, y) = to_input_point(h, lparam);
            let button = match msg {
                WM_RBUTTONUP => Button::Right,
                WM_MBUTTONUP => Button::Middle,
                _ => Button::Left,
            };
            h.app.input(
                Input::Up {
                    x,
                    y,
                    button,
                    mods: mods(),
                },
                &h.gfx,
            );
            LRESULT(0)
        }
        WM_CAPTURECHANGED => {
            if !matches!(h.app.drag, crate::ui::Drag::None) && HWND(lparam.0 as *mut _) != hwnd {
                h.app.input(Input::CaptureLost, &h.gfx);
            }
            LRESULT(0)
        }
        WM_MOUSEWHEEL | WM_MOUSEHWHEEL => {
            let mut pt = POINT {
                x: lo(lparam),
                y: hi(lparam),
            };
            let _ = ScreenToClient(hwnd, &mut pt);
            let delta = ((wparam.0 >> 16) & 0xffff) as i16 as f32 / 120.0;
            let (x, y) = (pt.x as f32 / h.app.scale, pt.y as f32 / h.app.scale);
            h.app.input(
                Input::Wheel {
                    x,
                    y,
                    delta,
                    horizontal: msg == WM_MOUSEHWHEEL,
                    mods: mods(),
                },
                &h.gfx,
            );
            LRESULT(0)
        }
        // Keyboard context menu (Menu key, Shift+F10) arrives as WM_CONTEXTMENU at (-1, -1).
        WM_CONTEXTMENU if lparam.0 as i32 == -1 => {
            h.app.input(
                Input::Key {
                    vk: 0x5D,
                    mods: mods(),
                },
                &h.gfx,
            );
            LRESULT(0)
        }
        WM_KEYDOWN if wparam.0 == 0x5D => LRESULT(0),
        WM_KEYDOWN => {
            h.app.input(
                Input::Key {
                    vk: wparam.0 as u32,
                    mods: mods(),
                },
                &h.gfx,
            );
            LRESULT(0)
        }
        WM_SYSKEYDOWN => {
            let vk = wparam.0 as u32;
            // Alt+Left/Right/Up/D/Enter are ours; everything else (Alt+F4, Alt+Space) is the system's.
            if matches!(vk, 0x25 | 0x26 | 0x27 | 0x44 | 0x0D | 0x50) {
                h.app.input(Input::Key { vk, mods: mods() }, &h.gfx);
                LRESULT(0)
            } else {
                DefWindowProcW(hwnd, msg, wparam, lparam)
            }
        }
        WM_SYSCHAR if matches!(wparam.0 as u8, b'd' | b'D' | b'\r') => LRESULT(0),
        WM_CHAR => {
            let u = wparam.0 as u16;
            let c = if (0xD800..0xDC00).contains(&u) {
                h.high_surrogate = Some(u);
                None
            } else if (0xDC00..0xE000).contains(&u) {
                h.high_surrogate
                    .take()
                    .and_then(|hs| char::decode_utf16([hs, u]).next())
                    .and_then(|r| r.ok())
            } else {
                h.high_surrogate = None;
                char::from_u32(u as u32)
            };
            if let Some(c) = c.filter(|c| !c.is_control()) {
                h.app.input(Input::Char(c), &h.gfx);
            }
            LRESULT(0)
        }
        WM_TIMER => {
            if wparam.0 == TIMER_THEME {
                let _ = KillTimer(Some(hwnd), TIMER_THEME);
                apply_theme(h);
            } else if wparam.0 == crate::clipboard::TIMER_CLIPBOARD_RETRY {
                h.clipboard.retry_capture(hwnd);
            } else if wparam.0 == TIMER_DEVICES {
                let _ = KillTimer(Some(hwnd), TIMER_DEVICES);
                crate::shell::forget_devices();
                h.app.nav.refresh_drives();
                for i in 0..h.app.tabs.len() {
                    if h.app.tabs[i].loc == Location::ThisPc
                        || matches!(h.app.tabs[i].loc, Location::Shell(_))
                    {
                        let loc = h.app.tabs[i].loc.clone();
                        h.app.load(i, loc, true);
                    }
                }
                if h.device_passes > 1 {
                    h.device_passes -= 1;
                    let _ = SetTimer(Some(hwnd), TIMER_DEVICES, 700, None);
                } else {
                    h.device_passes = 0;
                }
                h.app.invalidate();
            } else if wparam.0 == TIMER_IDLE_TRIM {
                if !h.app.is_animating() && h.app.pool.pending() == 0 {
                    h.app.release_thumbnails();
                    h.gfx.trim_bitmaps();
                    crate::platform::trim_working_set();
                }
            } else {
                h.app.on_timer(wparam.0);
            }
            LRESULT(0)
        }
        WM_SETCURSOR if (lparam.0 & 0xffff) as u32 == HTCLIENT => {
            let id = match h.app.cursor() {
                Cursor::SizeWE => IDC_SIZEWE,
                Cursor::IBeam => IDC_IBEAM,
                Cursor::Arrow => IDC_ARROW,
            };
            if let Ok(c) = LoadCursorW(None, id) {
                SetCursor(Some(c));
            }
            LRESULT(1)
        }
        WM_NCHITTEST => {
            let d = DefWindowProcW(hwnd, msg, wparam, lparam);
            if d.0 != HTCLIENT as isize {
                return d;
            }
            LRESULT(nc_hit_test(h, lo(lparam), hi(lparam)) as isize)
        }
        WM_NCMOUSEMOVE => {
            let code = wparam.0 as u32;
            let code = if matches!(code, HTMINBUTTON | HTMAXBUTTON | HTCLOSE) {
                code
            } else {
                0
            };
            if code != h.app.caption_hover || h.app.hover != Hit::None {
                h.app.caption_hover = code;
                h.app.hover = Hit::None;
                h.app.invalidate();
            }
            let mut tme = TRACKMOUSEEVENT {
                cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                dwFlags: TME_LEAVE | TME_NONCLIENT,
                hwndTrack: hwnd,
                dwHoverTime: 0,
            };
            let _ = TrackMouseEvent(&mut tme);
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_NCMOUSELEAVE => {
            if h.app.caption_hover != 0 || h.app.caption_pressed != 0 {
                h.app.caption_hover = 0;
                h.app.caption_pressed = 0;
                h.app.invalidate();
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_NCLBUTTONDOWN | WM_NCLBUTTONDBLCLK
            if matches!(wparam.0 as u32, HTMINBUTTON | HTMAXBUTTON | HTCLOSE) =>
        {
            let code = wparam.0 as u32;
            if msg == WM_NCLBUTTONDBLCLK && code == HTMAXBUTTON {
                h.app.caption_pressed = 0;
                perform_caption_action(hwnd, HTMAXBUTTON);
                h.app.invalidate();
                return LRESULT(0);
            }
            h.app.caption_pressed = code;
            h.app.caption_hover = code;
            h.app.invalidate();
            LRESULT(0)
        }
        WM_NCLBUTTONUP => {
            let code = wparam.0 as u32;
            let pressed = std::mem::take(&mut h.app.caption_pressed);
            if pressed != 0 {
                h.app.invalidate();
            }
            if !matches!(code, HTMINBUTTON | HTMAXBUTTON | HTCLOSE) {
                return DefWindowProcW(hwnd, msg, wparam, lparam);
            }
            if pressed == code || pressed == 0 {
                perform_caption_action(hwnd, code);
            }
            LRESULT(0)
        }
        WM_ACTIVATE => {
            h.app.window_active = (wparam.0 & 0xffff) as u32 != WA_INACTIVE;
            if h.app.window_active {
                // Pins may have changed in File Explorer meanwhile.
                h.app.refresh_quick_access();
            }
            if !h.app.window_active {
                h.app.caption_hover = 0;
                h.app.caption_pressed = 0;
            }
            h.app.invalidate();
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_SETTINGCHANGE | WM_SYSCOLORCHANGE | WM_THEMECHANGED => {
            SetTimer(Some(hwnd), TIMER_THEME, 150, None);
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_DEVICECHANGE => {
            // DBT_DEVICEARRIVAL (0x8000), DBT_DEVICEREMOVECOMPLETE (0x8004), and
            // DBT_DEVNODES_CHANGED (0x0007 — fired by Windows when MTP/WPD phones connect).
            if matches!(wparam.0, 0x8000 | 0x8004 | 0x0007) {
                // glint's `device::forget`: what was remembered about the device that just came or
                // went is stale now, and an MTP phone may have numbered its files afresh.
                crate::shell::forget_devices();
                h.app.nav.refresh_drives();
                // (the shell is slower than the driver, so a few passes, not one: see `Host`)
                h.device_passes = 4;
                let _ = SetTimer(Some(hwnd), TIMER_DEVICES, 450, None);
            }
            LRESULT(1)
        }
        WM_DPICHANGED => {
            h.app.scale =
                ((((wparam.0 >> 16) & 0xffff) as f32 / 96.0) * h.app.cfg.ui_scale).max(0.25);
            if lparam.0 != 0 {
                let r = &*(lparam.0 as *const RECT);
                let _ = SetWindowPos(
                    hwnd,
                    None,
                    r.left,
                    r.top,
                    r.right - r.left,
                    r.bottom - r.top,
                    SWP_NOZORDER | SWP_NOACTIVATE,
                );
            }
            h.app.invalidate();
            LRESULT(0)
        }
        WM_GETMINMAXINFO => {
            if lparam.0 != 0 {
                let mmi = &mut *(lparam.0 as *mut MINMAXINFO);
                let s = h.app.scale.max(0.25);
                let mut r = RECT {
                    left: 0,
                    top: 0,
                    right: (560.0 * s) as i32,
                    bottom: (360.0 * s) as i32,
                };
                let style = WINDOW_STYLE(GetWindowLongPtrW(hwnd, GWL_STYLE) as u32);
                let _ = AdjustWindowRectExForDpi(
                    &mut r,
                    style,
                    false,
                    WINDOW_EX_STYLE::default(),
                    (s * 96.0) as u32,
                );
                mmi.ptMinTrackSize = POINT {
                    x: r.right - r.left,
                    y: r.bottom - r.top,
                };
            }
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

unsafe fn perform_caption_action(hwnd: HWND, code: u32) {
    match code {
        HTMINBUTTON => {
            let _ = ShowWindow(hwnd, SW_MINIMIZE);
        }
        HTMAXBUTTON => {
            let cmd = if IsZoomed(hwnd).as_bool() {
                SW_RESTORE
            } else {
                SW_MAXIMIZE
            };
            let _ = ShowWindow(hwnd, cmd);
        }
        HTCLOSE => {
            let _ = PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
        }
        _ => {}
    }
}

unsafe fn nc_hit_test(h: &Host, sx: i32, sy: i32) -> u32 {
    let mut pt = POINT { x: sx, y: sy };
    let _ = ScreenToClient(h.hwnd, &mut pt);
    let dpi = GetDpiForWindow(h.hwnd);
    let frame =
        GetSystemMetricsForDpi(SM_CYFRAME, dpi) + GetSystemMetricsForDpi(SM_CXPADDEDBORDER, dpi);
    let mut rc = RECT::default();
    let _ = GetClientRect(h.hwnd, &mut rc);
    let (x, y) = (pt.x as f32 / h.app.scale, pt.y as f32 / h.app.scale);
    let w = rc.right as f32 / h.app.scale;
    // Always give Close / Maximize / Minimize buttons top priority (even if modal/lightbox is open).
    if (0.0..TAB_H).contains(&y) && x >= w - crate::ui::layout::CAPTION_W * 3.0 && x <= w {
        if !IsZoomed(h.hwnd).as_bool() && pt.y < 3 {
            return if pt.x > rc.right - frame * 2 {
                HTTOPRIGHT
            } else {
                HTTOP
            };
        }
        let slot = ((w - x) / crate::ui::layout::CAPTION_W).floor() as i32;
        return match slot {
            0 => HTCLOSE,
            1 => HTMAXBUTTON,
            _ => HTMINBUTTON,
        };
    }
    if !IsZoomed(h.hwnd).as_bool() && pt.y < frame {
        return if pt.x < frame * 2 {
            HTTOPLEFT
        } else if pt.x > rc.right - frame * 2 {
            HTTOPRIGHT
        } else {
            HTTOP
        };
    }
    if y >= TAB_H {
        return HTCLIENT;
    }
    match h.app.hit_test(x, y) {
        // Returning HTMAXBUTTON is what makes Windows 11 show Snap Layouts on hover.
        Hit::Caption(code) => code,
        Hit::Tab(_) | Hit::TabClose(_) | Hit::NewTab => HTCLIENT,
        _ => HTCAPTION,
    }
}

unsafe fn show_main_window(hwnd: HWND) {
    if !IsWindowVisible(hwnd).as_bool() {
        let cloak = windows::core::BOOL(1);
        let _ = windows::Win32::Graphics::Dwm::DwmSetWindowAttribute(
            hwnd,
            windows::Win32::Graphics::Dwm::DWMWA_CLOAK,
            &cloak as *const _ as _,
            4,
        );
        let _ = ShowWindow(hwnd, SW_SHOW);
        if let Some(h) = host(hwnd) {
            h.app.open_anim = 0.0;
            h.app.request_thumbnails();
            paint(h);
            let _ = DwmFlush();
        }
        let uncloak = windows::core::BOOL(0);
        let _ = windows::Win32::Graphics::Dwm::DwmSetWindowAttribute(
            hwnd,
            windows::Win32::Graphics::Dwm::DWMWA_CLOAK,
            &uncloak as *const _ as _,
            4,
        );
    } else if IsIconic(hwnd).as_bool() {
        let _ = ShowWindow(hwnd, SW_RESTORE);
    }
    let _ = SetForegroundWindow(hwnd);
}

unsafe fn apply_theme(h: &mut Host) {
    // Preview handlers take colors at creation: recreate with the new theme.
    h.native_preview = None;
    h.app.preview.native_shown = None;
    let th = theme::load(h.app.cfg.theme, h.app.cfg.mica);
    theme::apply_to_window(h.hwnd, &th);
    theme::apply_to_menus(&th);
    h.gfx.set_text_scale(th.text_scale);
    h.clipboard.set_theme(th.clone());
    h.emoji.set_theme(th.clone());
    h.app.theme = th;
    h.app.invalidate();
}

fn client_to_screen(hwnd: HWND, scale: f32, x: f32, y: f32) -> POINT {
    let mut pt = POINT {
        x: (x * scale) as i32,
        y: (y * scale) as i32,
    };
    unsafe {
        let _ = ClientToScreen(hwnd, &mut pt);
    }
    pt
}

fn spawn_self(arg: Option<&Path>) {
    if let Ok(exe) = std::env::current_exe() {
        let mut cmd = std::process::Command::new(exe);
        cmd.arg("--new-window");
        if let Some(a) = arg {
            cmd.arg(a);
        }
        let _ = cmd.spawn();
    }
}

/// Runs effects with no `&mut Host` held across calls that pump messages (menus, drag & drop,
/// shell dialogs), since those re-enter the window procedure.
unsafe fn flush(hwnd: HWND) {
    loop {
        let Some(h) = host(hwnd) else { return };
        let effects = h.app.take_effects();
        if effects.is_empty() {
            // While the 144Hz animation loop is active, let it own presenting (1 frame per vblank,
            // never double-paint via InvalidateRect!).
            if h.app.dirty && !h.app.is_animating() {
                h.app.dirty = false;
                let _ = InvalidateRect(Some(hwnd), None, false);
            }
            return;
        }
        for e in effects {
            run_effect(hwnd, e);
        }
    }
}

unsafe fn run_effect(hwnd: HWND, e: Effect) {
    let Some(h) = host(hwnd) else { return };
    let scale = h.app.scale;
    match e {
        Effect::Capture(true) => {
            SetCapture(hwnd);
        }
        Effect::Capture(false) => {
            if GetCapture() == hwnd {
                let _ = ReleaseCapture();
            }
        }
        Effect::Menu { kind, x, y, items } => {
            theme::apply_to_menus(&h.app.theme);
            let pt = client_to_screen(hwnd, scale, x, y);
            if let Some(id) = shell::popup(hwnd, pt, &items) {
                if let Some(h) = host(hwnd) {
                    h.app.menu_chosen(Some(kind), id);
                }
            }
        }
        Effect::ItemMenu {
            paths,
            x,
            y,
            extended,
        } => {
            theme::apply_to_menus(&h.app.theme);
            let pt = client_to_screen(hwnd, scale, x, y);
            let is_shell = paths.iter().any(|p| shell::is_shell_path(p));
            let all_dirs = !is_shell && paths.iter().all(|p| p.is_dir());
            let is_single_archive = !is_shell
                && paths.len() == 1
                && paths[0]
                    .extension()
                    .and_then(|e| e.to_str())
                    .is_some_and(|e| {
                        matches!(
                            e.to_ascii_lowercase().as_str(),
                            "zip" | "7z" | "rar" | "tar" | "gz" | "tgz" | "xz" | "bz2"
                        )
                    });
            let mut own: Vec<(u32, &str)> = Vec::new();
            use crate::ui::input_ids::*;
            if all_dirs {
                own.push((OWN_BASE + M_OPEN_TAB, "Open in new tab"));
                own.push((OWN_BASE + M_OPEN_WINDOW, "Open in new window"));
            }
            // Explorer's native menu already includes Open, Run as administrator (for EXEs),
            // Open with, Send to, Cut, Copy, Delete, Rename, and Properties — only add our extras.
            if is_single_archive {
                own.push((OWN_BASE + M_EXTRACT_HERE, "Extract here"));
                own.push((OWN_BASE + M_EXTRACT_FOLDER, "Extract to folder"));
            }
            let selected = h.app.tab().selected_paths() == paths;
            match shell::item_menu(hwnd, &paths, pt, extended, &own) {
                MenuResult::Rename if selected => {
                    if let Some(h) = host(hwnd) {
                        h.app.begin_rename();
                    }
                }
                MenuResult::Delete { permanent } => {
                    if let Some(h) = host(hwnd) {
                        h.app.delete_paths(paths, permanent);
                    }
                }
                MenuResult::Own(id) => {
                    if let Some(h) = host(hwnd) {
                        h.app.menu_chosen(None, id - OWN_BASE);
                    }
                }
                // The shell menu has "Pin to / Unpin from Quick access" among its verbs,
                // and MTP delete/rename happens directly inside the shell verb.
                MenuResult::Changed => {
                    if let Some(h) = host(hwnd) {
                        h.app.refresh_quick_access();
                        if is_shell {
                            h.app.refresh();
                            h.app.nav.refresh_drives();
                        }
                    }
                }
                _ => {}
            }
        }
        Effect::BackgroundMenu { folder, x, y } => {
            theme::apply_to_menus(&h.app.theme);
            let pt = client_to_screen(hwnd, scale, x, y);
            let view = h.app.view_items(OWN_BASE);
            let sort = h.app.sort_items(OWN_BASE);
            use crate::ui::input_ids::*;
            let own = [(OWN_BASE + M_REFRESH, "Refresh")];
            let subs: Vec<shell::Submenu> = vec![
                (
                    "View",
                    view.into_iter().map(|(i, l, c, _)| (i, l, c)).collect(),
                ),
                (
                    "Sort by",
                    sort.into_iter().map(|(i, l, c, _)| (i, l, c)).collect(),
                ),
            ];
            if let MenuResult::Own(id) =
                shell::background_menu(hwnd, folder.as_deref(), pt, &subs, &own)
            {
                if let Some(h) = host(hwnd) {
                    h.app.menu_chosen(None, id - OWN_BASE);
                }
            }
        }
        Effect::Open(p) => {
            if shell::is_shell_path(&p) {
                shell::open_shell_item(hwnd, &p.to_string_lossy());
            } else {
                shell::open(hwnd, &p);
            }
        }
        Effect::OpenWith(p) => shell::open_with(hwnd, &p),
        Effect::RunAsAdmin(p) => shell::run_as_admin(hwnd, &p),
        Effect::OpenApp { app, target } => {
            let mut cmd = std::process::Command::new(app);
            cmd.arg(target);
            let _ = cmd.spawn();
        }
        Effect::OpenAppArgs { app, args } => {
            let mut cmd = std::process::Command::new(app);
            cmd.args(args);
            let _ = cmd.spawn();
        }
        Effect::CompressZip { paths, dest_zip } => {
            crate::zip_fast::compress_to_zip(paths, dest_zip, h.app.notifier.clone());
        }
        Effect::CopyZipItems { zip, inners } => {
            let mut extracted = Vec::new();
            for inner in inners {
                if let Some(p) = crate::zip_fast::extract_single_to_temp(&zip, &inner) {
                    extracted.push(p);
                }
            }
            if !extracted.is_empty() {
                shell::set_clipboard_files(hwnd, &extracted, false);
            }
        }
        Effect::ZipAddPaths { zip, prefix, srcs } => {
            let files = if !srcs.is_empty() {
                srcs
            } else if let Some((clip_files, cut)) = shell::get_clipboard_files(hwnd) {
                if cut {
                    shell::clear_clipboard(hwnd);
                    h.app.pasted();
                }
                clip_files
            } else {
                Vec::new()
            };
            if !files.is_empty() {
                crate::zip_fast::zip_add_paths(zip, prefix, files, h.app.notifier.clone());
            }
        }
        Effect::ZipDelete { zip, targets } => {
            crate::zip_fast::zip_delete(zip, targets, h.app.notifier.clone());
        }
        Effect::ZipRename {
            zip,
            old_inner,
            new_name,
            is_dir,
            replace,
        } => {
            crate::zip_fast::zip_rename(
                zip,
                old_inner,
                new_name,
                is_dir,
                replace,
                h.app.notifier.clone(),
            );
        }
        Effect::ZipNewItem {
            zip,
            prefix,
            is_dir,
        } => {
            crate::zip_fast::zip_create_empty(zip, prefix, is_dir, h.app.notifier.clone());
        }
        Effect::ExtractZip { zip, dest } => {
            crate::zip_fast::extract_zip_fast(zip, dest, h.app.notifier.clone());
        }
        Effect::OpenZipFile { zip, inner } => {
            let hwnd_raw = hwnd.0 as isize;
            std::thread::spawn(move || {
                if let Some(extracted) = crate::zip_fast::extract_single_to_temp(&zip, &inner) {
                    shell::open(HWND(hwnd_raw as *mut _), &extracted);
                }
            });
        }
        Effect::Properties(paths) => shell::properties(hwnd, &paths),
        Effect::FileOp(op) => shell::run_op(hwnd, op, h.app.notifier.clone()),
        Effect::TrashMove(paths) => {
            // Windows' own Recycle Bin, via IFileOperation, so Explorer sees the same items.
            shell::run_op(
                hwnd,
                shell::Op::Delete(paths, false),
                h.app.notifier.clone(),
            );
        }
        Effect::TrashRestore(paths) => {
            crate::trash::restore_items(paths, h.app.notifier.clone());
        }
        Effect::TrashDelete(paths) => {
            crate::trash::delete_from_trash(hwnd, paths, h.app.notifier.clone());
        }
        Effect::TrashEmpty => {
            crate::trash::empty_trash(hwnd, h.app.notifier.clone());
        }
        Effect::SetClipboard { paths, cut } => {
            if paths.iter().any(|p| shell::is_shell_path(p)) {
                shell::set_clipboard_shell_items(hwnd, &paths, cut);
            } else {
                shell::set_clipboard_files(hwnd, &paths, cut);
            }
        }
        Effect::Paste(dir) => {
            if let Some((files, cut)) = shell::get_clipboard_files(hwnd) {
                let notifier = h.app.notifier.clone();
                let had_zip_cut = h.app.cut_zip_pending.is_some();
                if cut || had_zip_cut {
                    if cut {
                        shell::clear_clipboard(hwnd);
                    }
                    h.app.pasted();
                    if had_zip_cut {
                        shell::run_op(hwnd, Op::Copy(files, dir), notifier);
                    } else {
                        shell::run_op(hwnd, Op::Move(files, dir), notifier);
                    }
                } else {
                    shell::run_op(hwnd, Op::Copy(files, dir), notifier);
                }
            } else if shell::clipboard_has_any_items() {
                // Files were copied from a virtual shell device (e.g. MTP phone).
                let cut_hint = h.app.cut_shell_pending;
                let notifier = h.app.notifier.clone();
                h.app.pasted();
                shell::paste_from_ole_clipboard(hwnd, dir, cut_hint, notifier);
            }
        }
        Effect::ShellNewFolder(parent) => {
            let existing: Vec<String> =
                h.app.tab().entries.iter().map(|e| e.name.clone()).collect();
            let mut name = "New folder".to_string();
            let mut n = 2;
            while existing.iter().any(|e| e.eq_ignore_ascii_case(&name)) {
                name = format!("New folder ({n})");
                n += 1;
            }
            h.app.tab_mut().pending_select = Some((name, true));
            shell::shell_new_folder(hwnd, parent, existing, h.app.notifier.clone());
        }
        Effect::ShellRename {
            item,
            parent,
            new_name,
        } => {
            shell::shell_rename(hwnd, item, parent, new_name, h.app.notifier.clone());
        }
        Effect::ShellDelete { paths, parent } => {
            shell::shell_delete(hwnd, paths, parent, h.app.notifier.clone());
        }
        Effect::ShellPaste(dest) => {
            let cut_hint = h.app.cut_shell_pending;
            let notifier = h.app.notifier.clone();
            h.app.pasted();
            shell::shell_paste(hwnd, dest, cut_hint, notifier);
        }
        Effect::Drag(paths) => {
            shell::drag(hwnd, &paths);
            if let Some(h) = host(hwnd) {
                h.app.drop_target = None;
                h.app.invalidate();
            }
        }
        Effect::Timer { id, ms } => {
            SetTimer(Some(hwnd), id, ms, None);
        }
        Effect::KillTimer(id) => {
            let _ = KillTimer(Some(hwnd), id);
        }
        Effect::Title(t) => {
            let _ = SetWindowTextW(hwnd, PCWSTR(wide(&t).as_ptr()));
        }
        Effect::WindowIcon(_index) => {
            // Keep the app icon on the taskbar / Alt+Tab at all times (never swap to folder icon).
        }
        Effect::NativePreview(want) => native_preview(hwnd, want),
        Effect::SaveConfig => {
            h.app.cfg.save();
        }
        Effect::ApplyTheme => apply_theme(h),
        Effect::ApplyScale => {
            let dpi = GetDpiForWindow(hwnd) as f32 / 96.0;
            h.app.scale = dpi * h.app.cfg.ui_scale;
            let mut rc = RECT::default();
            let _ = GetClientRect(hwnd, &mut rc);
            h.app.size = (
                (rc.right.max(1) as f32) / h.app.scale,
                (rc.bottom.max(1) as f32) / h.app.scale,
            );
            h.app.clamp_scroll();
            h.app.request_thumbnails();
            h.app.invalidate();
        }
        Effect::SetClipboardClearOnReboot(on) => {
            h.clipboard.set_clear_on_reboot(on);
        }
        Effect::OpenTerminal(p) => shell::open_terminal(&p),
        Effect::Pin { paths, pin } => {
            let verb = if pin { "pintohome" } else { "unpinfromhome" };
            for p in &paths {
                shell::invoke_verb(hwnd, p, verb);
            }
            if let Some(h) = host(hwnd) {
                h.app.refresh_quick_access();
            }
        }
        Effect::NewWindow(p) => spawn_self(p.as_deref()),
        Effect::CloseWindow => {
            let _ = PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
        }
        Effect::Beep => {
            let _ = windows::Win32::System::Diagnostics::Debug::MessageBeep(MB_OK);
        }
    }
}

/// Lets the OLE drop target ask the UI what's under the cursor.
struct DropBridge {
    hwnd: isize,
}

impl shell::DropHost for DropBridge {
    fn target_at(&self, pt: POINT) -> Option<PathBuf> {
        unsafe {
            let hwnd = HWND(self.hwnd as *mut _);
            let h = host(hwnd)?;
            let mut p = pt;
            let _ = ScreenToClient(hwnd, &mut p);
            h.app
                .drop_target_at(p.x as f32 / h.app.scale, p.y as f32 / h.app.scale)
        }
    }

    fn set_drop_highlight(&self, target: Option<&Path>) {
        unsafe {
            let hwnd = HWND(self.hwnd as *mut _);
            if let Some(h) = host(hwnd) {
                // Highlight only items/nav rows, not the folder being viewed itself.
                let here = h.app.tab().loc.base().map(Path::to_path_buf);
                h.app.drop_target = target
                    .map(Path::to_path_buf)
                    .filter(|t| Some(t) != here.as_ref());
                // Keep hover in sync with the drag position for visual feedback.
                let mut pt = POINT::default();
                let _ = GetCursorPos(&mut pt);
                let _ = ScreenToClient(hwnd, &mut pt);
                let (x, y) = (pt.x as f32 / h.app.scale, pt.y as f32 / h.app.scale);
                h.app.mouse = (x, y);
                h.app.hover = h.app.hit_test(x, y);
                let _ = InvalidateRect(Some(hwnd), None, false);
            }
        }
    }

    fn dropped(&self) {}
}

/// Shows, moves or removes the shell preview handler for the preview pane.
unsafe fn native_preview(
    hwnd: HWND,
    want: Option<(PathBuf, windows::core::GUID, crate::scene::Rect)>,
) {
    let Some(h) = host(hwnd) else { return };
    let Some((path, clsid, r)) = want else {
        h.native_preview = None;
        return;
    };
    let s = h.app.scale;
    let rect = RECT {
        left: (r.l * s).round() as i32,
        top: (r.t * s).round() as i32,
        right: (r.r * s).round() as i32,
        bottom: (r.b * s).round() as i32,
    };
    if let Some(p) = h.native_preview.as_mut() {
        if p.path == path {
            p.set_rect(rect);
            return;
        }
    }
    // Unload the previous handler before starting the next one.
    h.native_preview = None;
    let (bg, fg) = (h.app.theme.content, h.app.theme.text);
    // Handlers may pump messages while loading; don't hold the Host borrow across it.
    let opened = crate::preview::NativePreview::open(hwnd, &clsid, &path, rect, bg, fg);
    let Some(h) = host(hwnd) else { return };
    // The selection may have moved on while the handler loaded.
    let still_wanted = h.app.preview.native_shown.as_ref().map(|w| &w.0) == Some(&path);
    match opened {
        Some(p) if still_wanted => h.native_preview = Some(p),
        Some(_) => {}
        None if still_wanted => h.app.native_preview_failed(),
        None => {}
    }
}
