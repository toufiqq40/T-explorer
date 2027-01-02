#![windows_subsystem = "windows"]

mod clipboard;
mod config;
mod default_handler;
mod emoji_picker;
mod everything_ipc;
mod fast_io;
mod fs;
mod icons;
mod index;
mod msg;
mod ops;
mod platform;
mod preview;
mod render;
mod scene;
mod shell;
mod store;
mod theme;
mod thumbs;
mod trash;
mod tray;
mod ui;
mod volumes;
mod watch;
mod window;
mod zip_fast;

use windows::Win32::System::Ole::{OleInitialize, OleUninitialize};
use windows::Win32::UI::HiDpi::{
    SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};

struct OleGuard(bool);

impl Drop for OleGuard {
    fn drop(&mut self) {
        if self.0 {
            unsafe {
                OleUninitialize();
            }
        }
    }
}

fn main() {
    let _ole = unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        // OLE (not just COM): drag & drop and the clipboard need it on the UI thread.
        OleGuard(OleInitialize(None).is_ok())
    };
    let intent = default_handler::parse_args();
    // Single-instance handoff (Win+E / folder opens / /select,"file" open in running window in <15ms).
    let _instance_mutex = if !intent.new_window {
        match window::try_forward_or_claim_instance(&intent) {
            Some(h) => Some(h),
            None => return,
        }
    } else {
        None
    };
    // No drive is asked for anything before this: without it, an empty card reader can answer with
    // Windows' own "insert a disk" box instead of an error (`volumes::quiet_process`).
    volumes::quiet_process();
    // Settle the data folder (and its one-time rename) before worker threads start.
    let _ = platform::app_data_dir();
    if let Err(e) = window::run(intent) {
        eprintln!("T-explorer: {e}");
    }
}
