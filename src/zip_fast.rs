//! Ultra-fast parallel ZIP browser & extractor powered by pure-Rust `zlib-rs` (SIMD AVX2/SSE4.2).
//!
//! * Opening a `.zip` reads only the EOCD + Central Directory from the tail (~1-2 ms).
//! * Extracting a `.zip` decompresses independent entries concurrently across CPU cores at
//!   `THREAD_PRIORITY_BELOW_NORMAL` with streaming 256 KB buffers (low RAM budget, zero
//!   external process overhead, zero directory-polling I/O storms), supporting live byte-accurate
//!   progress, speed, ETA, Pause/Resume, and Cancel.
//! * Non-ZIP archives (`.7z`, `.rar`, `.tar`, `.gz`, `.tgz`, `.xz`, `.bz2`) and encrypted/exotic
//!   ZIP entries fall back cleanly to Windows' native C `bsdtar` (`System32\tar.exe`).

use std::collections::HashSet;
use std::fs::File;
use std::io::{BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use flate2::bufread::DeflateDecoder;
use windows::Win32::Storage::FileSystem::{FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_NORMAL};

use crate::fs::{entry_from_parts, Entry};
use crate::msg::{Msg, Notifier};
use crate::ops::{self, JobControl, JobKind, JobProgress};

const SIG_EOCD: u32 = 0x0605_4b50;
const SIG_CDH: u32 = 0x0201_4b50;
const SIG_LFH: u32 = 0x0403_4b50;
const BUF_SIZE: usize = 512 * 1024;
const CHUNK_SIZE: usize = 128 * 1024;

#[derive(Clone, Debug)]
struct ZipItem {
    /// Forward-slash normalized path inside the archive (trailing `/` means directory).
    name: String,
    flags: u16,
    method: u16,
    crc32: u32,
    compressed: u64,
    uncompressed: u64,
    dos_time: u16,
    dos_date: u16,
    external_attr: u32,
    local_header_off: u64,
    is_dir: bool,
}

fn dos_to_filetime(date: u16, time: u16) -> u64 {
    if date == 0 {
        return 0;
    }
    let year = ((date >> 9) & 0x7f) + 1980;
    let month = ((date >> 5) & 0x0f).clamp(1, 12);
    let day = (date & 0x1f).clamp(1, 31);
    let hour = ((time >> 11) & 0x1f).min(23);
    let min = ((time >> 5) & 0x3f).min(59);
    let sec = ((time & 0x1f) * 2).min(59);
    unsafe {
        use windows::Win32::Foundation::{FILETIME, SYSTEMTIME};
        use windows::Win32::System::Time::{SystemTimeToFileTime, TzSpecificLocalTimeToSystemTime};
        let local = SYSTEMTIME {
            wYear: year,
            wMonth: month,
            wDay: day,
            wHour: hour,
            wMinute: min,
            wSecond: sec,
            ..Default::default()
        };
        let mut utc = SYSTEMTIME::default();
        let mut ft = FILETIME::default();
        if TzSpecificLocalTimeToSystemTime(None, &local, &mut utc).is_err() {
            utc = local;
        }
        if SystemTimeToFileTime(&utc, &mut ft).is_ok() {
            ((ft.dwHighDateTime as u64) << 32) | ft.dwLowDateTime as u64
        } else {
            0
        }
    }
}

#[inline]
fn read_u16_le(b: &[u8], off: usize) -> Option<u16> {
    Some(u16::from_le_bytes(b.get(off..off + 2)?.try_into().ok()?))
}

#[inline]
fn read_u32_le(b: &[u8], off: usize) -> Option<u32> {
    Some(u32::from_le_bytes(b.get(off..off + 4)?.try_into().ok()?))
}

#[inline]
fn read_u64_le(b: &[u8], off: usize) -> Option<u64> {
    Some(u64::from_le_bytes(b.get(off..off + 8)?.try_into().ok()?))
}

/// Checks whether a single path segment is a Windows reserved DOS device name
/// (e.g. `CON`, `NUL`, `PRN`, `AUX`, `COM1`–`COM9`, `LPT1`–`LPT9`, with or without extension).
fn is_reserved_windows_name(seg: &str) -> bool {
    let base = seg.split('.').next().unwrap_or(seg);
    let upper = base.to_ascii_uppercase();
    matches!(
        upper.as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "CONIN$"
            | "CONOUT$"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    )
}

fn is_safe_segment(seg: &str) -> bool {
    if seg.is_empty() || seg == "." || seg == ".." {
        return false;
    }
    if seg.ends_with('.') || seg.ends_with(' ') {
        return false;
    }
    if seg.chars().any(|c| {
        matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*') || (c as u32) < 0x20
    }) {
        return false;
    }
    !is_reserved_windows_name(seg)
}

/// Sanitizes an archive entry path to prevent Zip-Slip traversal, ADS (`:`), UNC/drive letters,
/// reserved Windows device names, trailing dots/spaces, and invalid filename characters.
fn safe_rel_path(raw: &str) -> Option<PathBuf> {
    if raw.contains('\0') || raw.contains(':') || raw.starts_with('/') || raw.starts_with('\\') {
        return None;
    }
    let replaced = raw.replace('/', "\\");
    let mut out = PathBuf::new();
    for part in Path::new(&replaced).components() {
        match part {
            Component::Normal(s) => {
                let seg = s.to_str()?;
                if !is_safe_segment(seg) {
                    return None;
                }
                out.push(seg);
            }
            Component::CurDir => {}
            Component::ParentDir | Component::Prefix(_) | Component::RootDir => return None,
        }
    }
    (!out.as_os_str().is_empty()).then_some(out)
}

fn is_unix_symlink(external_attr: u32) -> bool {
    ((external_attr >> 16) & 0o170000) == 0o120000
}

/// Reads the Central Directory entries (ZIP32 & ZIP64) from a `.zip` file.
fn read_central_dir(zip_path: &Path) -> Result<Vec<ZipItem>, String> {
    let mut f = File::open(zip_path).map_err(|e| e.to_string())?;
    let file_len = f.metadata().map_err(|e| e.to_string())?.len();
    if file_len < 22 {
        return Err("Not a valid ZIP archive.".into());
    }
    let tail_len = file_len.min(65536 + 22) as usize;
    let tail_start = file_len - tail_len as u64;
    f.seek(SeekFrom::Start(tail_start))
        .map_err(|e| e.to_string())?;
    let mut tail = vec![0u8; tail_len];
    f.read_exact(&mut tail).map_err(|e| e.to_string())?;

    let mut eocd_off = None;
    for i in (0..=tail.len().saturating_sub(22)).rev() {
        if read_u32_le(&tail, i) == Some(SIG_EOCD) {
            eocd_off = Some(i);
            break;
        }
    }
    let eocd = eocd_off.ok_or_else(|| "ZIP end-of-central-directory not found.".to_string())?;
    let mut total_entries = read_u16_le(&tail, eocd + 10).unwrap_or(0) as u64;
    let mut cd_size = read_u32_le(&tail, eocd + 12).unwrap_or(0) as u64;
    let mut cd_offset = read_u32_le(&tail, eocd + 16).unwrap_or(0) as u64;

    // ZIP64 locator check (20 bytes immediately before EOCD).
    if (cd_offset == 0xFFFF_FFFF || cd_size == 0xFFFF_FFFF || total_entries == 0xFFFF) && eocd >= 20
    {
        let loc = eocd - 20;
        if read_u32_le(&tail, loc) == Some(0x0706_4b50) {
            if let Some(eocd64_pos) = read_u64_le(&tail, loc + 8) {
                if eocd64_pos
                    .checked_add(56)
                    .is_some_and(|end| end <= file_len)
                {
                    let mut hdr = [0u8; 56];
                    if f.seek(SeekFrom::Start(eocd64_pos)).is_ok()
                        && f.read_exact(&mut hdr).is_ok()
                        && read_u32_le(&hdr, 0) == Some(0x0606_4b50)
                    {
                        total_entries = read_u64_le(&hdr, 32).unwrap_or(total_entries);
                        cd_size = read_u64_le(&hdr, 40).unwrap_or(cd_size);
                        cd_offset = read_u64_le(&hdr, 48).unwrap_or(cd_offset);
                    }
                }
            }
        }
    }

    if cd_offset >= file_len || cd_size > 128 * 1024 * 1024 {
        return Err("ZIP central directory out of bounds.".into());
    }
    let read_size = cd_size.min(file_len - cd_offset) as usize;
    f.seek(SeekFrom::Start(cd_offset))
        .map_err(|e| e.to_string())?;
    let mut cd = vec![0u8; read_size];
    f.read_exact(&mut cd).map_err(|e| e.to_string())?;

    let mut out = Vec::with_capacity(total_entries.min(100_000) as usize);
    let mut off = 0usize;
    while off.checked_add(46).is_some_and(|end| end <= cd.len()) {
        if read_u32_le(&cd, off) != Some(SIG_CDH) {
            break;
        }
        let flags = read_u16_le(&cd, off + 8).unwrap_or(0);
        let method = read_u16_le(&cd, off + 10).unwrap_or(0);
        let dos_time = read_u16_le(&cd, off + 12).unwrap_or(0);
        let dos_date = read_u16_le(&cd, off + 14).unwrap_or(0);
        let crc32 = read_u32_le(&cd, off + 16).unwrap_or(0);
        let mut comp = read_u32_le(&cd, off + 20).unwrap_or(0) as u64;
        let mut uncomp = read_u32_le(&cd, off + 24).unwrap_or(0) as u64;
        let name_len = read_u16_le(&cd, off + 28).unwrap_or(0) as usize;
        let extra_len = read_u16_le(&cd, off + 30).unwrap_or(0) as usize;
        let comment_len = read_u16_le(&cd, off + 32).unwrap_or(0) as usize;
        let external_attr = read_u32_le(&cd, off + 38).unwrap_or(0);
        let mut local_off = read_u32_le(&cd, off + 42).unwrap_or(0) as u64;
        let name_start = off + 46;
        let Some(name_end) = name_start.checked_add(name_len) else {
            break;
        };
        if name_end > cd.len() {
            break;
        }
        let name = String::from_utf8_lossy(&cd[name_start..name_end]).replace('\\', "/");

        // Parse ZIP64 extra field (in spec order: uncompressed, compressed, local_header_offset).
        if (uncomp == 0xFFFF_FFFF || comp == 0xFFFF_FFFF || local_off == 0xFFFF_FFFF)
            && extra_len >= 4
        {
            let mut ex = name_end;
            let ex_end = name_end.saturating_add(extra_len).min(cd.len());
            while ex.checked_add(4).is_some_and(|end| end <= ex_end) {
                let tag = read_u16_le(&cd, ex).unwrap_or(0);
                let sz = read_u16_le(&cd, ex + 2).unwrap_or(0) as usize;
                if tag == 0x0001 {
                    let mut p = ex + 4;
                    let limit = p.saturating_add(sz).min(ex_end);
                    if uncomp == 0xFFFF_FFFF && p + 8 <= limit {
                        uncomp = read_u64_le(&cd, p).unwrap_or(uncomp);
                        p += 8;
                    }
                    if comp == 0xFFFF_FFFF && p + 8 <= limit {
                        comp = read_u64_le(&cd, p).unwrap_or(comp);
                        p += 8;
                    }
                    if local_off == 0xFFFF_FFFF && p + 8 <= limit {
                        local_off = read_u64_le(&cd, p).unwrap_or(local_off);
                    }
                    break;
                }
                let Some(next_ex) = ex.checked_add(4).and_then(|v| v.checked_add(sz)) else {
                    break;
                };
                ex = next_ex;
            }
        }

        let is_dir = name.ends_with('/');
        out.push(ZipItem {
            name,
            flags,
            method,
            crc32,
            compressed: comp,
            uncompressed: uncomp,
            dos_time,
            dos_date,
            external_attr,
            local_header_off: local_off,
            is_dir,
        });
        let Some(next_off) = name_end
            .checked_add(extra_len)
            .and_then(|v| v.checked_add(comment_len))
        else {
            break;
        };
        off = next_off;
    }
    Ok(out)
}

/// Lists immediate children inside `zip_path` under `prefix` (e.g. `""` or `"folder/"`).
pub fn list_zip_dir(zip_path: &Path, prefix: &str) -> Result<Vec<Entry>, String> {
    let items = read_central_dir(zip_path)?;
    let norm_prefix = if prefix.is_empty() {
        String::new()
    } else {
        let mut s = prefix.replace('\\', "/");
        if !s.ends_with('/') {
            s.push('/');
        }
        s
    };

    let mut seen_dirs = HashSet::new();
    let mut entries = Vec::new();
    for it in items {
        let rel = if norm_prefix.is_empty() {
            it.name.as_str()
        } else if let Some(r) = it.name.strip_prefix(&norm_prefix) {
            r
        } else {
            continue;
        };
        if rel.is_empty() {
            continue;
        }
        if let Some(slash) = rel.find('/') {
            let dir_name = &rel[..slash];
            if dir_name.is_empty() || !seen_dirs.insert(dir_name.to_lowercase()) {
                continue;
            }
            let virtual_path = zip_path.join(format!("{norm_prefix}{dir_name}"));
            let mut e = entry_from_parts(
                virtual_path,
                dir_name.to_string(),
                FILE_ATTRIBUTE_DIRECTORY.0,
                0,
                dos_to_filetime(it.dos_date, it.dos_time),
            );
            e.size_known = false;
            entries.push(e);
        } else if !it.is_dir {
            let virtual_path = zip_path.join(format!("{norm_prefix}{rel}"));
            let mut e = entry_from_parts(
                virtual_path,
                rel.to_string(),
                FILE_ATTRIBUTE_NORMAL.0,
                it.uncompressed,
                dos_to_filetime(it.dos_date, it.dos_time),
            );
            e.size_known = true;
            entries.push(e);
        }
    }
    Ok(entries)
}

fn find_tar_exe() -> PathBuf {
    let sys = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into());
    PathBuf::from(sys).join("System32").join("tar.exe")
}

fn lower_thread_priority() {
    unsafe {
        use windows::Win32::System::Threading::{
            GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_BELOW_NORMAL,
        };
        let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL);
    }
}

/// Extracts a single `ZipItem` from an already-opened archive `File` handle straight to `dst`.
fn extract_one_item(
    zip_file: &mut File,
    item: &ZipItem,
    dst: &Path,
    ctrl: &JobControl,
    done_bytes: &AtomicU64,
) -> Result<(), String> {
    if !ctrl.wait_if_paused() {
        return Err("cancelled".into());
    }
    zip_file
        .seek(SeekFrom::Start(item.local_header_off))
        .map_err(|e| e.to_string())?;
    let mut lfh = [0u8; 30];
    zip_file.read_exact(&mut lfh).map_err(|e| e.to_string())?;
    if read_u32_le(&lfh, 0) != Some(SIG_LFH) {
        return Err("bad local header".into());
    }
    let name_len = read_u16_le(&lfh, 26).unwrap_or(0) as u64;
    let extra_len = read_u16_le(&lfh, 28).unwrap_or(0) as u64;
    let data_start = item
        .local_header_off
        .checked_add(30)
        .and_then(|v| v.checked_add(name_len))
        .and_then(|v| v.checked_add(extra_len))
        .ok_or_else(|| "local header offset overflow".to_string())?;
    zip_file
        .seek(SeekFrom::Start(data_start))
        .map_err(|e| e.to_string())?;

    const MAX_PREALLOC: u64 = 256 * 1024 * 1024;
    const MAX_DECEPTIVE_ENTRY: u64 = 16 * 1024 * 1024 * 1024;
    let has_data_desc = (item.flags & (1 << 3)) != 0;
    let max_output = if item.uncompressed > 0 {
        item.uncompressed
    } else if has_data_desc {
        item.compressed
            .saturating_mul(1024)
            .clamp(16 * 1024 * 1024, MAX_DECEPTIVE_ENTRY)
    } else {
        0
    };

    let out_file = File::create(dst).map_err(|e| e.to_string())?;
    if item.uncompressed >= 64 * 1024 && item.uncompressed <= MAX_PREALLOC {
        let _ = out_file.set_len(item.uncompressed);
    }
    let mut writer = BufWriter::with_capacity(BUF_SIZE, out_file);
    let mut buf = [0u8; CHUNK_SIZE];
    let mut crc = flate2::Crc::new();
    let mut written = 0u64;

    let res: Result<(), String> = match item.method {
        0 => {
            let mut remaining = item.compressed;
            let mut err = Ok(());
            while remaining > 0 {
                if !ctrl.wait_if_paused() {
                    err = Err("cancelled".into());
                    break;
                }
                let want = (remaining as usize).min(buf.len());
                let n = match zip_file.read(&mut buf[..want]) {
                    Ok(n) => n,
                    Err(e) => {
                        err = Err(e.to_string());
                        break;
                    }
                };
                if n == 0 {
                    err = Err("unexpected EOF".into());
                    break;
                }
                written = written.saturating_add(n as u64);
                if written > max_output {
                    err = Err("zip entry exceeds declared size".into());
                    break;
                }
                crc.update(&buf[..n]);
                if let Err(e) = writer.write_all(&buf[..n]) {
                    err = Err(e.to_string());
                    break;
                }
                remaining -= n as u64;
                done_bytes.fetch_add(n as u64, Ordering::Relaxed);
            }
            err
        }
        8 => {
            let limited = (&mut *zip_file).take(item.compressed);
            let reader = BufReader::with_capacity(BUF_SIZE, limited);
            let mut decoder = DeflateDecoder::new(reader);
            let mut err = Ok(());
            loop {
                if !ctrl.wait_if_paused() {
                    err = Err("cancelled".into());
                    break;
                }
                let n = match decoder.read(&mut buf) {
                    Ok(n) => n,
                    Err(e) => {
                        err = Err(e.to_string());
                        break;
                    }
                };
                if n == 0 {
                    break;
                }
                written = written.saturating_add(n as u64);
                if written > max_output {
                    err = Err("zip bomb protection: entry exceeds declared size".into());
                    break;
                }
                crc.update(&buf[..n]);
                if let Err(e) = writer.write_all(&buf[..n]) {
                    err = Err(e.to_string());
                    break;
                }
                done_bytes.fetch_add(n as u64, Ordering::Relaxed);
            }
            err
        }
        _ => Err("unsupported method".into()),
    };
    if let Err(e) = res {
        drop(writer);
        let _ = std::fs::remove_file(dst);
        return Err(e);
    }
    if let Err(e) = writer.flush() {
        drop(writer);
        let _ = std::fs::remove_file(dst);
        return Err(e.to_string());
    }
    if (item.crc32 != 0 || item.uncompressed > 0) && crc.sum() != item.crc32 {
        drop(writer);
        let _ = std::fs::remove_file(dst);
        return Err("CRC-32 mismatch".into());
    }
    Ok(())
}

enum ExtractOutcome {
    Done(u64),
    Fallback,
    Aborted,
}

/// Extracts a ZIP in parallel using `zlib-rs` SIMD across CPU cores.
fn extract_zip_parallel(
    zip_path: &Path,
    dest_dir: &Path,
    ctrl: &Arc<JobControl>,
    title: &str,
    notifier: &Notifier,
) -> ExtractOutcome {
    let Ok(items) = read_central_dir(zip_path) else {
        return ExtractOutcome::Fallback;
    };
    // Fall back to tar.exe only if encrypted or using an exotic compression method.
    if items
        .iter()
        .any(|it| !it.is_dir && ((it.flags & 1) != 0 || !matches!(it.method, 0 | 8)))
    {
        return ExtractOutcome::Fallback;
    }

    // Refuse obvious zip bombs before creating directories or allocating disk space.
    const BOMB_TOTAL_THRESHOLD: u64 = 16 * 1024 * 1024 * 1024;
    let total_comp: u64 = items
        .iter()
        .filter(|it| !it.is_dir)
        .map(|it| it.compressed)
        .fold(0u64, u64::saturating_add);
    let total_uncomp: u64 = items
        .iter()
        .filter(|it| !it.is_dir)
        .map(|it| it.uncompressed)
        .fold(0u64, u64::saturating_add);
    if total_uncomp > BOMB_TOTAL_THRESHOLD && total_uncomp > total_comp.saturating_mul(500) {
        return ExtractOutcome::Aborted;
    }

    let _ = std::fs::create_dir_all(dest_dir);

    // Deduplicate and pre-create every needed directory ONCE before spawning workers.
    let mut dirs_to_make: HashSet<PathBuf> = HashSet::new();
    let mut files: Vec<(ZipItem, PathBuf)> = Vec::with_capacity(items.len());
    let mut total_bytes: u64 = 0;

    for it in items {
        if is_unix_symlink(it.external_attr) {
            continue;
        }
        let Some(rel) = safe_rel_path(&it.name) else {
            continue;
        };
        let target = dest_dir.join(rel);
        if it.is_dir {
            dirs_to_make.insert(target);
        } else {
            if let Some(p) = target.parent() {
                if p != dest_dir {
                    dirs_to_make.insert(p.to_path_buf());
                }
            }
            total_bytes = total_bytes.saturating_add(it.uncompressed);
            files.push((it, target));
        }
    }

    // Explorer writes what it can first and only then asks about names the destination already
    // holds, so a pending answer never delays files that were free to extract.
    files.sort_by_key(|(_, dst)| usize::from(std::fs::symlink_metadata(dst).is_err()));

    let mut sorted_dirs: Vec<PathBuf> = dirs_to_make.into_iter().collect();
    sorted_dirs.sort_by_key(|p| p.as_os_str().len());
    for d in sorted_dirs {
        let _ = std::fs::create_dir_all(d);
    }

    let total_files = files.len();
    let zip_label: Arc<str> = Arc::from(
        zip_path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "archive".to_string()),
    );
    let done_bytes = Arc::new(AtomicU64::new(0));
    let done_files = Arc::new(AtomicUsize::new(0));
    let current_name = Arc::new(Mutex::new(String::new()));
    let finished = Arc::new(AtomicBool::new(false));
    let had_error = Arc::new(AtomicBool::new(false));

    notifier.send(Msg::JobProgress(JobProgress {
        id: ctrl.id,
        kind: JobKind::Extract,
        title: title.to_string(),
        current_file: zip_path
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

    // Dedicated lightweight progress emitter (zero disk polling, pause-aware speed/ETA).
    let reporter_done = finished.clone();
    let reporter_ctrl = ctrl.clone();
    let reporter_bytes = done_bytes.clone();
    let reporter_files = done_files.clone();
    let reporter_cur = current_name.clone();
    let reporter_title = title.to_string();
    let reporter_notifier = notifier.clone();
    let reporter = std::thread::spawn(move || {
        let mut last_tick = Instant::now();
        let mut active_secs = 0.0f64;
        let mut ema_speed = 0.0f64;
        let mut prev_bytes = 0u64;
        while !reporter_done.load(Ordering::Relaxed) {
            std::thread::sleep(Duration::from_millis(60));
            if reporter_done.load(Ordering::Relaxed) {
                break;
            }
            let now = Instant::now();
            let dt = now.duration_since(last_tick).as_secs_f64();
            last_tick = now;
            let paused = reporter_ctrl.is_paused();
            let db = reporter_bytes.load(Ordering::Relaxed);
            if !paused {
                active_secs += dt;
                let delta = db.saturating_sub(prev_bytes) as f64;
                prev_bytes = db;
                let inst_speed = if dt > 0.001 { delta / dt } else { 0.0 };
                let avg_speed = if active_secs > 0.05 {
                    db as f64 / active_secs
                } else {
                    inst_speed
                };
                ema_speed = if ema_speed <= 0.0 {
                    avg_speed
                } else {
                    ema_speed * 0.65 + inst_speed * 0.35
                };
            }
            let df = reporter_files.load(Ordering::Relaxed);
            let cur = reporter_cur
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            let eff_total = total_bytes.max(db);
            reporter_notifier.send(Msg::JobProgress(JobProgress {
                id: reporter_ctrl.id,
                kind: JobKind::Extract,
                title: reporter_title.clone(),
                current_file: cur,
                done_files: df,
                total_files,
                done_bytes: db.min(eff_total),
                total_bytes,
                speed_bps: ema_speed.max(0.0) as u64,
                paused,
                indeterminate: total_bytes == 0,
            }));
        }
    });

    if !files.is_empty() {
        let workers = std::thread::available_parallelism()
            .map(|n| n.get().clamp(2, 12))
            .unwrap_or(6)
            .min(files.len());
        let queue = Arc::new(Mutex::new(files));
        std::thread::scope(|scope| {
            for _ in 0..workers {
                let q = queue.clone();
                let db = done_bytes.clone();
                let df = done_files.clone();
                let cur_name = current_name.clone();
                let err_flag = had_error.clone();
                let ctrl = ctrl.clone();
                let notifier = notifier.clone();
                let zip_label = zip_label.clone();
                scope.spawn(move || {
                    lower_thread_priority();
                    let Ok(mut zf) = File::open(zip_path) else {
                        err_flag.store(true, Ordering::Relaxed);
                        return;
                    };
                    loop {
                        if ctrl.is_cancelled() {
                            return;
                        }
                        let next = q.lock().unwrap_or_else(|e| e.into_inner()).pop();
                        let Some((item, mut dst)) = next else { break };
                        // A name the destination already holds is Explorer's "Replace or Skip
                        // Files" question; "Do this for all conflicts" answers the rest silently.
                        if std::fs::symlink_metadata(&dst).is_ok() {
                            let file_name = dst
                                .file_name()
                                .map(|n| n.to_string_lossy().into_owned())
                                .unwrap_or_default();
                            let remaining = q.lock().unwrap_or_else(|e| e.into_inner()).len();
                            // `ask_conflict` serializes the question across the job's workers, so
                            // parallel extraction can still ask about one file at a time while the
                            // writes themselves stay concurrent.
                            let decision = crate::fast_io::ask_conflict(
                                &ctrl,
                                &notifier,
                                file_name.clone(),
                                item.uncompressed,
                                dos_to_filetime(item.dos_date, item.dos_time),
                                zip_label.to_string(),
                                &dst,
                                remaining,
                            );
                            match decision {
                                Some(ops::ConflictChoice::Skip) => {
                                    // A skipped item still uses its share of the progress bar.
                                    db.fetch_add(item.uncompressed, Ordering::Relaxed);
                                    df.fetch_add(1, Ordering::Relaxed);
                                    continue;
                                }
                                Some(ops::ConflictChoice::KeepBoth) => {
                                    let Some(parent) = dst.parent().map(|p| p.to_path_buf()) else {
                                        break;
                                    };
                                    dst = crate::fast_io::numbered_copy_dest(
                                        &parent, &file_name, false,
                                    );
                                }
                                Some(ops::ConflictChoice::Replace) => {}
                                // The job was cancelled while the question was open.
                                None => return,
                            }
                        }
                        if let Some(name) = dst.file_name() {
                            *cur_name.lock().unwrap_or_else(|e| e.into_inner()) =
                                name.to_string_lossy().into_owned();
                        }
                        if extract_one_item(&mut zf, &item, &dst, &ctrl, &db).is_err() {
                            if !ctrl.is_cancelled() {
                                err_flag.store(true, Ordering::Relaxed);
                            }
                            return;
                        }
                        df.fetch_add(1, Ordering::Relaxed);
                    }
                });
            }
        });
    }

    finished.store(true, Ordering::Relaxed);
    let _ = reporter.join();

    if had_error.load(Ordering::Relaxed) && !ctrl.is_cancelled() {
        return ExtractOutcome::Fallback;
    }
    ExtractOutcome::Done(done_bytes.load(Ordering::Relaxed))
}

/// Lists an archive's member names with tar.exe, so the fallback path can tell which destination
/// files it is about to overwrite. Read-only, and any failure (no tar, unreadable archive, odd
/// output) simply means no question is asked and the extraction proceeds as it always did.
fn tar_members(zip_path: &Path) -> Option<Vec<String>> {
    use std::io::Read;
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let tar = find_tar_exe();
    if !tar.exists() {
        return None;
    }
    let mut child = std::process::Command::new(&tar)
        .creation_flags(CREATE_NO_WINDOW)
        .arg("-tf")
        .arg(zip_path)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .ok()?;
    // Drain the pipe before waiting: a long listing would otherwise fill it and wedge tar.
    let mut raw = Vec::new();
    if let Some(mut out) = child.stdout.take() {
        let _ = out.read_to_end(&mut raw);
    }
    let status = child.wait().ok()?;
    if !status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&raw).into_owned();
    let names: Vec<String> = text
        .lines()
        .map(|l| l.trim_end_matches('\r').to_string())
        .filter(|l| !l.is_empty())
        .collect();
    if names.is_empty() {
        None
    } else {
        Some(names)
    }
}

/// Explorer asks about files an extraction would overwrite. tar.exe cannot be interrupted per
/// file, so the question is asked once for the archive and the answer is expressed as tar's own
/// `--skip-old-files`. Returns true when existing files must be left alone.
fn tar_skip_existing(
    zip_path: &Path,
    dest_dir: &Path,
    ctrl: &Arc<JobControl>,
    notifier: &Notifier,
) -> bool {
    let Some(members) = tar_members(zip_path) else {
        return false;
    };
    let mut first: Option<String> = None;
    let mut more = 0usize;
    for name in members {
        // Folders merge, exactly as they do in Explorer, so they are not a conflict.
        if name.ends_with('/') {
            continue;
        }
        let Some(rel) = safe_rel_path(&name) else {
            continue;
        };
        let target = dest_dir.join(&rel);
        if std::fs::symlink_metadata(&target).is_ok() {
            if first.is_none() {
                first = Some(rel.to_string_lossy().into_owned());
            } else {
                more += 1;
            }
        }
    }
    let Some(file_name) = first else {
        return false;
    };
    let target = dest_dir.join(&file_name);
    let answer = ctrl.with_conflict_gate(|| {
        if let Some(c) = ctrl.remembered_conflict() {
            return Some(c);
        }
        notifier.send(Msg::JobConflict(crate::ops::JobConflict {
            id: ctrl.id,
            file_name,
            src_size: 0,
            dst_size: std::fs::metadata(&target).map(|m| m.len()).unwrap_or(0),
            // The member's own date and size are inside the archive, which this path does not
            // parse; Explorer's "—" is used rather than inventing a number.
            src_mtime: 0,
            dst_mtime: crate::fast_io::filetime_of(&target),
            dst_folder: dest_dir
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default(),
            src_label: zip_path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default(),
            remaining: more,
            no_keep_both: true,
        }));
        ctrl.wait_conflict()
    });
    match answer {
        Some(ops::ConflictChoice::Replace) => false,
        // Skip (and Cancel, which behaves as skip here) leaves every existing file untouched.
        _ => true,
    }
}

/// Extracts an archive rapidly on a background thread:
/// - `.zip`: parallel pure-Rust `zlib-rs` SIMD decompression across CPU cores
/// - Other archives (`.7z`, `.rar`, `.tar`, `.gz`, ...): native `System32\tar.exe`
///
/// Reports exact byte-accurate progress, speed, ETA, Pause/Resume, and Cancel.
pub fn extract_zip_fast(zip_path: PathBuf, dest_dir: PathBuf, notifier: Notifier) {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    let ctrl = JobControl::new(JobKind::Extract);
    let id = ctrl.id;
    std::thread::spawn(move || {
        let name = zip_path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "archive".into());
        let title = format!("Extracting {name}");
        let is_zip = zip_path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("zip"));

        let mut computed_sizes: Vec<(PathBuf, u64)> = Vec::new();
        let mut extracted_exact = None;
        let mut aborted = false;

        if is_zip {
            match extract_zip_parallel(&zip_path, &dest_dir, &ctrl, &title, &notifier) {
                ExtractOutcome::Done(bytes) => extracted_exact = Some(bytes),
                ExtractOutcome::Fallback => {}
                ExtractOutcome::Aborted => aborted = true,
            }
        }

        if extracted_exact.is_none() && !aborted && !ctrl.is_cancelled() {
            let started = Instant::now();
            let est_total = if is_zip {
                // Sizes come from the archive, so add them saturating: a hostile central
                // directory must not wrap the total into a nonsense progress denominator.
                read_central_dir(&zip_path)
                    .map(|items| {
                        let mut total = 0u64;
                        for i in items.iter().filter(|i| !i.is_dir) {
                            total = total.saturating_add(i.uncompressed);
                        }
                        total
                    })
                    .unwrap_or(0)
            } else {
                std::fs::metadata(&zip_path).map(|m| m.len()).unwrap_or(0)
            };
            notifier.send(Msg::JobProgress(JobProgress {
                id,
                kind: JobKind::Extract,
                title: title.clone(),
                current_file: name.clone(),
                done_files: 0,
                total_files: 0,
                done_bytes: 0,
                total_bytes: est_total,
                speed_bps: 0,
                paused: false,
                indeterminate: est_total == 0,
            }));
            let _ = std::fs::create_dir_all(&dest_dir);
            let tar = find_tar_exe();
            let mut ok = false;
            // Ask before this path overwrites anything: tar.exe cannot prompt per file itself.
            let skip_old = tar_skip_existing(&zip_path, &dest_dir, &ctrl, &notifier);
            if tar.exists() && !ctrl.is_cancelled() {
                let baseline = crate::fs::calc_folder_size(&dest_dir, &ctrl.cancelled);
                // Long option first: it is unambiguous for bsdtar's parser wherever else it lands.
                let mut tar_args: Vec<std::ffi::OsString> = Vec::new();
                if skip_old {
                    // bsdtar's own flag for Explorer's "Skip this file", applied across the run.
                    tar_args.push("--skip-old-files".into());
                }
                tar_args.push("-xf".into());
                tar_args.push(zip_path.clone().into_os_string());
                tar_args.push("-C".into());
                tar_args.push(dest_dir.clone().into_os_string());
                if let Ok(mut child) = std::process::Command::new(&tar)
                    .creation_flags(CREATE_NO_WINDOW)
                    .args(&tar_args)
                    .spawn()
                {
                    let mut last_poll = Instant::now();
                    loop {
                        if ctrl.is_cancelled() {
                            let _ = child.kill();
                            let _ = child.wait();
                            break;
                        }
                        match child.try_wait() {
                            Ok(Some(status)) => {
                                ok = status.success();
                                break;
                            }
                            Ok(None) => {
                                if last_poll.elapsed().as_millis() >= 250 {
                                    last_poll = Instant::now();
                                    let cur =
                                        crate::fs::calc_folder_size(&dest_dir, &ctrl.cancelled)
                                            .saturating_sub(baseline);
                                    let elapsed = started.elapsed().as_secs_f64().max(0.05);
                                    let speed = (cur as f64 / elapsed) as u64;
                                    notifier.send(Msg::JobProgress(JobProgress {
                                        id,
                                        kind: JobKind::Extract,
                                        title: title.clone(),
                                        current_file: name.clone(),
                                        done_files: 0,
                                        total_files: 0,
                                        done_bytes: if est_total > 0 {
                                            cur.min(est_total)
                                        } else {
                                            cur
                                        },
                                        total_bytes: est_total,
                                        speed_bps: speed,
                                        paused: false,
                                        indeterminate: est_total == 0,
                                    }));
                                }
                                std::thread::sleep(Duration::from_millis(75));
                            }
                            Err(_) => break,
                        }
                    }
                }
            }
            if !ok && !ctrl.is_cancelled() && is_zip {
                let _ = std::process::Command::new("powershell.exe")
                    .creation_flags(CREATE_NO_WINDOW)
                    .env("TEX_ZIP", &zip_path)
                    .env("TEX_DEST", &dest_dir)
                    .args([
                        "-NoProfile".to_string(),
                        "-Command".to_string(),
                        format!(
                            "Expand-Archive -LiteralPath $env:TEX_ZIP -DestinationPath $env:TEX_DEST{}",
                            if skip_old { "" } else { " -Force" }
                        ),
                    ])
                    .status();
            }
        }

        // Record the EXACT full folder size on disk right after all writes close so the UI
        // shows the real size immediately (never stale 0 or partial Everything size!).
        let refresh_dir = dest_dir
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| dest_dir.clone());
        if !ctrl.is_cancelled() {
            let cancel_none = AtomicBool::new(false);
            let final_sz = if dest_dir != refresh_dir {
                extracted_exact
                    .unwrap_or_else(|| crate::fs::calc_folder_size(&dest_dir, &cancel_none))
            } else {
                // Extracting "here": recompute any newly created top-level dirs inside refresh_dir.
                let mut sz_sum = 0u64;
                if let Ok(items) = read_central_dir(&zip_path) {
                    let mut top_dirs = HashSet::new();
                    for it in items {
                        if let Some(first) = it.name.split('/').next() {
                            if it.name.contains('/') && !first.is_empty() {
                                top_dirs.insert(dest_dir.join(first));
                            }
                        }
                    }
                    for d in top_dirs {
                        if d.is_dir() {
                            let sz = crate::fs::calc_folder_size(&d, &cancel_none);
                            sz_sum += sz;
                            computed_sizes.push((d, sz));
                        }
                    }
                }
                sz_sum
            };
            if dest_dir != refresh_dir {
                // If the archive had a single top-level folder inside dest_dir, cache it too!
                if let Ok(rd) = std::fs::read_dir(&dest_dir) {
                    for ent in rd.flatten() {
                        let p = ent.path();
                        if p.is_dir() {
                            let sz = crate::fs::calc_folder_size(&p, &cancel_none);
                            computed_sizes.push((p, sz));
                        }
                    }
                }
                computed_sizes.push((dest_dir.clone(), final_sz));
            }
        }

        ops::unregister(id);
        notifier.send(Msg::JobDone {
            id,
            folders: vec![dest_dir, refresh_dir],
            computed_sizes,
        });
    });
}

/// Extracts a single file from a ZIP into `%TEMP%\TExplorerZip` using `zlib-rs` (<1 ms),
/// falling back to `tar.exe` if needed.
pub fn extract_single_to_temp(zip_path: &Path, inner: &str) -> Option<PathBuf> {
    let norm = inner.replace('\\', "/");
    let out_dir = std::env::temp_dir().join("TExplorerZip").join(format!(
        "{:016x}",
        crate::platform::fnv1a64(zip_path.to_string_lossy().as_bytes())
    ));
    let rel = safe_rel_path(&norm)?;
    let extracted = out_dir.join(&rel);
    if let Some(p) = extracted.parent() {
        let _ = std::fs::create_dir_all(p);
    }

    if let Ok(items) = read_central_dir(zip_path) {
        if let Some(it) = items.into_iter().find(|i| i.name == norm) {
            if (it.flags & 1) == 0 && matches!(it.method, 0 | 8) {
                let dummy = JobControl::new(JobKind::Extract);
                let did = dummy.id;
                let done = AtomicU64::new(0);
                let ok = File::open(zip_path)
                    .ok()
                    .and_then(|mut zf| {
                        extract_one_item(&mut zf, &it, &extracted, &dummy, &done).ok()
                    })
                    .is_some();
                ops::unregister(did);
                if ok && extracted.exists() {
                    return Some(extracted);
                }
            }
        }
    }

    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let tar = find_tar_exe();
    if tar.exists() {
        let _ = std::process::Command::new(&tar)
            .creation_flags(CREATE_NO_WINDOW)
            .args(["-xf"])
            .arg(zip_path)
            .args(["-C"])
            .arg(&out_dir)
            .arg("--")
            .arg(&norm)
            .status();
    }
    extracted.exists().then_some(extracted)
}

/// Compresses `paths` into a `.zip` archive using Windows' built-in C `tar.exe -a -c -f`
/// with live progress popup and Cancel support.
pub fn compress_to_zip(paths: Vec<PathBuf>, dest_zip: PathBuf, notifier: Notifier) {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    let ctrl = JobControl::new(JobKind::Compress);
    let id = ctrl.id;
    std::thread::spawn(move || {
        let Some(parent) = paths
            .first()
            .and_then(|p| p.parent())
            .map(Path::to_path_buf)
        else {
            ops::unregister(id);
            return;
        };
        let zip_name = dest_zip
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "Archive.zip".into());
        let title = format!("Compressing to {zip_name}");
        let started = Instant::now();
        notifier.send(Msg::JobProgress(JobProgress {
            id,
            kind: JobKind::Compress,
            title: title.clone(),
            current_file: zip_name.clone(),
            done_files: 0,
            total_files: paths.len(),
            done_bytes: 0,
            total_bytes: 0,
            speed_bps: 0,
            paused: false,
            indeterminate: true,
        }));
        let tar = find_tar_exe();
        if tar.exists() {
            let mut cmd = std::process::Command::new(&tar);
            cmd.creation_flags(CREATE_NO_WINDOW)
                .current_dir(&parent)
                .args(["-a", "-c", "-f"])
                .arg(&dest_zip);
            for p in &paths {
                if let Some(name) = p.file_name() {
                    cmd.arg(name);
                }
            }
            if let Ok(mut child) = cmd.spawn() {
                loop {
                    if ctrl.is_cancelled() {
                        let _ = child.kill();
                        let _ = child.wait();
                        let _ = std::fs::remove_file(&dest_zip);
                        break;
                    }
                    match child.try_wait() {
                        Ok(Some(_)) => break,
                        Ok(None) => {
                            let cur = std::fs::metadata(&dest_zip).map(|m| m.len()).unwrap_or(0);
                            let elapsed = started.elapsed().as_secs_f64().max(0.05);
                            let speed = (cur as f64 / elapsed) as u64;
                            notifier.send(Msg::JobProgress(JobProgress {
                                id,
                                kind: JobKind::Compress,
                                title: title.clone(),
                                current_file: zip_name.clone(),
                                done_files: 0,
                                total_files: paths.len(),
                                done_bytes: cur,
                                total_bytes: 0,
                                speed_bps: speed,
                                paused: false,
                                indeterminate: true,
                            }));
                            std::thread::sleep(Duration::from_millis(90));
                        }
                        Err(_) => break,
                    }
                }
            }
        }
        let refresh_dir = dest_zip.parent().map(Path::to_path_buf).unwrap_or(parent);
        ops::unregister(id);
        notifier.send(Msg::JobDone {
            id,
            folders: vec![refresh_dir],
            computed_sizes: Vec::new(),
        });
    });
}

// =================================================================================================
// Lossless atomic in-place ZIP editor (New, Cut, Copy, Paste, Rename, Delete)
// =================================================================================================

#[derive(Clone, Debug)]
struct RawCdEntry {
    name: String,
    version_made: u16,
    version_need: u16,
    flags: u16,
    method: u16,
    dos_time: u16,
    dos_date: u16,
    crc32: u32,
    compressed: u64,
    uncompressed: u64,
    internal_attr: u16,
    external_attr: u32,
    local_header_off: u64,
}

fn read_raw_cd(zip_path: &Path) -> Result<Vec<RawCdEntry>, String> {
    let mut f = File::open(zip_path).map_err(|e| e.to_string())?;
    let file_len = f.metadata().map_err(|e| e.to_string())?.len();
    if file_len < 22 {
        return Err("Not a valid ZIP archive.".into());
    }
    let tail_len = file_len.min(65536 + 22) as usize;
    let tail_start = file_len - tail_len as u64;
    f.seek(SeekFrom::Start(tail_start))
        .map_err(|e| e.to_string())?;
    let mut tail = vec![0u8; tail_len];
    f.read_exact(&mut tail).map_err(|e| e.to_string())?;

    let mut eocd_off = None;
    for i in (0..=tail.len().saturating_sub(22)).rev() {
        if read_u32_le(&tail, i) == Some(SIG_EOCD) {
            eocd_off = Some(i);
            break;
        }
    }
    let eocd = eocd_off.ok_or_else(|| "ZIP EOCD not found.".to_string())?;
    let mut total_entries = read_u16_le(&tail, eocd + 10).unwrap_or(0) as u64;
    let mut cd_size = read_u32_le(&tail, eocd + 12).unwrap_or(0) as u64;
    let mut cd_offset = read_u32_le(&tail, eocd + 16).unwrap_or(0) as u64;

    if (cd_offset == 0xFFFF_FFFF || cd_size == 0xFFFF_FFFF || total_entries == 0xFFFF) && eocd >= 20
    {
        let loc = eocd - 20;
        if read_u32_le(&tail, loc) == Some(0x0706_4b50) {
            if let Some(eocd64_pos) = read_u64_le(&tail, loc + 8) {
                if eocd64_pos
                    .checked_add(56)
                    .is_some_and(|end| end <= file_len)
                {
                    let mut hdr = [0u8; 56];
                    if f.seek(SeekFrom::Start(eocd64_pos)).is_ok()
                        && f.read_exact(&mut hdr).is_ok()
                        && read_u32_le(&hdr, 0) == Some(0x0606_4b50)
                    {
                        total_entries = read_u64_le(&hdr, 32).unwrap_or(total_entries);
                        cd_size = read_u64_le(&hdr, 40).unwrap_or(cd_size);
                        cd_offset = read_u64_le(&hdr, 48).unwrap_or(cd_offset);
                    }
                }
            }
        }
    }
    if cd_offset >= file_len || cd_size > 128 * 1024 * 1024 {
        return Err("ZIP central directory out of bounds.".into());
    }
    let read_size = cd_size.min(file_len - cd_offset) as usize;
    f.seek(SeekFrom::Start(cd_offset))
        .map_err(|e| e.to_string())?;
    let mut cd = vec![0u8; read_size];
    f.read_exact(&mut cd).map_err(|e| e.to_string())?;

    let mut out = Vec::with_capacity(total_entries.min(100_000) as usize);
    let mut off = 0usize;
    while off.checked_add(46).is_some_and(|end| end <= cd.len()) {
        if read_u32_le(&cd, off) != Some(SIG_CDH) {
            break;
        }
        let version_made = read_u16_le(&cd, off + 4).unwrap_or(20);
        let version_need = read_u16_le(&cd, off + 6).unwrap_or(20);
        let flags = read_u16_le(&cd, off + 8).unwrap_or(0);
        let method = read_u16_le(&cd, off + 10).unwrap_or(0);
        let dos_time = read_u16_le(&cd, off + 12).unwrap_or(0);
        let dos_date = read_u16_le(&cd, off + 14).unwrap_or(0);
        let crc32 = read_u32_le(&cd, off + 16).unwrap_or(0);
        let mut comp = read_u32_le(&cd, off + 20).unwrap_or(0) as u64;
        let mut uncomp = read_u32_le(&cd, off + 24).unwrap_or(0) as u64;
        let name_len = read_u16_le(&cd, off + 28).unwrap_or(0) as usize;
        let extra_len = read_u16_le(&cd, off + 30).unwrap_or(0) as usize;
        let comment_len = read_u16_le(&cd, off + 32).unwrap_or(0) as usize;
        let internal_attr = read_u16_le(&cd, off + 36).unwrap_or(0);
        let external_attr = read_u32_le(&cd, off + 38).unwrap_or(0);
        let mut local_off = read_u32_le(&cd, off + 42).unwrap_or(0) as u64;
        let name_start = off + 46;
        let Some(name_end) = name_start.checked_add(name_len) else {
            break;
        };
        if name_end > cd.len() {
            break;
        }
        let name = String::from_utf8_lossy(&cd[name_start..name_end]).replace('\\', "/");
        if (uncomp == 0xFFFF_FFFF || comp == 0xFFFF_FFFF || local_off == 0xFFFF_FFFF)
            && extra_len >= 4
        {
            let mut ex = name_end;
            let ex_end = name_end.saturating_add(extra_len).min(cd.len());
            while ex.checked_add(4).is_some_and(|end| end <= ex_end) {
                let tag = read_u16_le(&cd, ex).unwrap_or(0);
                let sz = read_u16_le(&cd, ex + 2).unwrap_or(0) as usize;
                if tag == 0x0001 {
                    let mut p = ex + 4;
                    let limit = p.saturating_add(sz).min(ex_end);
                    if uncomp == 0xFFFF_FFFF && p + 8 <= limit {
                        uncomp = read_u64_le(&cd, p).unwrap_or(uncomp);
                        p += 8;
                    }
                    if comp == 0xFFFF_FFFF && p + 8 <= limit {
                        comp = read_u64_le(&cd, p).unwrap_or(comp);
                        p += 8;
                    }
                    if local_off == 0xFFFF_FFFF && p + 8 <= limit {
                        local_off = read_u64_le(&cd, p).unwrap_or(local_off);
                    }
                    break;
                }
                let Some(next_ex) = ex.checked_add(4).and_then(|v| v.checked_add(sz)) else {
                    break;
                };
                ex = next_ex;
            }
        }
        out.push(RawCdEntry {
            name,
            version_made,
            version_need,
            flags,
            method,
            dos_time,
            dos_date,
            crc32,
            compressed: comp,
            uncompressed: uncomp,
            internal_attr,
            external_attr,
            local_header_off: local_off,
        });
        let Some(next_off) = name_end
            .checked_add(extra_len)
            .and_then(|v| v.checked_add(comment_len))
        else {
            break;
        };
        off = next_off;
    }
    Ok(out)
}

fn now_dos_datetime() -> (u16, u16) {
    unsafe {
        use windows::Win32::Foundation::SYSTEMTIME;
        use windows::Win32::System::SystemInformation::GetLocalTime;
        let st: SYSTEMTIME = GetLocalTime();
        let year = st.wYear.saturating_sub(1980).min(127);
        let date = (year << 9) | ((st.wMonth.clamp(1, 12)) << 5) | st.wDay.clamp(1, 31);
        let time =
            ((st.wHour.min(23)) << 11) | ((st.wMinute.min(59)) << 5) | (st.wSecond.min(59) / 2);
        (date, time)
    }
}

fn write_lfh_and_name<W: Write>(
    w: &mut W,
    e: &RawCdEntry,
    name_bytes: &[u8],
) -> std::io::Result<usize> {
    if name_bytes.len() > u16::MAX as usize {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "zip entry name too long",
        ));
    }
    let need64 = e.compressed >= 0xFFFF_FFFF || e.uncompressed >= 0xFFFF_FFFF;
    let extra_len = if need64 { 20u16 } else { 0u16 };
    let v_need = if need64 {
        e.version_need.max(45)
    } else {
        e.version_need.max(20)
    };
    let mut hdr = Vec::with_capacity(30 + name_bytes.len() + extra_len as usize);
    hdr.extend_from_slice(&SIG_LFH.to_le_bytes());
    hdr.extend_from_slice(&v_need.to_le_bytes());
    // Clear data descriptor flag (bit 3) since we always write exact sizes in LFH, set UTF-8 (bit 11).
    let flags = (e.flags & !(1 << 3)) | (1 << 11);
    hdr.extend_from_slice(&flags.to_le_bytes());
    hdr.extend_from_slice(&e.method.to_le_bytes());
    hdr.extend_from_slice(&e.dos_time.to_le_bytes());
    hdr.extend_from_slice(&e.dos_date.to_le_bytes());
    hdr.extend_from_slice(&e.crc32.to_le_bytes());
    hdr.extend_from_slice(
        &(if need64 {
            0xFFFF_FFFF
        } else {
            e.compressed as u32
        })
        .to_le_bytes(),
    );
    hdr.extend_from_slice(
        &(if need64 {
            0xFFFF_FFFF
        } else {
            e.uncompressed as u32
        })
        .to_le_bytes(),
    );
    hdr.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
    hdr.extend_from_slice(&extra_len.to_le_bytes());
    hdr.extend_from_slice(name_bytes);
    if need64 {
        hdr.extend_from_slice(&0x0001u16.to_le_bytes());
        hdr.extend_from_slice(&16u16.to_le_bytes());
        hdr.extend_from_slice(&e.uncompressed.to_le_bytes());
        hdr.extend_from_slice(&e.compressed.to_le_bytes());
    }
    w.write_all(&hdr)?;
    Ok(hdr.len())
}

fn finalize_cd_and_eocd<W: Write>(
    w: &mut W,
    entries: &[RawCdEntry],
    mut offset: u64,
) -> std::io::Result<()> {
    let cd_start = offset;
    for e in entries {
        let nb = e.name.as_bytes();
        let mut extra = Vec::new();
        let need_u = e.uncompressed >= 0xFFFF_FFFF;
        let need_c = e.compressed >= 0xFFFF_FFFF;
        let need_o = e.local_header_off >= 0xFFFF_FFFF;
        if need_u || need_c || need_o {
            let mut z64 = Vec::new();
            if need_u {
                z64.extend_from_slice(&e.uncompressed.to_le_bytes());
            }
            if need_c {
                z64.extend_from_slice(&e.compressed.to_le_bytes());
            }
            if need_o {
                z64.extend_from_slice(&e.local_header_off.to_le_bytes());
            }
            extra.extend_from_slice(&0x0001u16.to_le_bytes());
            extra.extend_from_slice(&(z64.len() as u16).to_le_bytes());
            extra.extend_from_slice(&z64);
        }
        let v_need = if !extra.is_empty() {
            e.version_need.max(45)
        } else {
            e.version_need.max(20)
        };
        let flags = (e.flags & !(1 << 3)) | (1 << 11);
        let mut cdh = Vec::with_capacity(46 + nb.len() + extra.len());
        cdh.extend_from_slice(&SIG_CDH.to_le_bytes());
        cdh.extend_from_slice(&e.version_made.to_le_bytes());
        cdh.extend_from_slice(&v_need.to_le_bytes());
        cdh.extend_from_slice(&flags.to_le_bytes());
        cdh.extend_from_slice(&e.method.to_le_bytes());
        cdh.extend_from_slice(&e.dos_time.to_le_bytes());
        cdh.extend_from_slice(&e.dos_date.to_le_bytes());
        cdh.extend_from_slice(&e.crc32.to_le_bytes());
        cdh.extend_from_slice(
            &(if need_c {
                0xFFFF_FFFF
            } else {
                e.compressed as u32
            })
            .to_le_bytes(),
        );
        cdh.extend_from_slice(
            &(if need_u {
                0xFFFF_FFFF
            } else {
                e.uncompressed as u32
            })
            .to_le_bytes(),
        );
        cdh.extend_from_slice(&(nb.len() as u16).to_le_bytes());
        cdh.extend_from_slice(&(extra.len() as u16).to_le_bytes());
        cdh.extend_from_slice(&0u16.to_le_bytes()); // comment len
        cdh.extend_from_slice(&0u16.to_le_bytes()); // disk start
        cdh.extend_from_slice(&e.internal_attr.to_le_bytes());
        cdh.extend_from_slice(&e.external_attr.to_le_bytes());
        cdh.extend_from_slice(
            &(if need_o {
                0xFFFF_FFFF
            } else {
                e.local_header_off as u32
            })
            .to_le_bytes(),
        );
        cdh.extend_from_slice(nb);
        cdh.extend_from_slice(&extra);
        w.write_all(&cdh)?;
        offset += cdh.len() as u64;
    }
    let cd_size = offset - cd_start;
    let count = entries.len() as u64;
    let need_z64_eocd = count >= 0xFFFF || cd_size >= 0xFFFF_FFFF || cd_start >= 0xFFFF_FFFF;
    if need_z64_eocd {
        let eocd64_off = offset;
        let mut z64 = Vec::with_capacity(56);
        z64.extend_from_slice(&0x0606_4b50u32.to_le_bytes());
        z64.extend_from_slice(&44u64.to_le_bytes());
        z64.extend_from_slice(&45u16.to_le_bytes());
        z64.extend_from_slice(&45u16.to_le_bytes());
        z64.extend_from_slice(&0u32.to_le_bytes());
        z64.extend_from_slice(&0u32.to_le_bytes());
        z64.extend_from_slice(&count.to_le_bytes());
        z64.extend_from_slice(&count.to_le_bytes());
        z64.extend_from_slice(&cd_size.to_le_bytes());
        z64.extend_from_slice(&cd_start.to_le_bytes());
        w.write_all(&z64)?;
        let mut loc = Vec::with_capacity(20);
        loc.extend_from_slice(&0x0706_4b50u32.to_le_bytes());
        loc.extend_from_slice(&0u32.to_le_bytes());
        loc.extend_from_slice(&eocd64_off.to_le_bytes());
        loc.extend_from_slice(&1u32.to_le_bytes());
        w.write_all(&loc)?;
    }
    let mut eocd = Vec::with_capacity(22);
    eocd.extend_from_slice(&SIG_EOCD.to_le_bytes());
    eocd.extend_from_slice(&0u16.to_le_bytes());
    eocd.extend_from_slice(&0u16.to_le_bytes());
    eocd.extend_from_slice(&(count.min(0xFFFF) as u16).to_le_bytes());
    eocd.extend_from_slice(&(count.min(0xFFFF) as u16).to_le_bytes());
    eocd.extend_from_slice(&(cd_size.min(0xFFFF_FFFF) as u32).to_le_bytes());
    eocd.extend_from_slice(&(cd_start.min(0xFFFF_FFFF) as u32).to_le_bytes());
    eocd.extend_from_slice(&0u16.to_le_bytes());
    w.write_all(&eocd)?;
    Ok(())
}

fn replace_zip_atomic(tmp: &Path, zip_path: &Path) -> std::io::Result<()> {
    let backup = zip_path.with_extension("zip.bak_tmp");
    let _ = std::fs::remove_file(&backup);
    if std::fs::rename(tmp, zip_path).is_ok() {
        return Ok(());
    }
    // Windows fallback when destination exists: move original to backup, swap tmp in, drop backup.
    std::fs::rename(zip_path, &backup)?;
    match std::fs::rename(tmp, zip_path) {
        Ok(()) => {
            let _ = std::fs::remove_file(&backup);
            Ok(())
        }
        Err(e) => {
            let _ = std::fs::rename(&backup, zip_path);
            Err(e)
        }
    }
}

fn norm_zip_prefix(prefix: &str) -> String {
    let s = prefix.replace('\\', "/");
    let s = s.trim_matches('/');
    if s.is_empty() {
        String::new()
    } else {
        format!("{s}/")
    }
}

/// Core atomic ZIP rewriter: copies untouched entries raw (zero recompression) and invokes
/// `add_extra` to stream any new entries (folders, text files, pasted disk files/dirs).
fn rewrite_zip<F>(
    zip_path: &Path,
    mut transform: impl FnMut(&RawCdEntry) -> Option<String>,
    add_extra: F,
) -> Result<(), String>
where
    F: FnOnce(&mut BufWriter<File>, &mut u64, &mut Vec<RawCdEntry>) -> Result<(), String>,
{
    let orig_entries = read_raw_cd(zip_path)?;
    let mut src = File::open(zip_path).map_err(|e| e.to_string())?;
    let file_len = src.metadata().map_err(|e| e.to_string())?.len();
    let tmp_path = zip_path.with_extension("zip.tmp_edit");
    let out_file = File::create(&tmp_path).map_err(|e| e.to_string())?;
    let mut writer = BufWriter::with_capacity(BUF_SIZE, out_file);

    let mut out_entries = Vec::with_capacity(orig_entries.len());
    let mut offset = 0u64;
    let mut buf = vec![0u8; CHUNK_SIZE];

    let res = (|| -> Result<(), String> {
        for orig in orig_entries {
            let Some(new_name) = transform(&orig) else {
                continue;
            };
            src.seek(SeekFrom::Start(orig.local_header_off))
                .map_err(|e| e.to_string())?;
            let mut lfh = [0u8; 30];
            src.read_exact(&mut lfh).map_err(|e| e.to_string())?;
            // A central-directory entry whose local header is missing cannot be copied faithfully.
            // Skipping it would silently delete the file from the rewritten archive, so abort the
            // whole rewrite instead and leave the original untouched.
            if read_u32_le(&lfh, 0) != Some(SIG_LFH) {
                return Err(format!(
                    "ZIP entry {:?} has no valid local header; the archive is damaged.",
                    orig.name
                ));
            }
            let name_len = read_u16_le(&lfh, 26).unwrap_or(0) as u64;
            let extra_len = read_u16_le(&lfh, 28).unwrap_or(0) as u64;
            let Some(data_start) = orig
                .local_header_off
                .checked_add(30)
                .and_then(|v| v.checked_add(name_len))
                .and_then(|v| v.checked_add(extra_len))
            else {
                return Err(format!(
                    "ZIP entry {:?} has an out-of-range local header; the archive is damaged.",
                    orig.name
                ));
            };

            let mut updated = orig;
            updated.name = new_name;
            updated.local_header_off = offset;
            let written_hdr = write_lfh_and_name(&mut writer, &updated, updated.name.as_bytes())
                .map_err(|e| e.to_string())?;
            offset += written_hdr as u64;

            // A payload that runs past the end of the file cannot be copied no matter how the
            // reads behave; catch it before writing anything for the entry.
            let Some(data_end) = data_start.checked_add(updated.compressed) else {
                return Err(format!(
                    "ZIP entry {:?} declares an impossible payload size; the archive is damaged.",
                    updated.name
                ));
            };
            if data_end > file_len {
                return Err(format!(
                    "ZIP entry {:?} is truncated: its {} stored bytes run past the end of the \
                     file.",
                    updated.name, updated.compressed
                ));
            }
            src.seek(SeekFrom::Start(data_start))
                .map_err(|e| e.to_string())?;
            let mut remaining = updated.compressed;
            while remaining > 0 {
                let want = (remaining.min(buf.len() as u64) as usize).max(1);
                let n = src.read(&mut buf[..want]).map_err(|e| e.to_string())?;
                if n == 0 {
                    break;
                }
                writer.write_all(&buf[..n]).map_err(|e| e.to_string())?;
                remaining -= n as u64;
                offset += n as u64;
            }
            // The archive ends before the payload the central directory promises. Writing the
            // short copy anyway would emit a truncated entry, sync it, and then rename it over
            // the user's real archive — so fail and keep the original file intact.
            if remaining != 0 {
                return Err(format!(
                    "ZIP entry {:?} is truncated: {} of {} stored bytes are missing.",
                    updated.name, remaining, updated.compressed
                ));
            }
            out_entries.push(updated);
        }
        add_extra(&mut writer, &mut offset, &mut out_entries)?;
        finalize_cd_and_eocd(&mut writer, &out_entries, offset).map_err(|e| e.to_string())?;
        writer.flush().map_err(|e| e.to_string())?;
        writer.get_ref().sync_all().map_err(|e| e.to_string())?;
        Ok(())
    })();

    drop(writer);
    drop(src);
    if let Err(e) = res {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(e);
    }
    replace_zip_atomic(&tmp_path, zip_path).map_err(|e| {
        let _ = std::fs::remove_file(&tmp_path);
        e.to_string()
    })
}

fn write_empty_entry(
    writer: &mut BufWriter<File>,
    offset: &mut u64,
    out_entries: &mut Vec<RawCdEntry>,
    name: String,
    is_dir: bool,
) -> Result<(), String> {
    let (dos_date, dos_time) = now_dos_datetime();
    let e = RawCdEntry {
        name,
        version_made: 20,
        version_need: 20,
        flags: 1 << 11,
        method: 0,
        dos_time,
        dos_date,
        crc32: 0,
        compressed: 0,
        uncompressed: 0,
        internal_attr: 0,
        external_attr: if is_dir { 0x10 } else { 0x20 },
        local_header_off: *offset,
    };
    let n = write_lfh_and_name(writer, &e, e.name.as_bytes()).map_err(|er| er.to_string())?;
    *offset += n as u64;
    out_entries.push(e);
    Ok(())
}

fn write_file_entry(
    writer: &mut BufWriter<File>,
    offset: &mut u64,
    out_entries: &mut Vec<RawCdEntry>,
    entry_name: String,
    disk_path: &Path,
) -> Result<u64, String> {
    use flate2::write::DeflateEncoder;
    use flate2::{Compression, Crc};
    let mut f = File::open(disk_path).map_err(|e| e.to_string())?;
    let mut raw = Vec::new();
    let mut crc = Crc::new();
    let mut chunk = [0u8; 64 * 1024];
    let mut compressed = Vec::new();
    let mut enc = DeflateEncoder::new(&mut compressed, Compression::fast());
    let mut uncomp = 0u64;
    loop {
        let n = f.read(&mut chunk).map_err(|e| e.to_string())?;
        if n == 0 {
            break;
        }
        crc.update(&chunk[..n]);
        uncomp += n as u64;
        enc.write_all(&chunk[..n]).map_err(|e| e.to_string())?;
        if uncomp <= 64 * 1024 {
            raw.extend_from_slice(&chunk[..n]);
        }
    }
    enc.finish().map_err(|e| e.to_string())?;
    // `raw` is capped at 64 KB: only a complete copy of the file may be stored uncompressed.
    // A partial buffer here would write a truncated payload under the full CRC and size.
    let raw_complete = raw.len() as u64 == uncomp;
    let (method, payload): (u16, &[u8]) =
        if raw_complete && !raw.is_empty() && raw.len() <= compressed.len() {
            (0, &raw)
        } else {
            (8, &compressed)
        };
    let (dos_date, dos_time) = now_dos_datetime();
    let e = RawCdEntry {
        name: entry_name,
        version_made: 20,
        version_need: 20,
        flags: 1 << 11,
        method,
        dos_time,
        dos_date,
        crc32: crc.sum(),
        compressed: payload.len() as u64,
        uncompressed: uncomp,
        internal_attr: 0,
        external_attr: 0x20,
        local_header_off: *offset,
    };
    let n = write_lfh_and_name(writer, &e, e.name.as_bytes()).map_err(|er| er.to_string())?;
    writer.write_all(payload).map_err(|er| er.to_string())?;
    *offset += n as u64 + payload.len() as u64;
    out_entries.push(e);
    Ok(uncomp)
}

/// Collects what to add to a ZIP from `src`, recursively. Like rustyfiles, every link and junction
/// (file or folder) is left out and never followed: a folder link can point back up the tree, and
/// a file link would duplicate its target's bytes.
fn collect_disk_items_for_zip(
    src: &Path,
    zip_base: &str,
    out: &mut Vec<(String, Option<PathBuf>)>,
) {
    use std::os::windows::fs::MetadataExt;
    use windows::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
    let Ok(meta) = std::fs::symlink_metadata(src) else {
        return;
    };
    if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0 {
        return;
    }
    if meta.is_dir() {
        let dir_name = if zip_base.ends_with('/') {
            zip_base.to_string()
        } else {
            format!("{zip_base}/")
        };
        out.push((dir_name.clone(), None));
        if let Ok(rd) = std::fs::read_dir(src) {
            for ent in rd.flatten() {
                let p = ent.path();
                let child_name = format!("{dir_name}{}", ent.file_name().to_string_lossy());
                collect_disk_items_for_zip(&p, &child_name, out);
            }
        }
    } else if meta.is_file() {
        out.push((zip_base.to_string(), Some(src.to_path_buf())));
    }
}

#[cfg(all(test, windows))]
mod collect_tests {
    use super::*;

    #[test]
    fn links_and_junctions_are_skipped_not_followed() {
        let root = std::env::temp_dir().join(format!("tx-zipcollect-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let src = root.join("src");
        let outside = root.join("outside");
        std::fs::create_dir_all(src.join("real")).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(src.join("real").join("a.txt"), b"a").unwrap();
        std::fs::write(outside.join("big.bin"), b"big").unwrap();
        // A junction back up the tree: following it would never end.
        let made = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(src.join("loop"))
            .arg(&src)
            .status()
            .expect("cmd must run");
        assert!(
            made.success(),
            "mklink /J must succeed so the test means something"
        );
        let mut out = Vec::new();
        collect_disk_items_for_zip(&src, "src", &mut out);
        assert!(out
            .iter()
            .any(|(n, p)| n == "src/real/a.txt" && p.is_some()));
        assert!(!out.iter().any(|(n, _)| n.starts_with("src/loop")));
        let _ = std::fs::remove_dir_all(&root);
    }
}

/// Deletes files or folder subtrees inside a ZIP archive atomically (background thread).
pub fn zip_delete(zip_path: PathBuf, targets: Vec<String>, notifier: Notifier) {
    let ctrl = JobControl::new(JobKind::Move);
    let id = ctrl.id;
    std::thread::spawn(move || {
        let norm_targets: Vec<String> = targets
            .into_iter()
            .map(|t| t.replace('\\', "/").trim_matches('/').to_lowercase())
            .filter(|t| !t.is_empty())
            .collect();
        let name = zip_path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "archive.zip".into());
        notifier.send(Msg::JobProgress(JobProgress {
            id,
            kind: JobKind::Move,
            title: format!("Updating {name}"),
            current_file: "Removing selected items...".into(),
            done_files: 0,
            total_files: norm_targets.len(),
            done_bytes: 0,
            total_bytes: 0,
            speed_bps: 0,
            paused: false,
            indeterminate: true,
        }));
        if let Err(e) = rewrite_zip(
            &zip_path,
            |e| {
                let el = e.name.trim_end_matches('/').to_lowercase();
                let drop = norm_targets
                    .iter()
                    .any(|t| el == *t || el.starts_with(&format!("{t}/")));
                if drop {
                    None
                } else {
                    Some(e.name.clone())
                }
            },
            |_, _, _| Ok(()),
        ) {
            ops::unregister(id);
            notifier.send(Msg::ZipError {
                zip: zip_path.clone(),
                error: e,
            });
            notifier.send(Msg::JobDone {
                id,
                folders: Vec::new(),
                computed_sizes: Vec::new(),
            });
            return;
        }
        let parent = zip_path
            .parent()
            .map(Path::to_path_buf)
            .into_iter()
            .collect();
        ops::unregister(id);
        notifier.send(Msg::ZipChanged(zip_path));
        notifier.send(Msg::JobDone {
            id,
            folders: parent,
            computed_sizes: Vec::new(),
        });
    });
}

/// Renames a file or folder subtree inside a ZIP archive atomically (zero recompression).
pub fn zip_rename(
    zip_path: PathBuf,
    old_inner: String,
    new_name: String,
    is_dir: bool,
    replace: bool,
    notifier: Notifier,
) {
    if !is_safe_segment(&new_name) {
        return;
    }
    std::thread::spawn(move || {
        let old_clean = old_inner.replace('\\', "/").trim_matches('/').to_string();
        let parent_prefix = old_clean
            .rfind('/')
            .map(|i| format!("{}/", &old_clean[..i]))
            .unwrap_or_default();
        let new_clean = format!("{parent_prefix}{new_name}");
        let old_dir_prefix = format!("{old_clean}/");
        // A rename must not silently take over a name another item in the archive already holds.
        // Folders merge (no conflict); a file over a file is the one case the user confirms.
        let victims: Vec<String> = match read_raw_cd(&zip_path) {
            Ok(list) => list
                .iter()
                .filter(|e| {
                    let n = e.name.trim_end_matches('/');
                    !n.eq_ignore_ascii_case(&old_clean) && n.eq_ignore_ascii_case(&new_clean)
                })
                .map(|e| e.name.clone())
                .collect(),
            Err(_) => Vec::new(),
        };
        let victim_is_dir = victims.first().is_some_and(|n| n.ends_with('/'));
        // Folder onto folder merges, file onto file needs the user's answer, and a file and a
        // folder can never trade places.
        let drop_victim = if victims.is_empty() {
            false
        } else if is_dir == victim_is_dir {
            if !is_dir && !replace {
                notifier.send(Msg::ZipError {
                    zip: zip_path,
                    error: format!(
                        "An item named \"{new_name}\" already exists in this location. Rename failed."
                    ),
                });
                return;
            }
            true
        } else {
            notifier.send(Msg::ZipError {
                zip: zip_path,
                error: format!(
                    "There is already {} with the same name as the {} name you specified.",
                    if victim_is_dir { "a folder" } else { "a file" },
                    if is_dir { "folder" } else { "file" },
                ),
            });
            return;
        };
        if let Err(e) = rewrite_zip(
            &zip_path,
            |e| {
                let cur = e.name.as_str();
                if is_dir {
                    if cur.trim_end_matches('/').eq_ignore_ascii_case(&old_clean) {
                        Some(format!("{new_clean}/"))
                    } else if cur
                        .get(..old_dir_prefix.len())
                        .is_some_and(|p| p.eq_ignore_ascii_case(&old_dir_prefix))
                    {
                        Some(format!("{new_clean}/{}", &cur[old_dir_prefix.len()..]))
                    } else if drop_victim && cur.eq_ignore_ascii_case(&format!("{new_clean}/")) {
                        // Merging into a folder that already exists: one marker is enough.
                        None
                    } else {
                        Some(e.name.clone())
                    }
                } else if cur.eq_ignore_ascii_case(&old_clean) {
                    Some(new_clean.clone())
                } else if drop_victim && cur.eq_ignore_ascii_case(&new_clean) {
                    // The user agreed to replace it: the old entry leaves the archive.
                    None
                } else {
                    Some(e.name.clone())
                }
            },
            |_, _, _| Ok(()),
        ) {
            notifier.send(Msg::ZipError {
                zip: zip_path,
                error: e,
            });
            return;
        }
        notifier.send(Msg::ZipChanged(zip_path));
    });
}

/// Adds/replaces disk files and folders directly into `prefix` inside a ZIP archive.
pub fn zip_add_paths(zip_path: PathBuf, prefix: String, srcs: Vec<PathBuf>, notifier: Notifier) {
    let ctrl = JobControl::new(JobKind::Copy);
    let id = ctrl.id;
    std::thread::spawn(move || {
        let norm_prefix = norm_zip_prefix(&prefix);
        let mut to_add: Vec<(String, Option<PathBuf>)> = Vec::new();
        for s in &srcs {
            if let Some(name) = s.file_name().map(|n| n.to_string_lossy().into_owned()) {
                let base = format!("{norm_prefix}{name}");
                collect_disk_items_for_zip(s, &base, &mut to_add);
            }
        }
        let replace_set: HashSet<String> = to_add
            .iter()
            .map(|(n, _)| n.trim_end_matches('/').to_lowercase())
            .collect();
        let total = to_add.len();
        let zname = zip_path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "archive.zip".into());
        let mut done_bytes = 0u64;
        let rewrite = rewrite_zip(
            &zip_path,
            |e| {
                let el = e.name.trim_end_matches('/').to_lowercase();
                if replace_set.contains(&el) {
                    None
                } else {
                    Some(e.name.clone())
                }
            },
            |writer, offset, out_entries| {
                for (idx, (entry_name, disk)) in to_add.into_iter().enumerate() {
                    if ctrl.is_cancelled() {
                        return Err("cancelled".into());
                    }
                    notifier.send(Msg::JobProgress(JobProgress {
                        id,
                        kind: JobKind::Copy,
                        title: format!("Adding to {zname}"),
                        current_file: entry_name.clone(),
                        done_files: idx,
                        total_files: total,
                        done_bytes,
                        total_bytes: 0,
                        speed_bps: 0,
                        paused: false,
                        indeterminate: true,
                    }));
                    if let Some(p) = disk {
                        done_bytes +=
                            write_file_entry(writer, offset, out_entries, entry_name, &p)?;
                    } else {
                        write_empty_entry(writer, offset, out_entries, entry_name, true)?;
                    }
                }
                Ok(())
            },
        );
        let parent = zip_path
            .parent()
            .map(Path::to_path_buf)
            .into_iter()
            .collect();
        ops::unregister(id);
        // A cancelled or failed rewrite left the archive untouched: report it instead of
        // reloading unchanged contents as if the add had worked.
        if let Err(e) = rewrite {
            if !ctrl.is_cancelled() {
                notifier.send(Msg::ZipError {
                    zip: zip_path.clone(),
                    error: e,
                });
            }
            notifier.send(Msg::JobDone {
                id,
                folders: parent,
                computed_sizes: Vec::new(),
            });
            return;
        }
        notifier.send(Msg::ZipChanged(zip_path));
        notifier.send(Msg::JobDone {
            id,
            folders: parent,
            computed_sizes: Vec::new(),
        });
    });
}

/// Creates a new empty folder or text document inside `prefix` of a ZIP archive.
pub fn zip_create_empty(zip_path: PathBuf, prefix: String, is_dir: bool, notifier: Notifier) {
    // Reading the central directory of a large archive can take a while, so the whole job runs
    // on a worker thread. The chosen name comes back as `Msg::ZipItemCreated`.
    std::thread::spawn(move || {
        let Ok(entries) = read_central_dir(&zip_path) else {
            return;
        };
        create_empty_in(zip_path, prefix, is_dir, &entries, notifier);
    });
}

fn create_empty_in(
    zip_path: PathBuf,
    prefix: String,
    is_dir: bool,
    entries: &[ZipItem],
    notifier: Notifier,
) {
    let norm_prefix = norm_zip_prefix(&prefix);
    let existing: HashSet<String> = entries
        .iter()
        .filter_map(|it| {
            let rel = if norm_prefix.is_empty() {
                it.name.as_str()
            } else {
                it.name.strip_prefix(&norm_prefix)?
            };
            let first = rel.split('/').next()?;
            (!first.is_empty()).then(|| first.to_lowercase())
        })
        .collect();
    let (base, ext) = if is_dir {
        ("New folder", "")
    } else {
        ("New Text Document", ".txt")
    };
    let mut name = format!("{base}{ext}");
    let mut n = 2u32;
    while existing.contains(&name.to_lowercase()) {
        name = format!("{base} ({n}){ext}");
        n += 1;
    }
    let full_name = if is_dir {
        format!("{norm_prefix}{name}/")
    } else {
        format!("{norm_prefix}{name}")
    };
    let created = name.clone();
    // Only announce the new item when the rewrite really landed; reporting success for a failed
    // rewrite makes the view try to select a file that was never written.
    if let Err(e) = rewrite_zip(
        &zip_path,
        |e| Some(e.name.clone()),
        |writer, offset, out_entries| {
            write_empty_entry(writer, offset, out_entries, full_name, is_dir)
        },
    ) {
        notifier.send(Msg::ZipError {
            zip: zip_path,
            error: e,
        });
        return;
    }
    notifier.send(Msg::ZipItemCreated {
        zip: zip_path,
        name: created,
    });
}

#[cfg(test)]
mod stored_entry_tests {
    use super::*;

    /// Incompressible data bigger than the 64 KB raw buffer must never be stored with
    /// method 0 (stored) and a truncated payload.
    #[test]
    fn large_incompressible_file_is_not_stored_truncated() {
        let dir = std::env::temp_dir().join(format!("zipfast-test-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let src = dir.join("random.bin");
        let out = dir.join("out.zip");
        let mut seed: u64 = 0x9E37_79B9_7F4A_7C15;
        let data: Vec<u8> = (0..200 * 1024)
            .map(|_| {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                seed as u8
            })
            .collect();
        std::fs::write(&src, &data).unwrap();
        let mut writer = BufWriter::new(File::create(&out).unwrap());
        let mut offset = 0u64;
        let mut entries = Vec::new();
        write_file_entry(
            &mut writer,
            &mut offset,
            &mut entries,
            "random.bin".into(),
            &src,
        )
        .unwrap();
        writer.flush().unwrap();
        let e = &entries[0];
        assert_eq!(e.uncompressed, data.len() as u64);
        if e.method == 0 {
            assert_eq!(
                e.compressed, e.uncompressed,
                "stored entry must hold the whole file"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod path_safety_tests {
    use super::*;

    /// Archive entry names are attacker-controlled; every unsafe form must be refused.
    #[test]
    fn unsafe_entry_names_are_rejected() {
        for bad in [
            "../evil.txt",
            "a/../../b",
            "/abs/x",
            "\\\\server\\share\\x",
            "C:/x",
            "stream.txt:hidden",
            "CON.txt",
            "nul",
            "name.",
            "trail ",
            "a?b",
            "",
            ".",
        ] {
            assert!(safe_rel_path(bad).is_none(), "accepted unsafe name {bad:?}");
        }
    }

    #[test]
    fn plain_nested_names_are_kept() {
        assert_eq!(
            safe_rel_path("ok/file.txt"),
            Some(PathBuf::from(r"ok\file.txt"))
        );
        assert_eq!(safe_rel_path("./x"), Some(PathBuf::from("x")));
    }

    #[test]
    fn reserved_names_match_case_and_extension_insensitively() {
        assert!(is_reserved_windows_name("nul"));
        assert!(is_reserved_windows_name("LPT9.log"));
        assert!(!is_reserved_windows_name("nullable"));
    }
}

#[cfg(test)]
mod rewrite_safety_tests {
    use super::*;

    /// One directory per test case: the tests of a binary run concurrently in the same process,
    /// so they must not clean up after each other.
    fn tmp_zip(tag: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("zipfast-rewrite-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir.join(format!("{tag}.zip"))
    }

    /// A central directory that promises more stored bytes than the file actually holds.
    /// `rewrite_zip` must refuse to publish such an entry: the temp copy is dropped, the
    /// original archive keeps its exact bytes, and the caller gets an error.
    #[test]
    fn truncated_payload_does_not_overwrite_the_archive() {
        let zip = tmp_zip("truncated");
        let mut f: Vec<u8> = Vec::new();
        // Local header declaring 200 stored bytes while the file ends after 10 real ones.
        f.extend_from_slice(&SIG_LFH.to_le_bytes());
        f.extend_from_slice(&20u16.to_le_bytes());
        f.extend_from_slice(&0u16.to_le_bytes());
        f.extend_from_slice(&0u16.to_le_bytes()); // method: stored
        f.extend_from_slice(&0u16.to_le_bytes());
        f.extend_from_slice(&0u16.to_le_bytes());
        f.extend_from_slice(&0xC0DEu32.to_le_bytes());
        f.extend_from_slice(&200u32.to_le_bytes());
        f.extend_from_slice(&200u32.to_le_bytes());
        f.extend_from_slice(&5u16.to_le_bytes());
        f.extend_from_slice(&0u16.to_le_bytes());
        f.extend_from_slice(b"a.txt");
        f.extend_from_slice(b"0123456789");
        let local_off = 0u32;
        let cd_off = f.len() as u32;
        f.extend_from_slice(&SIG_CDH.to_le_bytes());
        f.extend_from_slice(&20u16.to_le_bytes());
        f.extend_from_slice(&20u16.to_le_bytes());
        f.extend_from_slice(&0u16.to_le_bytes());
        f.extend_from_slice(&0u16.to_le_bytes());
        f.extend_from_slice(&0u16.to_le_bytes());
        f.extend_from_slice(&0u16.to_le_bytes());
        f.extend_from_slice(&0xC0DEu32.to_le_bytes());
        f.extend_from_slice(&200u32.to_le_bytes());
        f.extend_from_slice(&200u32.to_le_bytes());
        f.extend_from_slice(&5u16.to_le_bytes());
        f.extend_from_slice(&0u16.to_le_bytes());
        f.extend_from_slice(&0u16.to_le_bytes());
        f.extend_from_slice(&0u16.to_le_bytes());
        f.extend_from_slice(&0u16.to_le_bytes());
        f.extend_from_slice(&0u32.to_le_bytes());
        f.extend_from_slice(&local_off.to_le_bytes());
        f.extend_from_slice(b"a.txt");
        f.extend_from_slice(&SIG_EOCD.to_le_bytes());
        f.extend_from_slice(&0u16.to_le_bytes());
        f.extend_from_slice(&0u16.to_le_bytes());
        f.extend_from_slice(&1u16.to_le_bytes());
        f.extend_from_slice(&1u16.to_le_bytes());
        let cd_size = (f.len() - cd_off as usize) as u32;
        f.extend_from_slice(&cd_size.to_le_bytes());
        f.extend_from_slice(&cd_off.to_le_bytes());
        f.extend_from_slice(&0u16.to_le_bytes());
        std::fs::write(&zip, &f).unwrap();
        let before = std::fs::read(&zip).unwrap();

        let r = rewrite_zip(&zip, |e| Some(e.name.clone()), |_, _, _| Ok(()));
        let err = r.expect_err("a truncated entry must abort the rewrite");
        assert!(err.contains("truncated"), "unexpected error text: {err}");
        assert_eq!(std::fs::read(&zip).unwrap(), before, "archive was modified");
        assert!(
            !zip.with_extension("zip.tmp_edit").exists(),
            "temp copy left behind"
        );
        let _ = std::fs::remove_dir_all(zip.parent().unwrap());
    }

    /// An entry whose local header is missing is damage, not an entry to silently drop: the
    /// rewrite has to fail instead of publishing an archive that lost that file.
    #[test]
    fn missing_local_header_does_not_drop_the_entry() {
        let zip = tmp_zip("badlfh");
        let mut f: Vec<u8> = Vec::new();
        f.extend_from_slice(&SIG_LFH.to_le_bytes());
        f.extend_from_slice(&20u16.to_le_bytes());
        f.extend_from_slice(&0u16.to_le_bytes());
        f.extend_from_slice(&0u16.to_le_bytes());
        f.extend_from_slice(&0u16.to_le_bytes());
        f.extend_from_slice(&0u16.to_le_bytes());
        f.extend_from_slice(&0xC0DEu32.to_le_bytes());
        f.extend_from_slice(&10u32.to_le_bytes());
        f.extend_from_slice(&10u32.to_le_bytes());
        f.extend_from_slice(&5u16.to_le_bytes());
        f.extend_from_slice(&0u16.to_le_bytes());
        f.extend_from_slice(b"a.txt");
        f.extend_from_slice(b"0123456789");
        let cd_off = f.len() as u32;
        f.extend_from_slice(&SIG_CDH.to_le_bytes());
        f.extend_from_slice(&20u16.to_le_bytes());
        f.extend_from_slice(&20u16.to_le_bytes());
        f.extend_from_slice(&0u16.to_le_bytes());
        f.extend_from_slice(&0u16.to_le_bytes());
        f.extend_from_slice(&0u16.to_le_bytes());
        f.extend_from_slice(&0u16.to_le_bytes());
        f.extend_from_slice(&0xC0DEu32.to_le_bytes());
        f.extend_from_slice(&10u32.to_le_bytes());
        f.extend_from_slice(&10u32.to_le_bytes());
        f.extend_from_slice(&5u16.to_le_bytes());
        f.extend_from_slice(&0u16.to_le_bytes());
        f.extend_from_slice(&0u16.to_le_bytes());
        f.extend_from_slice(&0u16.to_le_bytes());
        f.extend_from_slice(&0u16.to_le_bytes());
        f.extend_from_slice(&0u32.to_le_bytes());
        // Points into the payload, so the signature check fails.
        f.extend_from_slice(&35u32.to_le_bytes());
        f.extend_from_slice(b"a.txt");
        f.extend_from_slice(&SIG_EOCD.to_le_bytes());
        f.extend_from_slice(&0u16.to_le_bytes());
        f.extend_from_slice(&0u16.to_le_bytes());
        f.extend_from_slice(&1u16.to_le_bytes());
        f.extend_from_slice(&1u16.to_le_bytes());
        let cd_size = (f.len() - cd_off as usize) as u32;
        f.extend_from_slice(&cd_size.to_le_bytes());
        f.extend_from_slice(&cd_off.to_le_bytes());
        f.extend_from_slice(&0u16.to_le_bytes());
        std::fs::write(&zip, &f).unwrap();
        let before = std::fs::read(&zip).unwrap();

        let r = rewrite_zip(&zip, |e| Some(e.name.clone()), |_, _, _| Ok(()));
        let err = r.expect_err("an entry without a local header must abort the rewrite");
        assert!(err.contains("local header"), "unexpected: {err}");
        assert_eq!(std::fs::read(&zip).unwrap(), before, "archive was modified");
        let _ = std::fs::remove_dir_all(zip.parent().unwrap());
    }

    /// The healthy path must keep working: an identity rewrite preserves every entry, and a
    /// rewrite that drops one entry (a delete) yields an archive without it.
    /// Builds an archive holding `files` (name, bytes) and empty folder markers `dirs`.
    fn zip_with(zip: &Path, files: &[(&str, &[u8])], dirs: &[&str]) {
        let out = File::create(zip).unwrap();
        let mut writer = BufWriter::new(out);
        let mut offset = 0u64;
        let mut entries = Vec::new();
        for (name, bytes) in files {
            let on_disk = zip
                .parent()
                .unwrap()
                .join(format!("src-{}.bin", std::process::id()));
            std::fs::write(&on_disk, bytes).unwrap();
            write_file_entry(
                &mut writer,
                &mut offset,
                &mut entries,
                (*name).to_string(),
                &on_disk,
            )
            .unwrap();
            let _ = std::fs::remove_file(&on_disk);
        }
        for d in dirs {
            write_empty_entry(
                &mut writer,
                &mut offset,
                &mut entries,
                (*d).to_string(),
                true,
            )
            .unwrap();
        }
        finalize_cd_and_eocd(&mut writer, &entries, offset).unwrap();
        writer.flush().unwrap();
    }

    fn names_of(zip: &Path) -> Vec<String> {
        let mut v: Vec<String> = read_raw_cd(zip)
            .unwrap()
            .iter()
            .map(|e| e.name.clone())
            .collect();
        v.sort();
        v
    }

    /// Renaming onto a name another file already holds is refused until the user says replace,
    /// and then the replaced entry is gone instead of leaving two items with one name.
    /// The tar.exe fallback needs the member list to know what it is about to overwrite. If the
    /// runner has no tar.exe, or cannot read the archive, the helper must say so quietly rather
    /// than blocking or inventing a list.
    #[test]
    fn tar_members_lists_the_archive_without_running_it() {
        let zip = tmp_zip("tar-list");
        zip_with(&zip, &[("one.txt", b"1"), ("dir/two.txt", b"22")], &[]);
        match tar_members(&zip) {
            Some(names) => {
                assert!(
                    names.iter().any(|n| n.trim_end_matches('/') == "one.txt"),
                    "missing one.txt in {names:?}"
                );
                assert!(
                    names
                        .iter()
                        .any(|n| n.trim_end_matches('/') == "dir/two.txt"),
                    "missing dir/two.txt in {names:?}"
                );
            }
            None => eprintln!("tar.exe unavailable on this runner; listing check skipped"),
        }
        let _ = std::fs::remove_dir_all(zip.parent().unwrap());
    }

    #[test]
    fn zip_rename_onto_a_file_needs_permission_then_replaces() {
        let zip = tmp_zip("rename-clash");
        zip_with(&zip, &[("a.txt", b"incoming"), ("b.txt", b"original")], &[]);

        let (tx, rx) = std::sync::mpsc::channel();
        zip_rename(
            zip.clone(),
            "a.txt".into(),
            "b.txt".into(),
            false,
            false,
            Notifier::new(tx),
        );
        match rx.recv_timeout(std::time::Duration::from_secs(10)) {
            Ok(Msg::ZipError { error, .. }) => {
                assert!(
                    error.contains("already exists"),
                    "unexpected refusal: {error}"
                )
            }
            Ok(_) => panic!("expected a refusal, got a change message"),
            Err(_) => panic!("the rename thread never reported"),
        }
        assert_eq!(
            names_of(&zip),
            vec!["a.txt".to_string(), "b.txt".to_string()]
        );

        let (tx, rx) = std::sync::mpsc::channel();
        zip_rename(
            zip.clone(),
            "a.txt".into(),
            "b.txt".into(),
            false,
            true,
            Notifier::new(tx),
        );
        match rx.recv_timeout(std::time::Duration::from_secs(10)) {
            Ok(Msg::ZipChanged(_)) => {}
            Ok(_) => panic!("expected success, got another message"),
            Err(_) => panic!("the rename thread never reported"),
        }
        assert_eq!(names_of(&zip), vec!["b.txt".to_string()]);
        let _ = std::fs::remove_dir_all(zip.parent().unwrap());
    }

    /// Two folders of the same name merge, so a folder rename must not be blocked by it.
    #[test]
    fn zip_folder_rename_onto_existing_folder_merges() {
        let zip = tmp_zip("rename-merge");
        zip_with(&zip, &[("keep/z.txt", b"z")], &["keep/", "new/"]);
        let (tx, rx) = std::sync::mpsc::channel();
        zip_rename(
            zip.clone(),
            "new".into(),
            "keep".into(),
            true,
            false,
            Notifier::new(tx),
        );
        match rx.recv_timeout(std::time::Duration::from_secs(10)) {
            Ok(Msg::ZipChanged(_)) => {}
            Ok(_) => panic!("expected a merge, got another message"),
            Err(_) => panic!("the rename thread never reported"),
        }
        let names = names_of(&zip);
        assert_eq!(
            names
                .iter()
                .filter(|n| n.trim_end_matches('/') == "keep")
                .count(),
            1
        );
        assert!(names.contains(&"keep/z.txt".to_string()));
        let _ = std::fs::remove_dir_all(zip.parent().unwrap());
    }

    /// Extracting over an existing file goes through Explorer's question: Skip leaves the old
    /// file alone, Replace overwrites it in place.
    #[test]
    fn extract_conflict_follows_the_users_answer() {
        for (choice, want) in [
            (ops::ConflictChoice::Skip, &b"original"[..]),
            (ops::ConflictChoice::Replace, &b"incoming"[..]),
        ] {
            let zip = tmp_zip("extract-clash");
            zip_with(&zip, &[("a.txt", b"incoming")], &[]);
            let out = zip.parent().unwrap().join("out");
            std::fs::create_dir_all(&out).unwrap();
            let existing = out.join("a.txt");
            std::fs::write(&existing, b"original").unwrap();

            let ctrl = JobControl::new(JobKind::Extract);
            ctrl.resolve_conflict(choice, true);
            let (tx, _rx) = std::sync::mpsc::channel();
            let outcome = extract_zip_parallel(&zip, &out, &ctrl, "Extracting", &Notifier::new(tx));
            assert!(matches!(outcome, ExtractOutcome::Done(_)));
            assert_eq!(std::fs::read(&existing).unwrap(), want, "{choice:?}");
            let _ = std::fs::remove_dir_all(&out);
            let _ = std::fs::remove_file(&zip);
        }
    }

    #[test]
    fn identity_and_delete_rewrites_stay_valid() {
        let zip = tmp_zip("roundtrip");
        let src = zip
            .parent()
            .unwrap()
            .join(format!("payload-{}.bin", std::process::id()));
        let data: Vec<u8> = (0..300 * 1024).map(|i| (i % 251) as u8).collect();
        std::fs::write(&src, &data).unwrap();

        let out = File::create(&zip).unwrap();
        let mut writer = BufWriter::new(out);
        let mut offset = 0u64;
        let mut entries = Vec::new();
        write_file_entry(
            &mut writer,
            &mut offset,
            &mut entries,
            "dir/big.bin".into(),
            &src,
        )
        .unwrap();
        write_empty_entry(
            &mut writer,
            &mut offset,
            &mut entries,
            "dir/empty/".into(),
            true,
        )
        .unwrap();
        finalize_cd_and_eocd(&mut writer, &entries, offset).unwrap();
        writer.flush().unwrap();
        drop(writer);

        rewrite_zip(&zip, |e| Some(e.name.clone()), |_, _, _| Ok(())).unwrap();
        let names: Vec<String> = read_central_dir(&zip)
            .unwrap()
            .into_iter()
            .map(|i| i.name)
            .collect();
        assert_eq!(
            names,
            vec!["dir/big.bin".to_string(), "dir/empty/".to_string()]
        );
        assert_eq!(
            read_central_dir(&zip)
                .unwrap()
                .iter()
                .find(|i| i.name == "dir/big.bin")
                .unwrap()
                .uncompressed,
            data.len() as u64
        );

        rewrite_zip(
            &zip,
            |e| {
                if e.name == "dir/big.bin" {
                    None
                } else {
                    Some(e.name.clone())
                }
            },
            |_, _, _| Ok(()),
        )
        .unwrap();
        let left: Vec<String> = read_central_dir(&zip)
            .unwrap()
            .into_iter()
            .map(|i| i.name)
            .collect();
        assert_eq!(left, vec!["dir/empty/".to_string()]);
        let _ = std::fs::remove_dir_all(zip.parent().unwrap());
    }
}
