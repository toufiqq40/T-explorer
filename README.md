<div align="center">

<img src="assets/t-explorer.png" width="96" alt="T-explorer icon">

# T-explorer

**An ultra-fast, lightweight, 1.44 MB native Windows 11 & Windows 10 file explorer written in Rust.**

*Fast Windows File Explorer alternative powered by pure Win32 + Direct2D + DirectWrite, voidtools Everything IPC, parallel SIMD ZIP extraction, a native Gallery, global `Win+V` Clipboard History, and a `Win+.` Emoji Picker — with zero Electron, zero WebView, zero telemetry, and 0% idle CPU.*

[![Platform](https://img.shields.io/badge/Platform-Windows%2010%20%2F%2011%20(x64)-0078D4?logo=windows&logoColor=white)](https://github.com/toufiqq40/T-explorer/releases/latest)
[![Built with Rust](https://img.shields.io/badge/Built%20with-Rust%20%2B%20Direct2D-DEA584?logo=rust&logoColor=white)](https://www.rust-lang.org/)
[![Binary Size](https://img.shields.io/badge/Portable%20EXE-1.44%20MB-2ea44f)](https://github.com/toufiqq40/T-explorer/releases/latest)
[![Idle CPU](https://img.shields.io/badge/Idle%20CPU-0%25-brightgreen)](#performance--resource-usage)
[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](LICENSE)

![T-explorer screenshot showing a photo folder with the preview pane open](assets/screenshot.png)

</div>

---

## Why T-explorer?

Stock Windows File Explorer can feel sluggish when opening large folders, computing folder sizes, scrolling media galleries, or extracting ZIP archives — while Electron/WinUI alternatives often ship **100+ MB** installers and consume **hundreds of megabytes of RAM**.

**T-explorer** is a bloat-free **Windows File Explorer replacement** engineered from scratch in **Rust** directly on native **Win32, Direct2D, DirectWrite, and Windows Shell APIs**. It delivers instant responsiveness, true **144Hz+ smooth scrolling**, a **1.44 MB portable binary**, and **0% idle CPU** — without touching `Winlogon\Shell`, system files, or injecting global DLLs.

> **Looking for:** a *fast Windows 11 file explorer alternative*, *lightweight Rust file manager for Windows*, *Everything integration for instant folder sizes*, *fastest ZIP extractor on Windows*, or a *lightweight `Win+V` clipboard history & `Win+.` emoji picker replacement for `TextInputHost.exe`* — T-explorer bundles them cleanly in a single tiny executable.

---

## Performance & Resource Usage

Measured directly from the stripped LTO release build (`target\release\T-explorer.exe`, Windows 11 build 22631, x64):

| Metric | T-explorer (Measured) |
|---|---|
| **Portable `.exe` size** | **1.44 MB** (`1,512,960` bytes, single file, zero external DLLs) |
| **Runtime dependencies** | **4 direct crates** (`windows`, `windows-core`, `windows-numerics`, `flate2`) · 44 locked total |
| **Idle CPU (background tray mode)** | **0.00%** (`0 ms` measured across 2-second sampling windows) |
| **Idle RAM working set (after auto-trim)** | **~0.27–0.29 MB** active working set in tray *(~50 MB pre-trim / ~68 MB committed)* |
| **Instant folder sizes via Everything IPC** | **21.28 ms** for 30 folders in `Downloads` (`folder:parent:"..."`, zero external `.dll`) |
| **Thumbnail cache RAM cap** | **24 MB hard LRU cap** (192 decoded thumbnails; Spacebar viewer isolated) |
| **Clipboard image cache RAM cap** | **8 MB hard cap** (screenshots compressed losslessly to PNG in RAM) |
| **Unit test suite** | **16 passed, 0 failed** in **0.05 s** |

### Rendering & I/O Highlights
- **Hardware-accelerated Direct2D + DirectWrite** with ClearType text sharpness, automatic CPU/WARP fallback if the GPU is busy, and periodic GPU retry.
- **144Hz+ frame-paced smooth scrolling** synced with `DwmFlush()` — stops completely when settled so idle CPU stays at **0%**.
- **Zero white flash on launch or tray restore** using `DWMWA_CLOAK` + synchronous first-frame Direct2D paint before revealing the window.
- **Strict per-user safety:** never modifies `Winlogon\Shell`, `HKLM`, `explorer.exe` desktop/taskbar components, or injects DLLs into other processes.

---

## Key Features

### ⚡ Direct Everything IPC Integration (Zero DLLs)
- Communicates directly with running **voidtools Everything 1.4 or 1.5a** via native Win32 `WM_COPYDATA` (`QUERY2W`) — **no `Everything64.dll` needed**.
- **Instant folder & file sizes** displayed and sorted by raw byte count, with in-memory caching and automatic multi-threaded CPU fallback when Everything isn't running.
- **MFT-speed search bar (`Ctrl+F`)** with a quick toggle between **Current Folder** and **All Indexed Drives**.

### 🗜️ Fast Parallel ZIP Browser & In-Place Editor
- Browse `.zip` (ZIP32/ZIP64) archives instantly by reading only the Central Directory tail (~1–2 ms).
- **Parallel SIMD extraction** powered by pure-Rust `zlib-rs` (`flate2`) across up to 12 worker threads with 512 KB buffered I/O, pre-allocated files, Zip-Slip path protection, and pause-aware EMA speed/ETA.
- **Full editable ZIP view** (not read-only!): **New** (folder/text file), **Cut**, **Copy**, **Paste**, **Rename** (with extension warning), **Delete**, and **Extract all** via an atomic byte-for-byte ZIP rewriter that copies untouched entries with zero recompression.
- Native `System32\tar.exe` fallback for `.7z`, `.rar`, `.tar`, `.gz`, `.tgz`, `.xz`, `.bz2`, and encrypted archives.

### 🚀 Multithreaded File Operations & Unified Progress Popup
- Same-volume **Move** uses instant metadata-only `rename` (**0 ms** even for huge folders).
- **Copy** and cross-volume **Move** use parallel Win32 `CopyFileExW` workers with live `LPPROGRESS_ROUTINE` speed & ETA.
- **Single centered Explorer-style popup** combines all active operations with **Minimize (`—`)**, **Cancel all**, per-job **Pause/Resume & Cancel**, and conflict prompts (**Replace / Skip / Keep both** + *Do this for all remaining conflicts*).

### 🖼️ Native Explorer-Style Gallery & Spacebar Quick Viewer
- Date-grouped, justified aspect-ratio thumbnail grid (`Month Year` headers + clickable right-side **Year Timeline** scrubber).
- Live `ReadDirectoryChangesW` watchers on Pictures, Screenshots, and Videos — new screenshots appear immediately.
- **Spacebar Quick Image Viewer** (images only, pure OLED black background) with smooth spring zoom-in and arrow-key navigation — isolated from the thumbnail LRU cache so scrolling never blanks out Gallery tiles.

### 📋 Global `Win+V` Clipboard History & `Win+.` Emoji Picker
*(Lightweight native replacement even when Windows' `TextInputHost.exe` is disabled)*
- **`Win+V` Clipboard History:** monitors `WM_CLIPBOARDUPDATE` via `AddClipboardFormatListener`. Captures **copied text**, **copied images**, and **`Win+Shift+S` / `PrtSc` / `Win+PrtSc` screenshots only** — strictly blocks copied files & folders (`CF_HDROP`, `Shell IDList Array`, `FileNameW`, `FileName`, `Preferred DropEffect`). Dynamic DirectWrite card heights for multi-line text, **All / Images / Text** filters, optional **Pinning** (nothing pinned by default), **Delete**, **Clear unpinned**, **Clear on reboot**, caret/cursor positioning, and automatic `Ctrl+V` paste.
- **`Win+.` Emoji & Kaomoji Picker:** instant search filtering, **Recent / Smileys / Hands / Symbols / Kaomoji** tabs, full-color Direct2D emoji rendering, and direct Unicode insertion via `SendInput`.
- **Give the system shortcuts back:** Settings has a switch for each chord (`Win+V clipboard`, `Win+. emoji`), on by default. Turning one off lets that single shortcut fall through to Windows; turning **both** off removes the global keyboard hook entirely, so no keyboard event on the machine passes through T-explorer and the tray menu still opens both panels.
- **Close-to-Tray & Silent Auto-Start:** closing (`X`) hides to the system tray with automatic memory trimming; optional Settings toggle registers `HKCU\...\Run` with `--background` so `Win+V` and `Win+.` work from sign-in with **0% idle CPU**.

### 🪟 Windows 11 Look, Pure Dark OLED & Smart UX
- **Pure Dark OLED** (default), **Dark**, **Light**, **System**, and **High Contrast** themes + optional **Mica Alt** backdrop.
- **Custom Windows 11-style themed context menu** with quick-action icon bar (`Cut`/`Copy`/`Rename`/`Copy path`/`Delete`), cascading **`WinRAR >`**, **`7-Zip >`**, **`View >`**, **`Sort by >`**, and **`New >`** submenus, dynamic installed-app detection (Notepad, Notepad++, VS Code, WinRAR, 7-Zip) with real shell icons, and click-through dismissal.
- **Windows 11 address bar breadcrumbs** (`[PC] > This PC > OS (C:) > Users > ...` and compact `[PC] > Downloads > ...`) with DPI-accurate DirectWrite sizing so labels never prematurely truncate.
- **Sharp vector UI scaling (`80%`–`175%`)** in Settings — crisp text and icons at any zoom level.
- **Windows' own Recycle Bin** — delete goes through `IFileOperation`, and the Recycle Bin view reads the shell namespace, so Explorer and T-explorer show and restore the very same items (per-drive `$RECYCLE.BIN`, shared quota and retention) + **`Shift+Delete`** permanent delete everywhere.
- **Explorer-style inline rename** with extension-change confirmation warning, **UAC shield badges** on elevated `.exe` files, **Folders always on top** toggle (ON by default except **Downloads**), **double-click empty space to scroll to top** toggle, and **per-folder sort/view memory**.
- **Safe 1-click "Set as default file manager" toggle** strictly under `HKEY_CURRENT_USER` (no admin required, 100% reversible), routing folders, drives, `Win+E`, and `/select,"<file>"` flags cleanly — including single-instance tab reuse so reopening T-explorer never spawns duplicate `Downloads` tabs.

---

## Download & Install

Grab the latest build from [Releases](https://github.com/toufiqq40/T-explorer/releases/latest) *(Windows 10 1903+ / Windows 11, x64)*:

- **`T-explorer.exe`** — portable single executable (nothing to install).
- **`T-explorer-<version>-x64.msi`** — optional per-user installer (no admin prompt, adds Start menu shortcut and *Open in T-explorer* context menu entry).

To verify integrity, compare against `SHA256SUMS.txt` on the release page.

---

## Keyboard Shortcuts

| Shortcut | Action |
|---|---|
| `Win + V` | Open **Clipboard History** (global, works from tray) |
| `Win + .` | Open **Emoji & Kaomoji Picker** (global, works from tray) |
| `Space` | Quick View selected image (pure OLED lightbox) |
| `Ctrl + ,` | Open Settings modal |
| `Ctrl + F` / `F3` | Instant search (Everything IPC or built-in fallback) |
| `Ctrl + L` / `Alt + D` / `F4` | Edit address bar |
| `Alt + ← / → / ↑`, `Backspace` | Back / Forward / Up |
| `Ctrl + T` / `Ctrl + W` / `Ctrl + Tab` | New / Close / Switch tab |
| `Ctrl + Shift + N` | New folder |
| `F2` / `F5` | Inline rename / Refresh (recomputes folder sizes) |
| `Del` / `Shift + Del` | Windows Recycle Bin / Delete permanently |
| `Alt + P` | Toggle Preview Pane |
| `Ctrl + Shift + 1…7` | Switch view mode (XL, Large, Medium, Small, List, Details, Tiles) |
| `Ctrl + Mouse Wheel` | Zoom icons / Gallery thumbnail size |
| `Double-click empty space` | Smooth scroll to top (toggleable in Settings) |
| `Shift + Right-click` | Open classic Windows shell context menu directly |

---

## Build from Source

Requirements: **Rust** (MSVC toolchain) and the **Windows SDK** (for `rc.exe` to embed the icon and version resource).

```powershell
git clone https://github.com/toufiqq40/T-explorer.git
cd T-explorer

# Run unit tests
cargo test --offline

# Build optimized single-file release executable (LTO + stripped)
cargo build --release
```

Output: `target\release\T-explorer.exe` (`~1.44 MB`).

### Command-Line Arguments

```powershell
T-explorer.exe                         # Open default window (or restore existing window)
T-explorer.exe "D:\Projects"           # Open folder (reuses tab if already open)
T-explorer.exe /select,"C:\a\file.txt" # Open parent folder and highlight file.txt
T-explorer.exe --new-window "D:\"      # Force a new separate window
T-explorer.exe --background            # Start silently in system tray (Win+V / Win+.)
```

---

## Local Data & Privacy

T-explorer runs **100% offline** with **zero telemetry, zero accounts, and zero cloud features**. All state stays in `%LOCALAPPDATA%\T-explorer` (`config.ini`, text-only `clipboard_history.tsv`, `folders\*.thumbs26.db`). Deleted items are not app state: they live in Windows' own per-drive Recycle Bin. See [PRIVACY.md](PRIVACY.md) for details and [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) for internal design notes.

## Credits & Acknowledgements

- Built upon the lightweight Win32 + Direct2D Rust foundation from [**explorer-app**](https://github.com/sidx1024/explorer-app) by [**sid (`sidx1024`)**](https://github.com/sidx1024) *(upstream history also noted assistance from Claude)*.
- Integrates with [**voidtools Everything**](https://www.voidtools.com/) IPC (`WM_COPYDATA`) when installed — no Everything binaries or DLLs are bundled.
- Fast ZIP decompression powered by [**flate2**](https://github.com/rust-lang/flate2-rs) with the pure-Rust `zlib-rs` backend.

## License

Released under the [MIT License](LICENSE).
