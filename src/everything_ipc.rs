//! Zero-DLL native Win32 IPC client for voidtools Everything (1.4 and 1.5a).
//!
//! Communicates directly with a running Everything instance via `WM_COPYDATA`
//! (`EVERYTHING_IPC_COPYDATA_QUERY2W` / `EVERYTHING_IPC_COPYDATA_QUERYW`).
//! Uses a lightweight message-only receiver window on the calling thread so
//! worker threads can query Everything concurrently without blocking the UI.

use std::cell::RefCell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Once;

use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{GetLastError, HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::DataExchange::COPYDATASTRUCT;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::{
    ChangeWindowMessageFilterEx, CreateWindowExW, DefWindowProcW, DestroyWindow,
    DispatchMessageW, FindWindowW, MsgWaitForMultipleObjects, PeekMessageW, RegisterClassW,
    SendMessageTimeoutW, TranslateMessage, HWND_MESSAGE, MSG, MSGFLT_ALLOW, PM_REMOVE,
    QS_ALLINPUT, SMTO_ABORTIFHUNG, WINDOW_EX_STYLE, WINDOW_STYLE, WM_COPYDATA, WNDCLASSW,
};

use crate::fs::{entry_from_parts, Entry};
use crate::platform::{from_wide, wide};

// Everything IPC window class names (1.4 and 1.5a fallback).
const EVERYTHING_WNDCLASS_14: PCWSTR = w!("EVERYTHING_TASKBAR_NOTIFICATION");
const EVERYTHING_WNDCLASS_15A: PCWSTR = w!("EVERYTHING_TASKBAR_NOTIFICATION_(1.5a)");

// Everything IPC WM_COPYDATA command ids.
#[allow(dead_code)]
pub const EVERYTHING_IPC_COPYDATA_QUERYW: usize = 2;
pub const EVERYTHING_IPC_COPYDATA_QUERY2W: usize = 18;

// Everything IPC Query2 request flags (matching everything_ipc.h).
pub const EVERYTHING_IPC_QUERY_REQUEST_NAME: u32 = 0x0000_0001;
#[allow(dead_code)]
pub const EVERYTHING_IPC_QUERY_REQUEST_PATH: u32 = 0x0000_0002;
pub const EVERYTHING_IPC_QUERY_REQUEST_FULL_PATH_AND_NAME: u32 = 0x0000_0004;
#[allow(dead_code)]
pub const EVERYTHING_IPC_QUERY_REQUEST_EXTENSION: u32 = 0x0000_0008;
pub const EVERYTHING_IPC_QUERY_REQUEST_SIZE: u32 = 0x0000_0010;
#[allow(dead_code)]
pub const EVERYTHING_IPC_QUERY_REQUEST_DATE_CREATED: u32 = 0x0000_0020;
pub const EVERYTHING_IPC_QUERY_REQUEST_DATE_MODIFIED: u32 = 0x0000_0040;
#[allow(dead_code)]
pub const EVERYTHING_IPC_QUERY_REQUEST_DATE_ACCESSED: u32 = 0x0000_0080;
pub const EVERYTHING_IPC_QUERY_REQUEST_ATTRIBUTES: u32 = 0x0000_0100;

// Everything IPC item flags.
const EVERYTHING_IPC_FOLDER: u32 = 0x0000_0001;
const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x0000_0010;

// Everything IPC sort types.
pub const EVERYTHING_IPC_SORT_NAME_ASCENDING: u32 = 1;
pub const EVERYTHING_IPC_SORT_DATE_MODIFIED_DESCENDING: u32 = 14;

const REPLY_CLASS: PCWSTR = w!("TExplorerEverythingReply");
const IPC_TIMEOUT_MS: u32 = 500;
const REPLY_WAIT_MS: u32 = 2000;
const HEADER_SIZE_QUERY2: usize = 28; // 7 * u32
const HEADER_SIZE_LIST2: usize = 20; // 5 * u32
const ITEM2_SIZE: usize = 8; // 2 * u32

static REGISTER_ONCE: Once = Once::new();
static NEXT_REPLY_ID: AtomicU32 = AtomicU32::new(0x4556_0001);

#[repr(C)]
#[derive(Clone, Copy)]
struct EverythingIpcQuery2 {
    reply_hwnd: u32,
    reply_copydata_message: u32,
    search_flags: u32,
    offset: u32,
    max_results: u32,
    request_flags: u32,
    sort_type: u32,
}

#[derive(Default)]
struct ReplyBuf {
    expected_id: u32,
    received: bool,
    data: Vec<u8>,
}

thread_local! {
    static REPLY_BUF: RefCell<ReplyBuf> = RefCell::new(ReplyBuf::default());
}

unsafe extern "system" fn reply_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if msg == WM_COPYDATA {
        let cds = lparam.0 as *const COPYDATASTRUCT;
        if !cds.is_null() {
            let cds = &*cds;
            let matched = REPLY_BUF.with(|cell| {
                let mut buf = cell.borrow_mut();
                if buf.expected_id != 0 && cds.dwData == buf.expected_id as usize {
                    if !cds.lpData.is_null() && cds.cbData > 0 {
                        let slice = std::slice::from_raw_parts(
                            cds.lpData as *const u8,
                            cds.cbData as usize,
                        );
                        buf.data.clear();
                        buf.data.extend_from_slice(slice);
                    } else {
                        buf.data.clear();
                    }
                    buf.received = true;
                    true
                } else {
                    false
                }
            });
            if matched {
                return LRESULT(1);
            }
        }
    }
    DefWindowProcW(hwnd, msg, wparam, lparam)
}

fn ensure_reply_class() {
    REGISTER_ONCE.call_once(|| unsafe {
        let instance = GetModuleHandleW(None).unwrap_or_default();
        let wc = WNDCLASSW {
            lpfnWndProc: Some(reply_wndproc),
            hInstance: instance.into(),
            lpszClassName: REPLY_CLASS,
            ..Default::default()
        };
        let _ = RegisterClassW(&wc);
    });
}

/// Locate a running Everything 1.4 or Everything 1.5a IPC window.
pub fn find_window() -> Option<HWND> {
    unsafe {
        for cls in [EVERYTHING_WNDCLASS_14, EVERYTHING_WNDCLASS_15A] {
            if let Ok(hwnd) = FindWindowW(cls, None) {
                if !hwnd.0.is_null() {
                    return Some(hwnd);
                }
            }
        }
    }
    None
}

/// Returns true if Everything 1.4 or 1.5a is currently running and reachable.
pub fn is_running() -> bool {
    find_window().is_some()
}

/// Sends a `QUERY2W` IPC query to Everything and returns the raw `EVERYTHING_IPC_LIST2` bytes.
fn send_query2(
    query: &str,
    search_flags: u32,
    request_flags: u32,
    sort_type: u32,
    max_results: u32,
) -> Option<Vec<u8>> {
    let target = find_window()?;
    ensure_reply_class();

    unsafe {
        let instance = GetModuleHandleW(None).unwrap_or_default();
        let reply_hwnd = CreateWindowExW(
            WINDOW_EX_STYLE::default(),
            REPLY_CLASS,
            w!(""),
            WINDOW_STYLE::default(),
            0,
            0,
            0,
            0,
            Some(HWND_MESSAGE),
            None,
            Some(instance.into()),
            None,
        )
        .ok()?;
        // Allow replies even if Everything is running elevated (UIPI).
        let _ = ChangeWindowMessageFilterEx(reply_hwnd, WM_COPYDATA, MSGFLT_ALLOW, None);

        let reply_id = NEXT_REPLY_ID.fetch_add(1, Ordering::Relaxed);
        REPLY_BUF.with(|cell| {
            let mut b = cell.borrow_mut();
            b.expected_id = reply_id;
            b.received = false;
            b.data.clear();
        });

        let q_wide = wide(query);
        let mut payload = Vec::with_capacity(HEADER_SIZE_QUERY2 + q_wide.len() * 2);
        let header = EverythingIpcQuery2 {
            reply_hwnd: reply_hwnd.0 as usize as u32,
            reply_copydata_message: reply_id,
            search_flags,
            offset: 0,
            max_results,
            request_flags,
            sort_type,
        };
        let header_bytes = std::slice::from_raw_parts(
            &header as *const EverythingIpcQuery2 as *const u8,
            HEADER_SIZE_QUERY2,
        );
        payload.extend_from_slice(header_bytes);
        let str_bytes = std::slice::from_raw_parts(q_wide.as_ptr() as *const u8, q_wide.len() * 2);
        payload.extend_from_slice(str_bytes);

        let cds = COPYDATASTRUCT {
            dwData: EVERYTHING_IPC_COPYDATA_QUERY2W,
            cbData: payload.len() as u32,
            lpData: payload.as_mut_ptr() as *mut _,
        };

        let mut send_result: usize = 0;
        let ok = SendMessageTimeoutW(
            target,
            WM_COPYDATA,
            WPARAM(reply_hwnd.0 as usize),
            LPARAM(&cds as *const COPYDATASTRUCT as isize),
            SMTO_ABORTIFHUNG,
            IPC_TIMEOUT_MS,
            Some(&mut send_result),
        );

        // Everything executes queries asynchronously and delivers the reply via WM_COPYDATA
        // back to `reply_hwnd`, so pump messages on this thread until it arrives (zero busy-spin).
        if ok.0 != 0 && send_result != 0 {
            let start = std::time::Instant::now();
            let mut msg = MSG::default();
            loop {
                while PeekMessageW(&mut msg, Some(reply_hwnd), 0, 0, PM_REMOVE).as_bool() {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
                let done = REPLY_BUF.with(|cell| cell.borrow().received);
                if done {
                    break;
                }
                let elapsed = start.elapsed().as_millis() as u32;
                if elapsed >= REPLY_WAIT_MS {
                    break;
                }
                let remain = REPLY_WAIT_MS - elapsed;
                let _ = MsgWaitForMultipleObjects(None, false, remain.min(100), QS_ALLINPUT);
            }
        }

        let _ = DestroyWindow(reply_hwnd);
        let _ = GetLastError();

        let data = REPLY_BUF.with(|cell| {
            let mut b = cell.borrow_mut();
            b.expected_id = 0;
            if b.received {
                b.received = false;
                Some(std::mem::take(&mut b.data))
            } else {
                None
            }
        });

        if ok.0 == 0 || send_result == 0 {
            return None;
        }
        data
    }
}

#[inline]
fn read_u32(buf: &[u8], off: &mut usize) -> Option<u32> {
    let end = off.checked_add(4)?;
    let bytes: [u8; 4] = buf.get(*off..end)?.try_into().ok()?;
    *off = end;
    Some(u32::from_le_bytes(bytes))
}

#[inline]
fn read_u64(buf: &[u8], off: &mut usize) -> Option<u64> {
    let end = off.checked_add(8)?;
    let bytes: [u8; 8] = buf.get(*off..end)?.try_into().ok()?;
    *off = end;
    Some(u64::from_le_bytes(bytes))
}

/// Reads an Everything IPC length-prefixed UTF-16 string (`DWORD len` + `(len+1) * WCHAR`).
fn read_wstr(buf: &[u8], off: &mut usize) -> Option<String> {
    let len = read_u32(buf, off)? as usize;
    let byte_len = len.checked_add(1)?.checked_mul(2)?;
    let end = off.checked_add(byte_len)?;
    let slice = buf.get(*off..end)?;
    *off = end;
    let units: Vec<u16> = slice
        .chunks_exact(2)
        .take(len)
        .map(|c| u16::from_le_bytes([c[0], c[1]]))
        .collect();
    Some(from_wide(&units))
}

struct ParsedItem {
    flags: u32,
    name: String,
    full_path: String,
    size: u64,
    size_known: bool,
    modified: u64,
    attrs: u32,
}

fn parse_list2(buf: &[u8]) -> Option<Vec<ParsedItem>> {
    if buf.len() < HEADER_SIZE_LIST2 {
        return None;
    }
    let mut hdr = 0usize;
    let _totitems = read_u32(buf, &mut hdr)?;
    let numitems = read_u32(buf, &mut hdr)? as usize;
    let _offset = read_u32(buf, &mut hdr)?;
    let req = read_u32(buf, &mut hdr)?;
    let _sort = read_u32(buf, &mut hdr)?;

    let items_bytes = numitems.checked_mul(ITEM2_SIZE)?;
    if HEADER_SIZE_LIST2.checked_add(items_bytes)? > buf.len() {
        return None;
    }

    let mut out = Vec::with_capacity(numitems.min(100_000));
    for i in 0..numitems {
        let mut ioff = HEADER_SIZE_LIST2 + i * ITEM2_SIZE;
        let flags = read_u32(buf, &mut ioff)?;
        let data_offset = read_u32(buf, &mut ioff)? as usize;
        if data_offset >= buf.len() {
            continue;
        }
        let mut d = data_offset;

        let name = if req & EVERYTHING_IPC_QUERY_REQUEST_NAME != 0 {
            read_wstr(buf, &mut d)?
        } else {
            String::new()
        };
        if req & EVERYTHING_IPC_QUERY_REQUEST_PATH != 0 {
            let _ = read_wstr(buf, &mut d)?;
        }
        let full_path = if req & EVERYTHING_IPC_QUERY_REQUEST_FULL_PATH_AND_NAME != 0 {
            read_wstr(buf, &mut d)?
        } else {
            String::new()
        };
        if req & EVERYTHING_IPC_QUERY_REQUEST_EXTENSION != 0 {
            let _ = read_wstr(buf, &mut d)?;
        }
        let (size, size_known) = if req & EVERYTHING_IPC_QUERY_REQUEST_SIZE != 0 {
            let raw = read_u64(buf, &mut d)?;
            // Everything uses u64::MAX (INVALID_FILE_SIZE) when a size isn't indexed/available.
            if raw == u64::MAX {
                (0, false)
            } else {
                (raw, true)
            }
        } else {
            (0, false)
        };
        if req & EVERYTHING_IPC_QUERY_REQUEST_DATE_CREATED != 0 {
            let _ = read_u64(buf, &mut d)?;
        }
        let modified = if req & EVERYTHING_IPC_QUERY_REQUEST_DATE_MODIFIED != 0 {
            let raw = read_u64(buf, &mut d)?;
            if raw == u64::MAX { 0 } else { raw }
        } else {
            0
        };
        if req & EVERYTHING_IPC_QUERY_REQUEST_DATE_ACCESSED != 0 {
            let _ = read_u64(buf, &mut d)?;
        }
        let attrs = if req & EVERYTHING_IPC_QUERY_REQUEST_ATTRIBUTES != 0 {
            let raw = read_u32(buf, &mut d)?;
            if raw == u32::MAX { 0 } else { raw }
        } else {
            0
        };

        out.push(ParsedItem {
            flags,
            name,
            full_path,
            size,
            size_known,
            modified,
            attrs,
        });
    }
    Some(out)
}

/// Normalize a folder path string for Everything's `parent:"..."` syntax.
fn clean_dir_str(dir: &Path) -> String {
    let s = dir.to_string_lossy();
    let s = s.strip_prefix(r"\\?\").unwrap_or(&s);
    if s.len() > 3 {
        s.trim_end_matches(['\\', '/']).to_string()
    } else {
        s.to_string()
    }
}

/// Batch-queries Everything IPC for exact byte sizes of ALL direct child folders inside `dir`.
/// Uses `folder:parent:"..."` so even folders with 100k files return tiny IPC payloads in a few ms.
/// Returns `None` if Everything is not running or did not reply.
pub fn query_folder_sizes(dir: &Path) -> Option<HashMap<String, u64>> {
    let path_str = clean_dir_str(dir);
    let query = format!(r#"folder:parent:"{path_str}""#);
    let raw = send_query2(
        &query,
        0,
        EVERYTHING_IPC_QUERY_REQUEST_NAME | EVERYTHING_IPC_QUERY_REQUEST_SIZE,
        EVERYTHING_IPC_SORT_NAME_ASCENDING,
        200_000,
    )?;
    let items = parse_list2(&raw)?;
    let mut map = HashMap::with_capacity(items.len());
    for it in items {
        if it.size_known && !it.name.is_empty() {
            map.insert(it.name.to_lowercase(), it.size);
        }
    }
    Some(map)
}

/// Instant MFT-speed search via Everything IPC.
/// `root`: `None` or empty path searches all indexed drives.
/// `subfolders`: if false and `root` is present, restricts to direct children (`parent:"..."`).
pub fn query_search(
    root: Option<&Path>,
    query: &str,
    subfolders: bool,
    max_results: u32,
) -> Option<Vec<Entry>> {
    let q = query.trim();
    let full_query = match root.filter(|p| !p.as_os_str().is_empty()) {
        Some(r) => {
            let p = clean_dir_str(r);
            if subfolders {
                let sep = if p.ends_with('\\') { "" } else { "\\" };
                if q.is_empty() {
                    format!(r#""{p}{sep}""#)
                } else {
                    format!(r#""{p}{sep}" {q}"#)
                }
            } else if q.is_empty() {
                format!(r#"parent:"{p}""#)
            } else {
                format!(r#"parent:"{p}" {q}"#)
            }
        }
        None => q.to_string(),
    };
    let req = EVERYTHING_IPC_QUERY_REQUEST_NAME
        | EVERYTHING_IPC_QUERY_REQUEST_FULL_PATH_AND_NAME
        | EVERYTHING_IPC_QUERY_REQUEST_SIZE
        | EVERYTHING_IPC_QUERY_REQUEST_DATE_MODIFIED
        | EVERYTHING_IPC_QUERY_REQUEST_ATTRIBUTES;
    let raw = send_query2(
        &full_query,
        0,
        req,
        EVERYTHING_IPC_SORT_NAME_ASCENDING,
        max_results,
    )?;
    let items = parse_list2(&raw)?;
    Some(items_to_entries(items))
}

/// Queries Everything IPC strictly inside the user's Pictures & Videos folders (like Windows 11
/// Explorer's Gallery — <15ms instead of scanning millions of system/game textures across drives).
pub fn query_gallery_media(max_results: u32) -> Option<Vec<Entry>> {
    use windows::Win32::UI::Shell::{FOLDERID_Pictures, FOLDERID_Videos};
    let mut parts = Vec::new();
    for id in [&FOLDERID_Pictures, &FOLDERID_Videos] {
        if let Some(p) = crate::platform::known_folder(id) {
            let s = clean_dir_str(&p);
            let sep = if s.ends_with('\\') { "" } else { "\\" };
            parts.push(format!(r#""{s}{sep}""#));
        }
    }
    let query = if parts.is_empty() {
        "file: ext:jpg;jpeg;png;webp;gif;bmp;heic;mp4;mkv;mov".to_string()
    } else {
        format!(
            "file: <{}> ext:jpg;jpeg;png;webp;gif;bmp;heic;mp4;mkv;mov",
            parts.join(" | ")
        )
    };
    let req = EVERYTHING_IPC_QUERY_REQUEST_NAME
        | EVERYTHING_IPC_QUERY_REQUEST_FULL_PATH_AND_NAME
        | EVERYTHING_IPC_QUERY_REQUEST_SIZE
        | EVERYTHING_IPC_QUERY_REQUEST_DATE_MODIFIED
        | EVERYTHING_IPC_QUERY_REQUEST_ATTRIBUTES;
    let raw = send_query2(
        &query,
        0,
        req,
        EVERYTHING_IPC_SORT_DATE_MODIFIED_DESCENDING,
        max_results,
    )?;
    let items = parse_list2(&raw)?;
    Some(items_to_entries(items))
}

fn items_to_entries(items: Vec<ParsedItem>) -> Vec<Entry> {
    items
        .into_iter()
        .filter_map(|it| {
            let path = if !it.full_path.is_empty() {
                PathBuf::from(&it.full_path)
            } else {
                return None;
            };
            let name = if !it.name.is_empty() {
                it.name
            } else {
                path.file_name()?.to_string_lossy().into_owned()
            };
            let is_dir = (it.flags & EVERYTHING_IPC_FOLDER != 0)
                || (it.attrs & FILE_ATTRIBUTE_DIRECTORY != 0);
            let attrs = if is_dir {
                it.attrs | FILE_ATTRIBUTE_DIRECTORY
            } else {
                it.attrs
            };
            let mut e = entry_from_parts(path, name, attrs, it.size, it.modified);
            e.size = it.size;
            e.size_known = it.size_known || !is_dir;
            Some(e)
        })
        .collect()
}

/// Human-friendly byte size formatting (`1.42 GB`, `840 MB`, `12.4 KB`, `512 B`).
pub fn format_size(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = KB * 1024.0;
    const GB: f64 = MB * 1024.0;
    const TB: f64 = GB * 1024.0;
    let b = bytes as f64;
    if bytes < 1024 {
        format!("{bytes} B")
    } else if b < MB {
        let v = b / KB;
        if v >= 100.0 {
            format!("{v:.0} KB")
        } else {
            format!("{v:.1} KB")
        }
    } else if b < GB {
        let v = b / MB;
        if v >= 100.0 {
            format!("{v:.0} MB")
        } else if v >= 10.0 {
            format!("{v:.1} MB")
        } else {
            format!("{v:.2} MB")
        }
    } else if b < TB {
        let v = b / GB;
        if v >= 100.0 {
            format!("{v:.0} GB")
        } else {
            format!("{v:.2} GB")
        }
    } else {
        format!("{:.2} TB", b / TB)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn size_formatting() {
        assert_eq!(format_size(0), "0 B");
        assert_eq!(format_size(512), "512 B");
        assert_eq!(format_size(12_698), "12.4 KB");
        assert_eq!(format_size(840 * 1024 * 1024), "840 MB");
        assert_eq!(format_size((1.42 * 1024.0 * 1024.0 * 1024.0) as u64), "1.42 GB");
    }

    #[test]
    fn parse_empty_list2() {
        let mut buf = Vec::new();
        for v in [0u32, 0, 0, EVERYTHING_IPC_QUERY_REQUEST_NAME, 1] {
            buf.extend_from_slice(&v.to_le_bytes());
        }
        let parsed = parse_list2(&buf).unwrap();
        assert!(parsed.is_empty());
    }

    #[test]
    #[ignore]
    fn live_folder_sizes() {
        let t = std::time::Instant::now();
        let res = query_folder_sizes(Path::new(r"C:\Users\toufiq\Downloads"));
        println!("live_folder_sizes took {:?}, count={:?}", t.elapsed(), res.as_ref().map(|m| m.len()));
        assert!(res.is_some());
        let map = res.unwrap();
        assert!(!map.is_empty());
        for (k, v) in map.iter().take(5) {
            println!("  {k} => {} ({v} bytes)", format_size(*v));
        }
    }
}
