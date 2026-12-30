//! Lightweight global `Win+V` Clipboard History overlay (replaces `TextInputHost.exe`).
//!
//! * Monitors `WM_CLIPBOARDUPDATE` via `AddClipboardFormatListener` (0% idle CPU).
//! * Stores recent **text** and **images/screenshots** (`PNG` / `CF_DIB` / `CF_BITMAP`) with
//!   bounded lossless PNG data + small BGRA thumbnails; strictly excludes files/folders and
//!   password-manager / privacy-excluded clipboard formats.
//! * Supports **All / Images / Text** filters, **pinning**, **delete / clear unpinned**, and
//!   **clear unpinned on reboot** persistence.
//! * Selecting an item restores it to the clipboard, hides the popup, returns focus to the
//!   previous window, and sends `Ctrl+V` via `SendInput`.

use std::path::PathBuf;
use std::sync::{Arc, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use windows::core::w;
use windows::Win32::Foundation::GlobalFree;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Direct2D::Common::*;
use windows::Win32::Graphics::Direct2D::*;
use windows::Win32::Graphics::DirectWrite::*;
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::Graphics::Imaging::*;
use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_INPROC_SERVER};
use windows::Win32::System::DataExchange::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Memory::{
    GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock, GMEM_MOVEABLE,
};
use windows::Win32::System::Ole::CF_HDROP;
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::Shell::SHCreateMemStream;
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::icons::sanitize_pbgra;
use crate::platform::{app_data_dir, from_wide, wide};
use crate::scene::{rgba, Bitmap, Color};
use crate::theme::Theme;

const MAX_ITEMS: usize = 25;
/// Accept incoming raw clipboard images up to 48 MB (4K/ultrawide CF_DIB screenshots are 15–33 MB).
const MAX_RAW_IMAGE_BYTES: usize = 48 * 1024 * 1024;
/// Keep stored compressed PNG screenshots strictly under 8 MB total in RAM.
const MAX_TOTAL_IMAGE_BYTES: usize = 8 * 1024 * 1024;
/// Reject absurd image dimensions (e.g. PNG decompression bombs).
const MAX_IMAGE_DIM: u32 = 16_384;
/// Cap persisted clipboard history file read size.
const MAX_HISTORY_FILE_BYTES: u64 = 2 * 1024 * 1024;
const THUMB_W: u32 = 160;
const THUMB_H: u32 = 90;
const POPUP_W: i32 = 368;
const POPUP_H: i32 = 468;
const TEXT_PREVIEW_CHARS: usize = 1000;
const TEXT_CARD_MIN_H: f32 = 44.0;
const TEXT_CARD_MAX_H: f32 = 180.0;
const IMAGE_CARD_H: f32 = 104.0;
pub const TIMER_CLIPBOARD_RETRY: usize = 55;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Filter {
    All,
    Images,
    Text,
}

#[derive(Clone)]
enum ClipData {
    Text(String),
    Image {
        /// Original PNG bytes (preferred for lossless paste) or raw DIB bytes.
        png_bytes: Vec<u8>,
        is_png: bool,
        thumb: Arc<Bitmap>,
        w: u32,
        h: u32,
    },
}

#[derive(Clone)]
struct ClipEntry {
    id: u64,
    data: ClipData,
    pinned: bool,
}

impl ClipEntry {
    fn is_image(&self) -> bool {
        matches!(self.data, ClipData::Image { .. })
    }
    fn is_text(&self) -> bool {
        matches!(self.data, ClipData::Text(_))
    }
    fn matches(&self, f: Filter) -> bool {
        match f {
            Filter::All => true,
            Filter::Images => self.is_image(),
            Filter::Text => self.is_text(),
        }
    }
    fn byte_size(&self) -> usize {
        match &self.data {
            ClipData::Image {
                png_bytes, thumb, ..
            } => png_bytes.len() + thumb.data.len(),
            ClipData::Text(s) => s.len(),
        }
    }
}

pub struct ClipboardManager {
    items: Vec<ClipEntry>,
    next_id: u64,
    filter: Filter,
    selected: usize,
    scroll: i32,
    hover: Option<usize>,
    ignore_seq: Option<u32>,
    last_seq: u32,
    retry_left: u8,
    listener_registered: bool,
    host_hwnd: HWND,
    clear_on_reboot: bool,
    popup_hwnd: HWND,
    prev_hwnd: HWND,
    theme: Theme,
    d2d: Option<ID2D1Factory>,
    dwrite: Option<IDWriteFactory>,
    rt: Option<ID2D1HwndRenderTarget>,
    item_rects: Vec<(RECT, usize, RECT, RECT)>, // (card, item_idx, pin_rect, del_rect)
    max_scroll: i32,
    tab_rects: [(RECT, Filter); 3],
    clear_rect: RECT,
    reboot_rect: RECT,
}

static REGISTER_CLASS: OnceLock<()> = OnceLock::new();

fn popup_ptr(hwnd: HWND) -> Option<&'static mut ClipboardManager> {
    unsafe { (GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut ClipboardManager).as_mut() }
}

fn png_format() -> u32 {
    static F: OnceLock<u32> = OnceLock::new();
    *F.get_or_init(|| unsafe { RegisterClipboardFormatW(w!("PNG")) })
}

struct ClipboardGuard;

impl Drop for ClipboardGuard {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseClipboard();
        }
    }
}

struct GlobalLockGuard(HGLOBAL);

impl Drop for GlobalLockGuard {
    fn drop(&mut self) {
        unsafe {
            let _ = GlobalUnlock(self.0);
        }
    }
}

/// Allocates moveable global memory, copies `data`, and transfers ownership to the clipboard.
/// Frees the allocation if locking or `SetClipboardData` fails.
unsafe fn set_clipboard_bytes(fmt: u32, data: &[u8]) -> bool {
    if fmt == 0 || data.is_empty() {
        return false;
    }
    let Ok(mem) = GlobalAlloc(GMEM_MOVEABLE, data.len()) else {
        return false;
    };
    let dst = GlobalLock(mem) as *mut u8;
    if dst.is_null() {
        let _ = GlobalFree(Some(mem));
        return false;
    }
    std::ptr::copy_nonoverlapping(data.as_ptr(), dst, data.len());
    let _ = GlobalUnlock(mem);
    if SetClipboardData(fmt, Some(HANDLE(mem.0))).is_err() {
        let _ = GlobalFree(Some(mem));
        return false;
    }
    true
}

/// Returns true if the currently open clipboard carries privacy/exclusion formats set by
/// password managers, incognito browsers, or Windows (`ExcludeClipboardContentFromMonitorProcessing`,
/// `Clipboard Viewer Ignore`, or `CanIncludeInClipboardHistory == 0`).
unsafe fn clipboard_is_excluded() -> bool {
    static FORMATS: OnceLock<[u32; 3]> = OnceLock::new();
    let &[exclude_monitor, viewer_ignore, can_history] = FORMATS.get_or_init(|| {
        [
            RegisterClipboardFormatW(w!("ExcludeClipboardContentFromMonitorProcessing")),
            RegisterClipboardFormatW(w!("Clipboard Viewer Ignore")),
            RegisterClipboardFormatW(w!("CanIncludeInClipboardHistory")),
        ]
    });
    if (exclude_monitor != 0 && IsClipboardFormatAvailable(exclude_monitor).is_ok())
        || (viewer_ignore != 0 && IsClipboardFormatAvailable(viewer_ignore).is_ok())
    {
        return true;
    }
    if can_history != 0 && IsClipboardFormatAvailable(can_history).is_ok() {
        let Ok(h) = GetClipboardData(can_history) else {
            return true;
        };
        let hg = HGLOBAL(h.0);
        let sz = GlobalSize(hg);
        if sz < 4 {
            return true;
        }
        let ptr = GlobalLock(hg) as *const u8;
        if ptr.is_null() {
            return true;
        }
        let _unlock = GlobalLockGuard(hg);
        let raw = std::slice::from_raw_parts(ptr, 4);
        if u32::from_le_bytes([raw[0], raw[1], raw[2], raw[3]]) == 0 {
            return true;
        }
    }
    false
}

/// Returns true if the currently open clipboard represents a copied file or folder
/// (covers Explorer, T-explorer, 7-Zip/WinRAR, and legacy shell drag/drop formats).
unsafe fn clipboard_has_any_file_format() -> bool {
    static FORMATS: OnceLock<[u32; 4]> = OnceLock::new();
    let fmts = FORMATS.get_or_init(|| {
        [
            RegisterClipboardFormatW(w!("Shell IDList Array")),
            RegisterClipboardFormatW(w!("FileNameW")),
            RegisterClipboardFormatW(w!("FileName")),
            RegisterClipboardFormatW(w!("Preferred DropEffect")),
        ]
    });
    if IsClipboardFormatAvailable(CF_HDROP.0 as u32).is_ok() {
        return true;
    }
    fmts.iter()
        .any(|&f| f != 0 && IsClipboardFormatAvailable(f).is_ok())
}

/// Lightweight blocked watcher on `Pictures\Screenshots` so `Win+PrtSc` screenshots appear
/// in `Win+V` even on Windows 11 builds that only save the PNG to disk without copying it.
/// Consumes 0% CPU while idle.
pub fn spawn_screenshot_watcher(notifier: crate::msg::Notifier) {
    let Some(pics) = crate::platform::known_folder(&windows::Win32::UI::Shell::FOLDERID_Pictures)
    else {
        return;
    };
    let shots_dir = pics.join("Screenshots");
    std::thread::spawn(move || {
        use std::collections::HashSet;
        // Windows creates `Pictures\Screenshots` on the first capture, so it may not exist yet at
        // startup. Check again every 30 s instead of giving up for the whole session.
        while !shots_dir.is_dir() {
            std::thread::sleep(std::time::Duration::from_secs(30));
        }
        let snapshot = |dir: &std::path::Path| -> HashSet<PathBuf> {
            std::fs::read_dir(dir)
                .ok()
                .into_iter()
                .flatten()
                .flatten()
                .map(|e| e.path())
                .filter(|p| {
                    p.extension()
                        .and_then(|x| x.to_str())
                        .is_some_and(|x| x.eq_ignore_ascii_case("png"))
                })
                .collect()
        };
        let mut known = snapshot(&shots_dir);
        let wdir = wide(&shots_dir);
        unsafe {
            use windows::Win32::Storage::FileSystem::{
                FindCloseChangeNotification, FindFirstChangeNotificationW,
                FindNextChangeNotification, FILE_NOTIFY_CHANGE_FILE_NAME,
            };
            use windows::Win32::System::Threading::{WaitForSingleObject, INFINITE};
            let Ok(h) = FindFirstChangeNotificationW(
                windows::core::PCWSTR(wdir.as_ptr()),
                false,
                FILE_NOTIFY_CHANGE_FILE_NAME,
            ) else {
                return;
            };
            loop {
                let res = WaitForSingleObject(h, INFINITE);
                if res.0 != 0 {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(200));
                let now = snapshot(&shots_dir);
                for p in now.difference(&known) {
                    if p.is_file() {
                        notifier.send(crate::msg::Msg::ClipboardScreenshot(p.clone()));
                    }
                }
                known = now;
                if FindNextChangeNotification(h).is_err() {
                    break;
                }
            }
            let _ = FindCloseChangeNotification(h);
        }
    });
}

fn history_file() -> PathBuf {
    app_data_dir().join("clipboard_history.tsv")
}

fn boot_marker_file() -> PathBuf {
    app_data_dir().join("clipboard_boot.id")
}

/// Unix time at which this boot started (now minus uptime).
fn current_boot_epoch() -> u64 {
    let uptime_ms = unsafe { windows::Win32::System::SystemInformation::GetTickCount64() };
    let now_s = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    now_s.saturating_sub(uptime_ms / 1000)
}

/// Clock adjustments move the computed boot time, so two readings within this many seconds
/// count as the same boot.
const BOOT_CLOCK_TOLERANCE_S: u64 = 300;

fn esc(s: &str) -> String {
    s.replace('\\', "\\\\")
        .replace('\t', "\\t")
        .replace('\n', "\\n")
        .replace('\r', "\\r")
}

fn unesc(s: &str) -> String {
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

/// Computes the screen point near the active caret (`GetGUIThreadInfo`), falling back to cursor.
pub fn smart_popup_origin(w: i32, h: i32) -> (i32, i32) {
    let mut anchor = POINT::default();
    let mut found = false;
    unsafe {
        let fg = GetForegroundWindow();
        if !fg.0.is_null() {
            let tid = GetWindowThreadProcessId(fg, None);
            let mut gti = GUITHREADINFO {
                cbSize: std::mem::size_of::<GUITHREADINFO>() as u32,
                ..Default::default()
            };
            if GetGUIThreadInfo(tid, &mut gti).is_ok()
                && !gti.hwndCaret.0.is_null()
                && (gti.rcCaret.right > gti.rcCaret.left || gti.rcCaret.bottom > gti.rcCaret.top)
            {
                let mut pt = POINT {
                    x: gti.rcCaret.left,
                    y: gti.rcCaret.bottom + 4,
                };
                if ClientToScreen(gti.hwndCaret, &mut pt).as_bool() {
                    anchor = pt;
                    found = true;
                }
            }
        }
        if !found {
            let _ = GetCursorPos(&mut anchor);
        }
        let mut mi = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        let mon = MonitorFromPoint(anchor, MONITOR_DEFAULTTONEAREST);
        if GetMonitorInfoW(mon, &mut mi).as_bool() {
            let work = mi.rcWork;
            let x = anchor
                .x
                .clamp(work.left + 8, (work.right - w - 8).max(work.left + 8));
            let mut y = anchor.y;
            if y + h > work.bottom - 8 {
                y = (anchor.y - h - 24).max(work.top + 8);
            }
            return (
                x,
                y.clamp(work.top + 8, (work.bottom - h - 8).max(work.top + 8)),
            );
        }
    }
    (anchor.x, anchor.y)
}

fn d2c(c: Color) -> D2D1_COLOR_F {
    D2D1_COLOR_F {
        r: c.r,
        g: c.g,
        b: c.b,
        a: c.a,
    }
}

/// Encodes a premultiplied BGRA32 buffer into lossless PNG bytes via WIC.
fn encode_pbgra_to_png(wic: &IWICImagingFactory, w: u32, h: u32, px: &[u8]) -> Option<Vec<u8>> {
    use windows::Win32::System::Com::{IStream, STATFLAG_NONAME, STATSTG, STREAM_SEEK_SET};
    if w == 0 || h == 0 || w > MAX_IMAGE_DIM || h > MAX_IMAGE_DIM {
        return None;
    }
    let stride = w.checked_mul(4)?;
    let expected = (stride as usize).checked_mul(h as usize)?;
    if px.len() < expected {
        return None;
    }
    unsafe {
        let stream: IStream = SHCreateMemStream(None)?;
        let enc = wic
            .CreateEncoder(&GUID_ContainerFormatPng, std::ptr::null())
            .ok()?;
        enc.Initialize(&stream, WICBitmapEncoderNoCache).ok()?;
        let mut frame = None;
        let mut props = None;
        enc.CreateNewFrame(&mut frame, &mut props).ok()?;
        let frame = frame?;
        frame.Initialize(props.as_ref()).ok()?;
        frame.SetSize(w, h).ok()?;
        let src = wic
            .CreateBitmapFromMemory(
                w,
                h,
                &GUID_WICPixelFormat32bppPBGRA,
                stride,
                &px[..expected],
            )
            .ok()?;
        let target = GUID_WICPixelFormat32bppBGRA;
        let conv = wic.CreateFormatConverter().ok()?;
        conv.Initialize(
            &src,
            &target,
            WICBitmapDitherTypeNone,
            None,
            0.0,
            WICBitmapPaletteTypeCustom,
        )
        .ok()?;
        let mut pf = target;
        frame.SetPixelFormat(&mut pf).ok()?;
        frame.WriteSource(&conv, std::ptr::null()).ok()?;
        frame.Commit().ok()?;
        enc.Commit().ok()?;
        let mut stat = STATSTG::default();
        stream.Stat(&mut stat, STATFLAG_NONAME).ok()?;
        if stat.cbSize == 0 || stat.cbSize > MAX_TOTAL_IMAGE_BYTES as u64 {
            return None;
        }
        let len = stat.cbSize as usize;
        stream.Seek(0, STREAM_SEEK_SET, None).ok()?;
        let mut out = vec![0u8; len];
        let mut read = 0u32;
        stream
            .Read(out.as_mut_ptr() as _, len as u32, Some(&mut read))
            .ok()
            .ok()?;
        out.truncate(read as usize);
        Some(out)
    }
}

/// Decodes a PNG byte slice to a raw top-down `CF_DIB` buffer (for universal app paste).
fn png_to_cf_dib(png: &[u8]) -> Option<Vec<u8>> {
    unsafe {
        let wic: IWICImagingFactory =
            CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER).ok()?;
        let stream = SHCreateMemStream(Some(png))?;
        let dec = wic
            .CreateDecoderFromStream(&stream, std::ptr::null(), WICDecodeMetadataCacheOnDemand)
            .ok()?;
        let frame = dec.GetFrame(0).ok()?;
        let (mut w, mut h) = (0, 0);
        frame.GetSize(&mut w, &mut h).ok()?;
        if w == 0 || h == 0 || w > MAX_IMAGE_DIM || h > MAX_IMAGE_DIM {
            return None;
        }
        let stride = (w as usize).checked_mul(4)?;
        let img_bytes = stride.checked_mul(h as usize)?;
        if img_bytes > MAX_RAW_IMAGE_BYTES {
            return None;
        }
        let stride_u32 = u32::try_from(stride).ok()?;
        let img_bytes_u32 = u32::try_from(img_bytes).ok()?;
        let conv = wic.CreateFormatConverter().ok()?;
        conv.Initialize(
            &frame,
            &GUID_WICPixelFormat32bppBGRA,
            WICBitmapDitherTypeNone,
            None,
            0.0,
            WICBitmapPaletteTypeCustom,
        )
        .ok()?;
        let hdr_len = std::mem::size_of::<BITMAPINFOHEADER>();
        let mut out = vec![0u8; hdr_len.checked_add(img_bytes)?];
        let bi = BITMAPINFOHEADER {
            biSize: hdr_len as u32,
            biWidth: w as i32,
            biHeight: -(h as i32), // top-down DIB
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            biSizeImage: img_bytes_u32,
            ..Default::default()
        };
        std::ptr::copy_nonoverlapping(&bi as *const _ as *const u8, out.as_mut_ptr(), hdr_len);
        conv.CopyPixels(std::ptr::null(), stride_u32, &mut out[hdr_len..])
            .ok()?;
        Some(out)
    }
}

/// Decodes a screenshot (from `PNG`, `CF_DIB`/`CF_DIBV5`, or raw top-down BGRA `HBITMAP`)
/// into a compact lossless PNG + small premultiplied BGRA thumbnail.
fn capture_image_from_encoded(bytes: &[u8], is_png: bool) -> Option<ClipData> {
    unsafe {
        let wic: IWICImagingFactory =
            CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER).ok()?;
        let data_for_wic = if is_png {
            bytes.to_vec()
        } else {
            if bytes.len() < 40 {
                return None;
            }
            let hdr_sz = u32::from_le_bytes(bytes[0..4].try_into().ok()?);
            if hdr_sz < 40 || (hdr_sz as usize) > bytes.len() {
                return None;
            }
            let bpp = u16::from_le_bytes(bytes[14..16].try_into().ok()?);
            let compression = u32::from_le_bytes(bytes[16..20].try_into().ok()?);
            let clr_used = u32::from_le_bytes(bytes[32..36].try_into().ok()?);
            let mut palette = if bpp > 0 && bpp <= 8 {
                let entries = if clr_used == 0 { 1u32 << bpp } else { clr_used };
                entries.checked_mul(4)?
            } else {
                0
            };
            // BI_BITFIELDS (3) on BITMAPINFOHEADER carries 3 extra DWORD color masks (12 bytes).
            if hdr_sz == 40 && compression == 3 {
                palette = palette.checked_add(12)?;
            }
            let pixel_off = 14u32.checked_add(hdr_sz)?.checked_add(palette)?;
            let file_sz = u32::try_from(14usize.checked_add(bytes.len())?).ok()?;
            let mut bmp_file = Vec::with_capacity(file_sz as usize);
            bmp_file.extend_from_slice(b"BM");
            bmp_file.extend_from_slice(&file_sz.to_le_bytes());
            bmp_file.extend_from_slice(&[0u8; 4]);
            bmp_file.extend_from_slice(&pixel_off.to_le_bytes());
            bmp_file.extend_from_slice(bytes);
            bmp_file
        };
        let stream = SHCreateMemStream(Some(&data_for_wic))?;
        let dec = wic
            .CreateDecoderFromStream(&stream, std::ptr::null(), WICDecodeMetadataCacheOnDemand)
            .ok()?;
        let frame = dec.GetFrame(0).ok()?;
        let (mut w, mut h) = (0, 0);
        frame.GetSize(&mut w, &mut h).ok()?;
        if w == 0 || h == 0 || w > MAX_IMAGE_DIM || h > MAX_IMAGE_DIM {
            return None;
        }
        let full_stride = (w as usize).checked_mul(4)?;
        let full_bytes = full_stride.checked_mul(h as usize)?;
        if full_bytes > MAX_RAW_IMAGE_BYTES {
            return None;
        }
        // Build compact thumbnail.
        let k = (THUMB_W as f32 / w as f32)
            .min(THUMB_H as f32 / h as f32)
            .min(1.0);
        let nw = ((w as f32 * k).round() as u32).max(1);
        let nh = ((h as f32 * k).round() as u32).max(1);
        let conv_full = wic.CreateFormatConverter().ok()?;
        conv_full
            .Initialize(
                &frame,
                &GUID_WICPixelFormat32bppPBGRA,
                WICBitmapDitherTypeNone,
                None,
                0.0,
                WICBitmapPaletteTypeCustom,
            )
            .ok()?;
        let scaler = wic.CreateBitmapScaler().ok()?;
        scaler
            .Initialize(&conv_full, nw, nh, WICBitmapInterpolationModeFant)
            .ok()?;
        let mut px = vec![0u8; (nw as usize).checked_mul(nh as usize)?.checked_mul(4)?];
        scaler.CopyPixels(std::ptr::null(), nw * 4, &mut px).ok()?;
        sanitize_pbgra(&mut px, true);
        let thumb = Arc::new(Bitmap {
            w: nw,
            h: nh,
            data: px,
        });

        // Store compact lossless PNG in RAM (1080p DIB 8.3 MB -> ~200 KB PNG!).
        let png_bytes = if is_png && bytes.len() <= MAX_TOTAL_IMAGE_BYTES {
            bytes.to_vec()
        } else {
            let mut full_px = vec![0u8; full_bytes];
            conv_full
                .CopyPixels(
                    std::ptr::null(),
                    u32::try_from(full_stride).ok()?,
                    &mut full_px,
                )
                .ok()?;
            sanitize_pbgra(&mut full_px, true);
            encode_pbgra_to_png(&wic, w, h, &full_px)?
        };
        Some(ClipData::Image {
            png_bytes,
            is_png: true,
            thumb,
            w,
            h,
        })
    }
}

fn capture_image_from_pbgra(w: u32, h: u32, mut full_px: Vec<u8>) -> Option<ClipData> {
    if w == 0 || h == 0 || w > MAX_IMAGE_DIM || h > MAX_IMAGE_DIM {
        return None;
    }
    let stride = w.checked_mul(4)?;
    let expected = (stride as usize).checked_mul(h as usize)?;
    if expected > MAX_RAW_IMAGE_BYTES || full_px.len() < expected {
        return None;
    }
    full_px.truncate(expected);
    sanitize_pbgra(&mut full_px, true);
    unsafe {
        let wic: IWICImagingFactory =
            CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER).ok()?;
        let png_bytes = encode_pbgra_to_png(&wic, w, h, &full_px)?;
        let src = wic
            .CreateBitmapFromMemory(w, h, &GUID_WICPixelFormat32bppPBGRA, stride, &full_px)
            .ok()?;
        let k = (THUMB_W as f32 / w as f32)
            .min(THUMB_H as f32 / h as f32)
            .min(1.0);
        let nw = ((w as f32 * k).round() as u32).max(1);
        let nh = ((h as f32 * k).round() as u32).max(1);
        let scaler = wic.CreateBitmapScaler().ok()?;
        scaler
            .Initialize(&src, nw, nh, WICBitmapInterpolationModeFant)
            .ok()?;
        let mut px = vec![0u8; (nw as usize).checked_mul(nh as usize)?.checked_mul(4)?];
        scaler.CopyPixels(std::ptr::null(), nw * 4, &mut px).ok()?;
        sanitize_pbgra(&mut px, true);
        Some(ClipData::Image {
            png_bytes,
            is_png: true,
            thumb: Arc::new(Bitmap {
                w: nw,
                h: nh,
                data: px,
            }),
            w,
            h,
        })
    }
}

fn send_ctrl_v() {
    unsafe {
        // Wait briefly if Win is still held down after Win+V so we don't send Win+Ctrl+V.
        for _ in 0..6 {
            if GetAsyncKeyState(VK_LWIN.0 as i32) >= 0 && GetAsyncKeyState(VK_RWIN.0 as i32) >= 0 {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(15));
        }
        let mut inputs = [INPUT::default(); 4];
        inputs[0].r#type = INPUT_KEYBOARD;
        inputs[0].Anonymous.ki = KEYBDINPUT {
            wVk: VK_CONTROL,
            ..Default::default()
        };
        inputs[1].r#type = INPUT_KEYBOARD;
        inputs[1].Anonymous.ki = KEYBDINPUT {
            wVk: VIRTUAL_KEY(b'V' as u16),
            ..Default::default()
        };
        inputs[2].r#type = INPUT_KEYBOARD;
        inputs[2].Anonymous.ki = KEYBDINPUT {
            wVk: VIRTUAL_KEY(b'V' as u16),
            dwFlags: KEYEVENTF_KEYUP,
            ..Default::default()
        };
        inputs[3].r#type = INPUT_KEYBOARD;
        inputs[3].Anonymous.ki = KEYBDINPUT {
            wVk: VK_CONTROL,
            dwFlags: KEYEVENTF_KEYUP,
            ..Default::default()
        };
        let sent = SendInput(&inputs, std::mem::size_of::<INPUT>() as i32);
        if sent < inputs.len() as u32 {
            // Best-effort release so Ctrl/V cannot stay stuck down after a partial SendInput.
            let _ = SendInput(&inputs[2..], std::mem::size_of::<INPUT>() as i32);
        }
    }
}

impl ClipboardManager {
    pub fn new(host_hwnd: HWND, theme: Theme, clear_on_reboot: bool) -> Box<Self> {
        let listener_registered = unsafe { AddClipboardFormatListener(host_hwnd).is_ok() };
        let d2d = unsafe {
            D2D1CreateFactory::<ID2D1Factory>(D2D1_FACTORY_TYPE_SINGLE_THREADED, None).ok()
        };
        let dwrite =
            unsafe { DWriteCreateFactory::<IDWriteFactory>(DWRITE_FACTORY_TYPE_SHARED).ok() };
        let mut mgr = Box::new(ClipboardManager {
            items: Vec::new(),
            next_id: 1,
            filter: Filter::All,
            selected: 0,
            scroll: 0,
            hover: None,
            ignore_seq: None,
            last_seq: unsafe { GetClipboardSequenceNumber() },
            retry_left: 0,
            listener_registered,
            host_hwnd,
            clear_on_reboot,
            popup_hwnd: HWND::default(),
            prev_hwnd: HWND::default(),
            theme,
            d2d,
            dwrite,
            rt: None,
            item_rects: Vec::new(),
            max_scroll: 0,
            tab_rects: [(RECT::default(), Filter::All); 3],
            clear_rect: RECT::default(),
            reboot_rect: RECT::default(),
        });
        mgr.load();
        mgr
    }

    pub fn set_theme(&mut self, theme: Theme) {
        self.theme = theme;
        if !self.popup_hwnd.0.is_null() {
            unsafe {
                let _ = InvalidateRect(Some(self.popup_hwnd), None, false);
            }
        }
    }

    pub fn set_clear_on_reboot(&mut self, on: bool) {
        self.clear_on_reboot = on;
        self.save();
    }

    pub fn shutdown(&mut self, host_hwnd: HWND) {
        self.save();
        self.rt = None;
        unsafe {
            let _ = KillTimer(Some(host_hwnd), TIMER_CLIPBOARD_RETRY);
            if self.listener_registered {
                let _ = RemoveClipboardFormatListener(host_hwnd);
                self.listener_registered = false;
            }
            if !self.popup_hwnd.0.is_null() {
                SetWindowLongPtrW(self.popup_hwnd, GWLP_USERDATA, 0);
                let _ = DestroyWindow(self.popup_hwnd);
                self.popup_hwnd = HWND::default();
            }
        }
    }

    fn load(&mut self) {
        let cur_boot = current_boot_epoch();
        let prev_boot: Option<u64> = std::fs::read_to_string(boot_marker_file())
            .ok()
            .and_then(|s| s.trim().parse().ok());
        let rebooted = prev_boot.is_none_or(|p| p.abs_diff(cur_boot) > BOOT_CLOCK_TOLERANCE_S);
        let _ = std::fs::create_dir_all(app_data_dir());
        let _ = std::fs::write(boot_marker_file(), cur_boot.to_string());

        let path = history_file();
        if std::fs::metadata(&path).is_ok_and(|m| m.len() > MAX_HISTORY_FILE_BYTES) {
            return;
        }
        let Ok(text) = std::fs::read_to_string(path) else {
            return;
        };
        for line in text.lines() {
            let parts: Vec<&str> = line.split('\t').collect();
            if parts.len() < 3 {
                continue;
            }
            let pinned = parts[0] == "1";
            if rebooted && self.clear_on_reboot && !pinned {
                continue;
            }
            let kind = parts[1];
            if kind == "T" {
                let s = unesc(parts[2]);
                if !s.is_empty() {
                    self.items.push(ClipEntry {
                        id: self.next_id,
                        data: ClipData::Text(s),
                        pinned,
                    });
                    self.next_id += 1;
                }
            }
        }
        self.enforce_budget();
    }

    fn save(&self) {
        use std::io::Write;
        let mut out = String::new();
        for it in &self.items {
            let p = if it.pinned { "1" } else { "0" };
            match &it.data {
                ClipData::Text(s) => {
                    if s.len() <= 32_768 {
                        out.push_str(&format!("{p}\tT\t{}\n", esc(s)));
                    }
                }
                ClipData::Image { .. } => {
                    // Images stay strictly in bounded RAM so disk stays lean & private.
                }
            }
        }
        let path = history_file();
        if let Some(d) = path.parent() {
            let _ = std::fs::create_dir_all(d);
        }
        let tmp = path.with_extension("tsv.tmp");
        let ok = std::fs::File::create(&tmp).and_then(|mut f| {
            f.write_all(out.as_bytes())?;
            f.sync_all()
        });
        if ok.is_ok() {
            if std::fs::rename(&tmp, &path).is_err() {
                let _ = std::fs::remove_file(&tmp);
            }
        } else {
            let _ = std::fs::remove_file(&tmp);
        }
    }

    fn enforce_budget(&mut self) {
        while self.items.len() > MAX_ITEMS {
            if let Some(pos) = self.items.iter().rposition(|it| !it.pinned) {
                self.items.remove(pos);
            } else {
                break;
            }
        }
        let mut img_bytes: usize = self
            .items
            .iter()
            .filter(|i| i.is_image())
            .map(ClipEntry::byte_size)
            .sum();
        while img_bytes > MAX_TOTAL_IMAGE_BYTES {
            if let Some(pos) = self
                .items
                .iter()
                .rposition(|it| it.is_image() && !it.pinned)
            {
                img_bytes = img_bytes.saturating_sub(self.items.remove(pos).byte_size());
            } else {
                break;
            }
        }
    }

    /// Adds a newly saved screenshot file (from `Pictures\Screenshots`, e.g. `Win+PrtSc`)
    /// directly as an image entry, deduplicated against clipboard-captured screenshots.
    pub fn ingest_screenshot_file(&mut self, path: &std::path::Path) {
        use std::io::Read;
        let Ok(file) = std::fs::File::open(path) else {
            return;
        };
        let mut bytes = Vec::new();
        if file
            .take(MAX_RAW_IMAGE_BYTES as u64 + 1)
            .read_to_end(&mut bytes)
            .is_err()
        {
            return;
        }
        if bytes.is_empty() || bytes.len() > MAX_RAW_IMAGE_BYTES {
            return;
        }
        let Some(data) = capture_image_from_encoded(&bytes, true) else {
            return;
        };
        if let ClipData::Image {
            ref png_bytes,
            w,
            h,
            ..
        } = data
        {
            if let Some(first) = self.items.first() {
                if let ClipData::Image {
                    png_bytes: ref prev_bytes,
                    w: pw,
                    h: ph,
                    ..
                } = first.data
                {
                    if pw == w && ph == h && prev_bytes == png_bytes {
                        return;
                    }
                }
            }
        }
        self.items.insert(
            0,
            ClipEntry {
                id: self.next_id,
                data,
                pinned: false,
            },
        );
        self.next_id += 1;
        self.enforce_budget();
    }

    /// Captures the latest clipboard contents when `WM_CLIPBOARDUPDATE` arrives.
    /// Retries briefly via `TIMER_CLIPBOARD_RETRY` if another app (like Win+PrtSc / Snipping Tool)
    /// is still holding the clipboard open.
    pub fn on_clipboard_update(&mut self, hwnd: HWND) {
        self.retry_left = 5;
        self.try_capture_clipboard(hwnd);
    }

    pub fn retry_capture(&mut self, hwnd: HWND) {
        if self.retry_left > 0 {
            self.retry_left -= 1;
            self.try_capture_clipboard(hwnd);
        } else {
            unsafe {
                let _ = KillTimer(Some(hwnd), TIMER_CLIPBOARD_RETRY);
            }
        }
    }

    fn try_capture_clipboard(&mut self, hwnd: HWND) {
        enum RawClip {
            Png(Vec<u8>),
            Dib(Vec<u8>),
            Bitmap(u32, u32, Vec<u8>),
            Text(String),
        }

        let seq = unsafe { GetClipboardSequenceNumber() };
        if let Some(skip_seq) = self.ignore_seq {
            self.ignore_seq = None;
            if seq == skip_seq {
                self.last_seq = seq;
                self.retry_left = 0;
                unsafe {
                    let _ = KillTimer(Some(hwnd), TIMER_CLIPBOARD_RETRY);
                }
                return;
            }
        }
        if seq == self.last_seq && self.retry_left == 0 {
            return;
        }

        // Extract raw clipboard bytes while holding OpenClipboard, then release the global
        // Windows clipboard lock immediately BEFORE running WIC decoding/encoding.
        let raw = unsafe {
            if OpenClipboard(Some(hwnd)).is_err() {
                if self.retry_left > 0 {
                    SetTimer(Some(hwnd), TIMER_CLIPBOARD_RETRY, 60, None);
                }
                return;
            }
            let _clip = ClipboardGuard;
            let _ = KillTimer(Some(hwnd), TIMER_CLIPBOARD_RETRY);
            self.retry_left = 0;
            self.last_seq = seq;

            // Strictly ignore privacy/password-manager excluded content and ANY copied file/folder
            // (CF_HDROP, Shell IDList Array, FileNameW, FileName, Preferred DropEffect).
            if clipboard_is_excluded() || clipboard_has_any_file_format() {
                return;
            }
            // 1. PNG screenshot/image format (lossless, preserves transparency)
            let pf = png_format();
            if pf != 0 && IsClipboardFormatAvailable(pf).is_ok() {
                if let Ok(h) = GetClipboardData(pf) {
                    let hg = HGLOBAL(h.0);
                    let sz = GlobalSize(hg);
                    if sz > 0 && sz <= MAX_RAW_IMAGE_BYTES {
                        let ptr = GlobalLock(hg) as *const u8;
                        if !ptr.is_null() {
                            let _unlock = GlobalLockGuard(hg);
                            Some(RawClip::Png(std::slice::from_raw_parts(ptr, sz).to_vec()))
                        } else {
                            None
                        }
                    } else {
                        None
                    }
                } else {
                    None
                }
            } else {
                None
            }
            .or_else(|| {
                // 2. CF_DIB (8) or CF_DIBV5 (17) — standard Win+PrtSc / Snipping Tool format!
                for fmt in [8u32, 17u32] {
                    if IsClipboardFormatAvailable(fmt).is_ok() {
                        if let Ok(h) = GetClipboardData(fmt) {
                            let hg = HGLOBAL(h.0);
                            let sz = GlobalSize(hg);
                            if sz > 40 && sz <= MAX_RAW_IMAGE_BYTES {
                                let ptr = GlobalLock(hg) as *const u8;
                                if !ptr.is_null() {
                                    let _unlock = GlobalLockGuard(hg);
                                    return Some(RawClip::Dib(
                                        std::slice::from_raw_parts(ptr, sz).to_vec(),
                                    ));
                                }
                            }
                        }
                    }
                }
                // 3. CF_BITMAP (2) fallback (for tools that only place an HBITMAP)
                if IsClipboardFormatAvailable(2).is_ok() {
                    if let Ok(h) = GetClipboardData(2) {
                        let hbm = HBITMAP(h.0);
                        if let Some((w, h, px)) = crate::icons::hbitmap_pixels(hbm) {
                            return Some(RawClip::Bitmap(w, h, px));
                        }
                    }
                }
                // 4. Unicode text (CF_UNICODETEXT = 13)
                if IsClipboardFormatAvailable(13).is_ok() {
                    if let Ok(h) = GetClipboardData(13) {
                        let hg = HGLOBAL(h.0);
                        let sz = GlobalSize(hg);
                        if (2..=256 * 1024).contains(&sz) {
                            let ptr = GlobalLock(hg) as *const u16;
                            if !ptr.is_null() {
                                let _unlock = GlobalLockGuard(hg);
                                let slice = std::slice::from_raw_parts(ptr, sz / 2);
                                let s = from_wide(slice);
                                if !s.trim().is_empty() {
                                    return Some(RawClip::Text(s));
                                }
                            }
                        }
                    }
                }
                None
            })
        };

        let Some(data) = raw.and_then(|r| match r {
            RawClip::Png(bytes) => capture_image_from_encoded(&bytes, true),
            RawClip::Dib(bytes) => capture_image_from_encoded(&bytes, false),
            RawClip::Bitmap(w, h, px) => capture_image_from_pbgra(w, h, px),
            RawClip::Text(s) => Some(ClipData::Text(s)),
        }) else {
            return;
        };
        // Deduplicate identical text snippets (move back to top while keeping pinned flag).
        if let ClipData::Text(ref new_t) = data {
            if let Some(pos) = self.items.iter().position(|it| match &it.data {
                ClipData::Text(old) => old == new_t,
                _ => false,
            }) {
                let mut existing = self.items.remove(pos);
                existing.id = self.next_id;
                self.next_id += 1;
                self.items.insert(0, existing);
                self.save();
                return;
            }
        }
        // Deduplicate identical consecutive screenshots (e.g. Win+PrtSc writing both DIB & PNG).
        if let ClipData::Image {
            ref png_bytes,
            w,
            h,
            ..
        } = data
        {
            if let Some(first) = self.items.first() {
                if let ClipData::Image {
                    png_bytes: ref prev_bytes,
                    w: pw,
                    h: ph,
                    ..
                } = first.data
                {
                    if pw == w && ph == h && prev_bytes == png_bytes {
                        return;
                    }
                }
            }
        }
        self.items.insert(
            0,
            ClipEntry {
                id: self.next_id,
                data,
                pinned: false,
            },
        );
        self.next_id += 1;
        self.enforce_budget();
        self.save();
    }

    pub fn toggle_popup(&mut self, owner_hwnd: HWND) {
        if !self.popup_hwnd.0.is_null() && unsafe { IsWindowVisible(self.popup_hwnd).as_bool() } {
            self.hide();
            return;
        }
        let fg = unsafe { GetForegroundWindow() };
        if fg != self.popup_hwnd {
            self.prev_hwnd = fg;
        }
        self.ensure_popup_window(owner_hwnd);
        if self.popup_hwnd.0.is_null() {
            return;
        }
        self.selected = 0;
        self.scroll = 0;
        self.hover = None;
        unsafe {
            let dpi = GetDpiForWindow(self.popup_hwnd).max(96) as f32;
            let s = dpi / 96.0;
            let pw = (POPUP_W as f32 * s).round() as i32;
            let ph = (POPUP_H as f32 * s).round() as i32;
            let (x, y) = smart_popup_origin(pw, ph);
            let _ = SetWindowPos(
                self.popup_hwnd,
                Some(HWND_TOPMOST),
                x,
                y,
                pw,
                ph,
                SWP_SHOWWINDOW,
            );
            // Force foreground focus cleanly even when launched from a background tray state.
            let fg_tid = if !self.prev_hwnd.0.is_null() {
                GetWindowThreadProcessId(self.prev_hwnd, None)
            } else {
                0
            };
            let cur_tid = windows::Win32::System::Threading::GetCurrentThreadId();
            let attached = fg_tid != 0
                && fg_tid != cur_tid
                && windows::Win32::System::Threading::AttachThreadInput(cur_tid, fg_tid, true)
                    .as_bool();
            let _ = BringWindowToTop(self.popup_hwnd);
            let _ = SetForegroundWindow(self.popup_hwnd);
            let _ = SetFocus(Some(self.popup_hwnd));
            if attached {
                let _ =
                    windows::Win32::System::Threading::AttachThreadInput(cur_tid, fg_tid, false);
            }
            let _ = InvalidateRect(Some(self.popup_hwnd), None, false);
        }
    }

    pub fn hide(&mut self) {
        self.rt = None;
        if !self.popup_hwnd.0.is_null() {
            unsafe {
                let _ = ShowWindow(self.popup_hwnd, SW_HIDE);
            }
        }
        crate::platform::trim_working_set();
    }

    fn ensure_popup_window(&mut self, _owner_hwnd: HWND) {
        if !self.popup_hwnd.0.is_null() {
            return;
        }
        let class = w!("TExplorerClipboardPopup");
        REGISTER_CLASS.get_or_init(|| unsafe {
            let inst = GetModuleHandleW(None).unwrap_or_default();
            let wc = WNDCLASSEXW {
                cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
                style: CS_DROPSHADOW,
                lpfnWndProc: Some(popup_wndproc),
                hInstance: inst.into(),
                hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
                lpszClassName: class,
                ..Default::default()
            };
            let _ = RegisterClassExW(&wc);
        });
        unsafe {
            let inst = GetModuleHandleW(None).unwrap_or_default();
            if let Ok(hwnd) = CreateWindowExW(
                WS_EX_TOPMOST | WS_EX_TOOLWINDOW,
                class,
                w!("Clipboard History"),
                WS_POPUP,
                0,
                0,
                POPUP_W,
                POPUP_H,
                None,
                None,
                Some(inst.into()),
                None,
            ) {
                self.popup_hwnd = hwnd;
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, self as *mut _ as isize);
                crate::theme::apply_to_window(hwnd, &self.theme);
            }
        }
    }

    fn filtered_indices(&self) -> Vec<usize> {
        // Pinned items float to top within their filter view.
        let mut pinned = Vec::new();
        let mut normal = Vec::new();
        for (i, it) in self.items.iter().enumerate() {
            if !it.matches(self.filter) {
                continue;
            }
            if it.pinned {
                pinned.push(i);
            } else {
                normal.push(i);
            }
        }
        pinned.extend(normal);
        pinned
    }

    fn paste_item(&mut self, item_idx: usize) {
        let Some(entry) = self.items.get(item_idx).cloned() else {
            return;
        };
        let target_hwnd = self.prev_hwnd;
        self.hide();

        // Decode PNG -> CF_DIB outside OpenClipboard so we never block copy/paste OS-wide.
        let pre_dib = match &entry.data {
            ClipData::Image {
                png_bytes,
                is_png: true,
                ..
            } => png_to_cf_dib(png_bytes),
            _ => None,
        };

        let owner = self.host_hwnd;
        unsafe {
            let mut wrote = false;
            if OpenClipboard(Some(owner)).is_ok() {
                let _clip = ClipboardGuard;
                let _ = EmptyClipboard();
                match entry.data {
                    ClipData::Text(s) => {
                        let w = wide(&s);
                        if let Some(byte_len) = w.len().checked_mul(2) {
                            let bytes =
                                std::slice::from_raw_parts(w.as_ptr() as *const u8, byte_len);
                            wrote = set_clipboard_bytes(13, bytes);
                        }
                    }
                    ClipData::Image {
                        png_bytes, is_png, ..
                    } => {
                        // Put PNG for lossless apps AND CF_DIB for universal compatibility.
                        let fmt = if is_png { png_format() } else { 8 };
                        wrote |= set_clipboard_bytes(fmt, &png_bytes);
                        if let Some(ref dib) = pre_dib {
                            wrote |= set_clipboard_bytes(8, dib);
                        }
                    }
                }
            }
            if wrote {
                self.ignore_seq = Some(GetClipboardSequenceNumber());
            }
            if !target_hwnd.0.is_null() && IsWindow(Some(target_hwnd)).as_bool() {
                let _ = SetForegroundWindow(target_hwnd);
                std::thread::sleep(std::time::Duration::from_millis(35));
                if GetForegroundWindow() == target_hwnd {
                    send_ctrl_v();
                }
            }
        }
    }

    fn paint(&mut self, hwnd: HWND) {
        let Some(d2d) = self.d2d.clone() else { return };
        let Some(dwrite) = self.dwrite.clone() else {
            return;
        };
        let mut rc = RECT::default();
        unsafe {
            let _ = GetClientRect(hwnd, &mut rc);
        }
        let w = rc.right.max(1) as u32;
        let h = rc.bottom.max(1) as u32;
        if self.rt.is_none() {
            let props = D2D1_RENDER_TARGET_PROPERTIES {
                r#type: D2D1_RENDER_TARGET_TYPE_DEFAULT,
                pixelFormat: D2D1_PIXEL_FORMAT {
                    format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
                },
                dpiX: 96.0,
                dpiY: 96.0,
                ..Default::default()
            };
            let hprops = D2D1_HWND_RENDER_TARGET_PROPERTIES {
                hwnd,
                pixelSize: D2D_SIZE_U {
                    width: w,
                    height: h,
                },
                presentOptions: D2D1_PRESENT_OPTIONS_NONE,
            };
            self.rt = unsafe { d2d.CreateHwndRenderTarget(&props, &hprops).ok() };
        }
        let Some(rt) = self.rt.clone() else { return };
        let _ = unsafe {
            rt.Resize(&D2D_SIZE_U {
                width: w,
                height: h,
            })
        };
        let s = unsafe { GetDpiForWindow(hwnd).max(96) as f32 / 96.0 };
        let wf = w as f32;
        let hf = h as f32;
        let th = &self.theme;
        let bg = if th.dark && th.content.r < 0.05 {
            rgba(12, 12, 12, 0.99)
        } else if th.dark {
            rgba(32, 32, 32, 0.99)
        } else {
            rgba(248, 248, 248, 0.99)
        };
        let card_bg = if th.dark {
            rgba(255, 255, 255, 0.06)
        } else {
            rgba(0, 0, 0, 0.04)
        };
        let card_hot = if th.dark {
            rgba(255, 255, 255, 0.13)
        } else {
            rgba(0, 0, 0, 0.08)
        };

        let make_fmt = |sz: f32, bold: bool, align: DWRITE_TEXT_ALIGNMENT| unsafe {
            let f = dwrite
                .CreateTextFormat(
                    w!("Segoe UI"),
                    None,
                    if bold {
                        DWRITE_FONT_WEIGHT_SEMI_BOLD
                    } else {
                        DWRITE_FONT_WEIGHT_NORMAL
                    },
                    DWRITE_FONT_STYLE_NORMAL,
                    DWRITE_FONT_STRETCH_NORMAL,
                    sz * s,
                    w!(""),
                )
                .ok();
            if let Some(ref f) = f {
                let _ = f.SetTextAlignment(align);
                let _ = f.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER);
                let _ = f.SetWordWrapping(DWRITE_WORD_WRAPPING_WRAP);
            }
            f
        };

        let fmt_title = make_fmt(13.0, true, DWRITE_TEXT_ALIGNMENT_LEADING);
        let fmt_ui = make_fmt(12.0, false, DWRITE_TEXT_ALIGNMENT_LEADING);
        if let Some(ref f) = fmt_ui {
            unsafe {
                let _ = f.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_NEAR);
                if let Ok(ellipsis) = dwrite.CreateEllipsisTrimmingSign(f) {
                    let trimming = DWRITE_TRIMMING {
                        granularity: DWRITE_TRIMMING_GRANULARITY_CHARACTER,
                        delimiter: 0,
                        delimiterCount: 0,
                    };
                    let _ = f.SetTrimming(&trimming, &ellipsis);
                }
            }
        }
        let fmt_small = make_fmt(10.5, false, DWRITE_TEXT_ALIGNMENT_LEADING);
        let fmt_center = make_fmt(11.0, false, DWRITE_TEXT_ALIGNMENT_CENTER);

        unsafe {
            let Ok(brush) = rt.CreateSolidColorBrush(&d2c(th.text), None) else {
                return;
            };
            rt.BeginDraw();
            rt.Clear(Some(&d2c(bg)));

            // Border around popup
            brush.SetColor(&d2c(th.divider));
            rt.DrawRectangle(
                &D2D_RECT_F {
                    left: 0.5,
                    top: 0.5,
                    right: wf - 0.5,
                    bottom: hf - 0.5,
                },
                &brush,
                1.0,
                None,
            );

            // Header row: "Clipboard" + "Clear all"
            let pad = 12.0 * s;
            if let Some(ref f) = fmt_title {
                brush.SetColor(&d2c(th.text));
                rt.DrawText(
                    &"Clipboard".encode_utf16().collect::<Vec<_>>(),
                    f,
                    &D2D_RECT_F {
                        left: pad,
                        top: 8.0 * s,
                        right: wf - 90.0 * s,
                        bottom: 34.0 * s,
                    },
                    &brush,
                    D2D1_DRAW_TEXT_OPTIONS_CLIP,
                    DWRITE_MEASURING_MODE_NATURAL,
                );
            }
            let clr = D2D_RECT_F {
                left: wf - 84.0 * s,
                top: 10.0 * s,
                right: wf - pad,
                bottom: 32.0 * s,
            };
            self.clear_rect = RECT {
                left: clr.left as i32,
                top: clr.top as i32,
                right: clr.right as i32,
                bottom: clr.bottom as i32,
            };
            brush.SetColor(&d2c(card_bg));
            rt.FillRoundedRectangle(
                &D2D1_ROUNDED_RECT {
                    rect: clr,
                    radiusX: 4.0 * s,
                    radiusY: 4.0 * s,
                },
                &brush,
            );
            if let Some(ref f) = fmt_center {
                brush.SetColor(&d2c(th.text_dim));
                rt.DrawText(
                    &"Clear all".encode_utf16().collect::<Vec<_>>(),
                    f,
                    &clr,
                    &brush,
                    D2D1_DRAW_TEXT_OPTIONS_CLIP,
                    DWRITE_MEASURING_MODE_NATURAL,
                );
            }

            // Filter tabs: All / Images / Text
            let mut tx = pad;
            let ty = 38.0 * s;
            for (idx, (fil, lbl)) in [
                (Filter::All, "All"),
                (Filter::Images, "Images"),
                (Filter::Text, "Text"),
            ]
            .into_iter()
            .enumerate()
            {
                let tw = 62.0 * s;
                let tr = D2D_RECT_F {
                    left: tx,
                    top: ty,
                    right: tx + tw,
                    bottom: ty + 24.0 * s,
                };
                self.tab_rects[idx] = (
                    RECT {
                        left: tr.left as i32,
                        top: tr.top as i32,
                        right: tr.right as i32,
                        bottom: tr.bottom as i32,
                    },
                    fil,
                );
                let active = self.filter == fil;
                brush.SetColor(&d2c(if active { th.accent } else { card_bg }));
                rt.FillRoundedRectangle(
                    &D2D1_ROUNDED_RECT {
                        rect: tr,
                        radiusX: 4.0 * s,
                        radiusY: 4.0 * s,
                    },
                    &brush,
                );
                if let Some(ref f) = fmt_center {
                    brush.SetColor(&d2c(if active {
                        rgba(255, 255, 255, 1.0)
                    } else {
                        th.text_dim
                    }));
                    rt.DrawText(
                        &lbl.encode_utf16().collect::<Vec<_>>(),
                        f,
                        &tr,
                        &brush,
                        D2D1_DRAW_TEXT_OPTIONS_CLIP,
                        DWRITE_MEASURING_MODE_NATURAL,
                    );
                }
                tx += tw + 6.0 * s;
            }

            // Footer: clear-unpinned-on-reboot toggle
            let footer_h = 30.0 * s;
            let reboot_r = D2D_RECT_F {
                left: pad,
                top: hf - footer_h,
                right: wf - pad,
                bottom: hf - 4.0 * s,
            };
            self.reboot_rect = RECT {
                left: reboot_r.left as i32,
                top: reboot_r.top as i32,
                right: reboot_r.right as i32,
                bottom: reboot_r.bottom as i32,
            };
            brush.SetColor(&d2c(th.divider));
            rt.DrawLine(
                windows_numerics::Vector2 {
                    X: 0.0,
                    Y: hf - footer_h - 2.0,
                },
                windows_numerics::Vector2 {
                    X: wf,
                    Y: hf - footer_h - 2.0,
                },
                &brush,
                1.0,
                None,
            );
            if let Some(ref f) = fmt_small {
                let mark = if self.clear_on_reboot { "☑ " } else { "☐ " };
                let label = format!("{mark}Clear unpinned items on reboot");
                brush.SetColor(&d2c(th.text_dim));
                rt.DrawText(
                    &label.encode_utf16().collect::<Vec<_>>(),
                    f,
                    &reboot_r,
                    &brush,
                    D2D1_DRAW_TEXT_OPTIONS_CLIP | D2D1_DRAW_TEXT_OPTIONS_ENABLE_COLOR_FONT,
                    DWRITE_MEASURING_MODE_NATURAL,
                );
            }

            // Items list
            let list_top = 70.0 * s;
            let list_bottom = hf - footer_h - 6.0 * s;
            rt.PushAxisAlignedClip(
                &D2D_RECT_F {
                    left: 0.0,
                    top: list_top,
                    right: wf,
                    bottom: list_bottom,
                },
                D2D1_ANTIALIAS_MODE_ALIASED,
            );

            self.item_rects.clear();
            let indices = self.filtered_indices();
            if indices.is_empty() {
                if let Some(ref f) = fmt_center {
                    brush.SetColor(&d2c(th.text_dim));
                    rt.DrawText(
                        &"No clipboard items yet".encode_utf16().collect::<Vec<_>>(),
                        f,
                        &D2D_RECT_F {
                            left: pad,
                            top: list_top,
                            right: wf - pad,
                            bottom: list_bottom,
                        },
                        &brush,
                        D2D1_DRAW_TEXT_OPTIONS_CLIP,
                        DWRITE_MEASURING_MODE_NATURAL,
                    );
                }
            } else {
                let mut y = list_top - self.scroll as f32 * s;
                let mut total_h = 0.0f32;
                let text_avail_w = (wf - pad * 2.0 - 10.0 * s - 56.0 * s).max(80.0);
                for (row_i, &item_idx) in indices.iter().enumerate() {
                    let it = &self.items[item_idx];
                    let card_h = match &it.data {
                        ClipData::Image { .. } => IMAGE_CARD_H * s,
                        ClipData::Text(text) => {
                            let preview: String =
                                text.trim().chars().take(TEXT_PREVIEW_CHARS).collect();
                            let measured = if let Some(ref f) = fmt_ui {
                                let wide_p: Vec<u16> = preview.encode_utf16().collect();
                                dwrite
                                    .CreateTextLayout(&wide_p, f, text_avail_w, 1000.0 * s)
                                    .ok()
                                    .and_then(|layout| {
                                        let mut m = DWRITE_TEXT_METRICS::default();
                                        layout.GetMetrics(&mut m).ok().map(|_| m.height)
                                    })
                                    .unwrap_or(28.0 * s)
                            } else {
                                28.0 * s
                            };
                            (measured + 18.0 * s).clamp(TEXT_CARD_MIN_H * s, TEXT_CARD_MAX_H * s)
                        }
                    };
                    let card = D2D_RECT_F {
                        left: pad,
                        top: y,
                        right: wf - pad,
                        bottom: y + card_h,
                    };
                    if card.bottom >= list_top && card.top <= list_bottom {
                        let hot = self.hover == Some(row_i) || self.selected == row_i;
                        brush.SetColor(&d2c(if hot { card_hot } else { card_bg }));
                        rt.FillRoundedRectangle(
                            &D2D1_ROUNDED_RECT {
                                rect: card,
                                radiusX: 6.0 * s,
                                radiusY: 6.0 * s,
                            },
                            &brush,
                        );
                        if self.selected == row_i {
                            brush.SetColor(&d2c(th.accent.with_alpha(0.75)));
                            rt.DrawRoundedRectangle(
                                &D2D1_ROUNDED_RECT {
                                    rect: card,
                                    radiusX: 6.0 * s,
                                    radiusY: 6.0 * s,
                                },
                                &brush,
                                1.2 * s,
                                None,
                            );
                        }

                        // Pin + Delete action buttons on right edge
                        let del_r = D2D_RECT_F {
                            left: card.right - 26.0 * s,
                            top: card.top + 6.0 * s,
                            right: card.right - 6.0 * s,
                            bottom: card.top + 26.0 * s,
                        };
                        let pin_r = D2D_RECT_F {
                            left: del_r.left - 24.0 * s,
                            top: card.top + 6.0 * s,
                            right: del_r.left - 4.0 * s,
                            bottom: card.top + 26.0 * s,
                        };
                        if let Some(ref f) = fmt_center {
                            if it.pinned {
                                brush.SetColor(&d2c(th.accent));
                                rt.DrawText(
                                    &"📌".encode_utf16().collect::<Vec<_>>(),
                                    f,
                                    &pin_r,
                                    &brush,
                                    D2D1_DRAW_TEXT_OPTIONS_CLIP
                                        | D2D1_DRAW_TEXT_OPTIONS_ENABLE_COLOR_FONT,
                                    DWRITE_MEASURING_MODE_NATURAL,
                                );
                            } else if self.hover == Some(row_i) || self.selected == row_i {
                                brush.SetColor(&d2c(th.text_dim.with_alpha(0.55)));
                                rt.DrawText(
                                    &"📌".encode_utf16().collect::<Vec<_>>(),
                                    f,
                                    &pin_r,
                                    &brush,
                                    D2D1_DRAW_TEXT_OPTIONS_CLIP,
                                    DWRITE_MEASURING_MODE_NATURAL,
                                );
                            }
                            brush.SetColor(&d2c(th.text_dim));
                            rt.DrawText(
                                &"×".encode_utf16().collect::<Vec<_>>(),
                                f,
                                &del_r,
                                &brush,
                                D2D1_DRAW_TEXT_OPTIONS_CLIP,
                                DWRITE_MEASURING_MODE_NATURAL,
                            );
                        }

                        match &it.data {
                            ClipData::Text(text) => {
                                let preview: String =
                                    text.trim().chars().take(TEXT_PREVIEW_CHARS).collect();
                                if let Some(ref f) = fmt_ui {
                                    brush.SetColor(&d2c(th.text));
                                    rt.DrawText(
                                        &preview.encode_utf16().collect::<Vec<_>>(),
                                        f,
                                        &D2D_RECT_F {
                                            left: card.left + 10.0 * s,
                                            top: card.top + 8.0 * s,
                                            right: pin_r.left - 6.0 * s,
                                            bottom: card.bottom - 8.0 * s,
                                        },
                                        &brush,
                                        D2D1_DRAW_TEXT_OPTIONS_CLIP
                                            | D2D1_DRAW_TEXT_OPTIONS_ENABLE_COLOR_FONT,
                                        DWRITE_MEASURING_MODE_NATURAL,
                                    );
                                }
                            }
                            ClipData::Image {
                                thumb,
                                w: iw,
                                h: ih,
                                ..
                            } => {
                                let props = D2D1_BITMAP_PROPERTIES {
                                    pixelFormat: D2D1_PIXEL_FORMAT {
                                        format: DXGI_FORMAT_B8G8R8A8_UNORM,
                                        alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
                                    },
                                    dpiX: 96.0,
                                    dpiY: 96.0,
                                };
                                if let Ok(bmp) = rt.CreateBitmap(
                                    D2D_SIZE_U {
                                        width: thumb.w,
                                        height: thumb.h,
                                    },
                                    Some(thumb.data.as_ptr() as _),
                                    thumb.w * 4,
                                    &props,
                                ) {
                                    let avail_h = card_h - 16.0 * s;
                                    let k = (avail_h / thumb.h.max(1) as f32)
                                        .min((180.0 * s) / thumb.w.max(1) as f32);
                                    let dw = thumb.w as f32 * k;
                                    let dh = thumb.h as f32 * k;
                                    let dest = D2D_RECT_F {
                                        left: card.left + 10.0 * s,
                                        top: card.top + (card_h - dh) * 0.5,
                                        right: card.left + 10.0 * s + dw,
                                        bottom: card.top + (card_h + dh) * 0.5,
                                    };
                                    rt.DrawBitmap(
                                        &bmp,
                                        Some(&dest),
                                        1.0,
                                        D2D1_BITMAP_INTERPOLATION_MODE_LINEAR,
                                        None,
                                    );
                                    if let Some(ref f) = fmt_small {
                                        brush.SetColor(&d2c(th.text_dim));
                                        let dim_txt = format!("Screenshot · {iw}×{ih}");
                                        rt.DrawText(
                                            &dim_txt.encode_utf16().collect::<Vec<_>>(),
                                            f,
                                            &D2D_RECT_F {
                                                left: dest.right + 10.0 * s,
                                                top: card.top + 32.0 * s,
                                                right: card.right - 8.0 * s,
                                                bottom: card.bottom - 8.0 * s,
                                            },
                                            &brush,
                                            D2D1_DRAW_TEXT_OPTIONS_CLIP,
                                            DWRITE_MEASURING_MODE_NATURAL,
                                        );
                                    }
                                }
                            }
                        }

                        let to_rect = |r: D2D_RECT_F| RECT {
                            left: r.left as i32,
                            top: r.top as i32,
                            right: r.right as i32,
                            bottom: r.bottom as i32,
                        };
                        self.item_rects.push((
                            to_rect(card),
                            item_idx,
                            to_rect(pin_r),
                            to_rect(del_r),
                        ));
                    }
                    y += card_h + 6.0 * s;
                    total_h += card_h + 6.0 * s;
                }
                let view_h = (list_bottom - list_top).max(1.0);
                self.max_scroll = ((total_h - view_h).max(0.0) / s).ceil() as i32;
                self.scroll = self.scroll.clamp(0, self.max_scroll);
            }

            rt.PopAxisAlignedClip();
            if rt.EndDraw(None, None).is_err() {
                self.rt = None;
            }
        }
    }
}

impl Drop for ClipboardManager {
    fn drop(&mut self) {
        self.rt = None;
        unsafe {
            if self.listener_registered {
                let _ = RemoveClipboardFormatListener(self.host_hwnd);
                self.listener_registered = false;
            }
            if !self.popup_hwnd.0.is_null() {
                SetWindowLongPtrW(self.popup_hwnd, GWLP_USERDATA, 0);
                let _ = DestroyWindow(self.popup_hwnd);
                self.popup_hwnd = HWND::default();
            }
        }
    }
}

fn pt_in(r: &RECT, x: i32, y: i32) -> bool {
    x >= r.left && x < r.right && y >= r.top && y < r.bottom
}

unsafe extern "system" fn popup_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let Some(mgr) = popup_ptr(hwnd) else {
        return DefWindowProcW(hwnd, msg, wparam, lparam);
    };
    match msg {
        WM_PAINT => {
            let _ = ValidateRect(Some(hwnd), None);
            mgr.paint(hwnd);
            LRESULT(0)
        }
        WM_ERASEBKGND => LRESULT(1),
        WM_ACTIVATE => {
            if (wparam.0 & 0xffff) as u32 == WA_INACTIVE {
                mgr.hide();
            }
            LRESULT(0)
        }
        WM_MOUSEWHEEL => {
            let d = ((wparam.0 >> 16) & 0xffff) as i16;
            mgr.scroll = (mgr.scroll - (d as i32 / 120) * 56).clamp(0, mgr.max_scroll);
            let _ = InvalidateRect(Some(hwnd), None, false);
            LRESULT(0)
        }
        WM_MOUSEMOVE => {
            let x = (lparam.0 & 0xffff) as i16 as i32;
            let y = ((lparam.0 >> 16) & 0xffff) as i16 as i32;
            let next = mgr
                .item_rects
                .iter()
                .position(|(card, _, _, _)| pt_in(card, x, y));
            if next != mgr.hover {
                mgr.hover = next;
                let _ = InvalidateRect(Some(hwnd), None, false);
            }
            LRESULT(0)
        }
        WM_LBUTTONDOWN => {
            let x = (lparam.0 & 0xffff) as i16 as i32;
            let y = ((lparam.0 >> 16) & 0xffff) as i16 as i32;
            if pt_in(&mgr.clear_rect, x, y) {
                mgr.items.retain(|it| it.pinned);
                mgr.scroll = 0;
                mgr.save();
                let _ = InvalidateRect(Some(hwnd), None, false);
                return LRESULT(0);
            }
            if pt_in(&mgr.reboot_rect, x, y) {
                mgr.clear_on_reboot = !mgr.clear_on_reboot;
                mgr.save();
                let _ = InvalidateRect(Some(hwnd), None, false);
                return LRESULT(0);
            }
            for &(ref r, fil) in &mgr.tab_rects {
                if pt_in(r, x, y) {
                    mgr.filter = fil;
                    mgr.selected = 0;
                    mgr.scroll = 0;
                    let _ = InvalidateRect(Some(hwnd), None, false);
                    return LRESULT(0);
                }
            }
            for (card, item_idx, pin_r, del_r) in mgr.item_rects.clone() {
                if pt_in(&pin_r, x, y) {
                    if let Some(it) = mgr.items.get_mut(item_idx) {
                        it.pinned = !it.pinned;
                    }
                    mgr.save();
                    let _ = InvalidateRect(Some(hwnd), None, false);
                    return LRESULT(0);
                }
                if pt_in(&del_r, x, y) {
                    if item_idx < mgr.items.len() {
                        mgr.items.remove(item_idx);
                    }
                    mgr.save();
                    let _ = InvalidateRect(Some(hwnd), None, false);
                    return LRESULT(0);
                }
                if pt_in(&card, x, y) {
                    mgr.paste_item(item_idx);
                    return LRESULT(0);
                }
            }
            LRESULT(0)
        }
        WM_KEYDOWN => {
            let vk = wparam.0 as u32;
            let indices = mgr.filtered_indices();
            let count = indices.len();
            match vk {
                0x1B => mgr.hide(), // Esc
                0x26 => {
                    // Up
                    if count > 0 {
                        mgr.selected = mgr.selected.saturating_sub(1);
                        if mgr.selected == 0 {
                            mgr.scroll = 0;
                        } else {
                            mgr.scroll = (mgr.scroll - 56).clamp(0, mgr.max_scroll);
                        }
                        let _ = InvalidateRect(Some(hwnd), None, false);
                    }
                }
                0x28 => {
                    // Down
                    if count > 0 {
                        mgr.selected = (mgr.selected + 1).min(count - 1);
                        let _ = InvalidateRect(Some(hwnd), None, false);
                    }
                }
                0x2E => {
                    // Delete key removes the currently highlighted clipboard entry (like Windows).
                    if let Some(&idx) = indices.get(mgr.selected) {
                        if idx < mgr.items.len() {
                            mgr.items.remove(idx);
                            if mgr.selected >= count.saturating_sub(1) {
                                mgr.selected = count.saturating_sub(2);
                            }
                            mgr.save();
                            let _ = InvalidateRect(Some(hwnd), None, false);
                        }
                    }
                }
                0x24 => {
                    // Home
                    mgr.selected = 0;
                    mgr.scroll = 0;
                    let _ = InvalidateRect(Some(hwnd), None, false);
                }
                0x23 => {
                    // End
                    if count > 0 {
                        mgr.selected = count - 1;
                        mgr.scroll = mgr.max_scroll;
                        let _ = InvalidateRect(Some(hwnd), None, false);
                    }
                }
                0x0D => {
                    // Enter
                    if let Some(&idx) = indices.get(mgr.selected) {
                        mgr.paste_item(idx);
                    }
                }
                _ => {}
            }
            LRESULT(0)
        }
        WM_NCDESTROY => {
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}
