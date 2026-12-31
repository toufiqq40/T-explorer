//! Global settings in `%LOCALAPPDATA%\T-explorer\config.ini` (human-editable).
//!
//! Per-folder settings (view, sort, column widths) do not live here: they are stored with that
//! folder's thumbnails in its `thumbs26.db` (see `store.rs` / `thumbs.rs`).

use std::collections::HashMap;
use std::path::PathBuf;

use crate::store::parse_kv;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ThumbLocation {
    /// One `<hash>.thumbs26.db` per folder under `%LOCALAPPDATA%\T-explorer\folders`.
    Central,
    /// A hidden `thumbs26.db` inside each folder (falls back to central when not writable).
    InFolder,
}

#[derive(Clone)]
pub struct Config {
    pub theme: u32,
    pub mica: bool,
    pub show_hidden: bool,
    pub show_protected: bool,
    pub show_extensions: bool,
    pub compact: bool,
    pub thumbs: ThumbLocation,
    pub nav_width: f32,
    pub show_preview: bool,
    /// Keep an index of all fixed drives for instant search.
    pub index_drives: bool,
    /// Search options: include system files.
    pub search_system_files: bool,
    pub preview_width: f32,
    pub gallery_thumb_size: f32,
    pub search_all_drives: bool,
    pub folders_on_top: bool,
    /// Double-clicking empty space in file/gallery views scrolls smoothly back to top.
    pub dblclick_scroll_top: bool,
    /// Crisp logical UI zoom multiplier (0.8..1.75, applied natively in Direct2D/DirectWrite).
    pub ui_scale: f32,
    /// Clear unpinned clipboard history items when starting after reboot.
    pub clipboard_clear_on_reboot: bool,
    /// Take over the system `Win+V` chord for T-explorer's clipboard history.
    pub hotkey_clipboard: bool,
    /// Take over the system `Win+.` chord for T-explorer's emoji picker.
    pub hotkey_emoji: bool,
    pub window: Option<[i32; 5]>,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            theme: crate::theme::PREF_OLED,
            mica: false,
            show_hidden: false,
            show_protected: false,
            show_extensions: true,
            compact: false,
            thumbs: ThumbLocation::Central,
            nav_width: 220.0,
            show_preview: false,
            index_drives: false,
            search_system_files: false,
            preview_width: 380.0,
            gallery_thumb_size: 160.0,
            search_all_drives: false,
            folders_on_top: true,
            dblclick_scroll_top: true,
            ui_scale: 1.0,
            clipboard_clear_on_reboot: true,
            hotkey_clipboard: true,
            hotkey_emoji: true,
            window: None,
        }
    }
}

pub fn path() -> PathBuf {
    crate::platform::app_data_dir().join("config.ini")
}

fn b(m: &HashMap<String, String>, k: &str, d: bool) -> bool {
    m.get(k)
        .map(|v| matches!(v.as_str(), "1" | "true" | "yes" | "on"))
        .unwrap_or(d)
}

impl Config {
    pub fn load() -> Config {
        let d = Config::default();
        let Ok(text) = std::fs::read_to_string(path()) else {
            return d;
        };
        let m = parse_kv(&text);
        Config {
            theme: match m.get("theme").map(String::as_str) {
                Some("light") => crate::theme::PREF_LIGHT,
                Some("dark") => crate::theme::PREF_DARK,
                Some("oled") => crate::theme::PREF_OLED,
                Some("system") => crate::theme::PREF_SYSTEM,
                _ => d.theme,
            },
            mica: b(&m, "mica", d.mica),
            show_hidden: b(&m, "show_hidden", d.show_hidden),
            show_protected: b(&m, "show_protected_os_files", d.show_protected),
            show_extensions: b(&m, "show_extensions", d.show_extensions),
            compact: b(&m, "compact_view", d.compact),
            thumbs: match m.get("thumbnail_store").map(String::as_str) {
                Some("folder") => ThumbLocation::InFolder,
                _ => ThumbLocation::Central,
            },
            nav_width: m
                .get("nav_width")
                .and_then(|v| v.parse::<f32>().ok())
                .filter(|v| v.is_finite())
                .map(|v| v.clamp(120.0, 600.0))
                .unwrap_or(d.nav_width),
            show_preview: b(&m, "preview_pane", d.show_preview),
            index_drives: b(&m, "index_drives", d.index_drives),
            search_system_files: b(&m, "search_system_files", d.search_system_files),
            preview_width: m
                .get("preview_width")
                .and_then(|v| v.parse::<f32>().ok())
                .filter(|v| v.is_finite())
                .map(|v| v.clamp(180.0, 900.0))
                .unwrap_or(d.preview_width),
            gallery_thumb_size: m
                .get("gallery_thumb_size")
                .and_then(|v| v.parse::<f32>().ok())
                .filter(|v| v.is_finite())
                .map(|v| v.clamp(80.0, 320.0))
                .unwrap_or(d.gallery_thumb_size),
            search_all_drives: b(&m, "search_all_drives", d.search_all_drives),
            folders_on_top: b(&m, "folders_on_top", d.folders_on_top),
            dblclick_scroll_top: b(&m, "dblclick_scroll_top", d.dblclick_scroll_top),
            ui_scale: m
                .get("ui_scale")
                .and_then(|v| v.parse::<f32>().ok())
                .filter(|v| v.is_finite())
                .map(|v| v.clamp(0.8, 1.75))
                .unwrap_or(d.ui_scale),
            clipboard_clear_on_reboot: b(
                &m,
                "clipboard_clear_on_reboot",
                d.clipboard_clear_on_reboot,
            ),
            hotkey_clipboard: b(&m, "hotkey_clipboard", d.hotkey_clipboard),
            hotkey_emoji: b(&m, "hotkey_emoji", d.hotkey_emoji),
            window: m.get("window").and_then(|v| {
                let p: Vec<i32> = v.split(',').filter_map(|x| x.trim().parse().ok()).collect();
                (p.len() == 5).then(|| [p[0], p[1], p[2], p[3], p[4]])
            }),
        }
    }

    pub fn save(&self) {
        let theme = match self.theme {
            crate::theme::PREF_LIGHT => "light",
            crate::theme::PREF_DARK => "dark",
            crate::theme::PREF_OLED => "oled",
            _ => "system",
        };
        let window = self
            .window
            .map(|w| format!("{},{},{},{},{}", w[0], w[1], w[2], w[3], w[4]))
            .unwrap_or_default();
        let text = format!(
            "; T-explorer settings. Per-folder view settings are stored in each folder's thumbs26.db.\n\
             [appearance]\n\
             theme={theme}\n\
             mica={}\n\
             compact_view={}\n\
             \n\
             [files]\n\
             show_hidden={}\n\
             show_protected_os_files={}\n\
             show_extensions={}\n\
             ; central = %LOCALAPPDATA%\\T-explorer\\folders, folder = hidden thumbs26.db inside each folder\n\
             thumbnail_store={}\n\
             ; index fixed drives for instant search (stored in %LOCALAPPDATA%\\T-explorer\\index)\n\
             index_drives={}\n\
             search_system_files={}\n\
             \n\
             [layout]\n\
             nav_width={}\n\
             preview_pane={}\n\
             preview_width={}\n\
             gallery_thumb_size={}\n\
             search_all_drives={}\n\
             folders_on_top={}\n\
             dblclick_scroll_top={}\n\
             ui_scale={:.2}\n\
             clipboard_clear_on_reboot={}\n\
             ; global chords: 1 = T-explorer handles Win+V / Win+., 0 = Windows keeps them\n\
             hotkey_clipboard={}\n\
             hotkey_emoji={}\n\
             window={window}\n",
            self.mica,
            self.compact,
            self.show_hidden,
            self.show_protected,
            self.show_extensions,
            match self.thumbs {
                ThumbLocation::Central => "central",
                ThumbLocation::InFolder => "folder",
            },
            self.index_drives,
            self.search_system_files,
            self.nav_width.round(),
            self.show_preview,
            self.preview_width.round(),
            self.gallery_thumb_size.round(),
            self.search_all_drives,
            self.folders_on_top,
            self.dblclick_scroll_top,
            self.ui_scale,
            self.clipboard_clear_on_reboot,
            self.hotkey_clipboard,
            self.hotkey_emoji,
        );
        let p = path();
        if let Some(dir) = p.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        // Write, fsync, and rename so a crash/power loss never leaves a corrupt config.
        let tmp = p.with_extension("ini.tmp");
        let write_ok = (|| -> std::io::Result<()> {
            use std::io::Write;
            let mut f = std::fs::File::create(&tmp)?;
            f.write_all(text.as_bytes())?;
            f.sync_all()?;
            Ok(())
        })();
        if write_ok.is_ok() {
            if std::fs::rename(&tmp, &p).is_err() {
                let _ = std::fs::remove_file(&tmp);
            }
        } else {
            let _ = std::fs::remove_file(&tmp);
        }
    }
}
