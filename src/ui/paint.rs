//! Paints the whole window into a [`Scene`] and records hit regions, mirroring Windows 11 File
//! Explorer: tab strip, address bar, command bar, navigation pane, item views, status bar.

use crate::fs::{Column, Entry, Thumb};
use crate::platform::{format_bytes, format_date};
use crate::scene::{rgba, Align, Color, Font, ImageKey, Measure, Rect, Scene};

use super::layout::*;
use super::tab::{folder_name, Location};
use super::{App, Cmd, Drag, Focus, Hit, ViewMode};

pub mod glyph {
    pub const BACK: char = '\u{E72B}';
    pub const FORWARD: char = '\u{E72A}';
    pub const UP: char = '\u{E74A}';
    pub const REFRESH: char = '\u{E72C}';
    pub const CHEVRON_R: char = '\u{E974}';
    pub const CHEVRON_D: char = '\u{E96E}';
    pub const CHEVRON_U: char = '\u{E96D}';
    pub const SEARCH: char = '\u{E721}';
    pub const CANCEL: char = '\u{E711}';
    pub const ADD: char = '\u{E710}';
    pub const MORE: char = '\u{E712}';
    pub const CUT: char = '\u{E8C6}';
    pub const COPY: char = '\u{E8C8}';
    pub const PASTE: char = '\u{E77F}';
    pub const RENAME: char = '\u{E8AC}';
    pub const DELETE: char = '\u{E74D}';
    pub const SORT: char = '\u{E8CB}';
    pub const VIEW: char = '\u{E8A9}';
    pub const DETAILS: char = '\u{E8FD}';
    pub const TILES: char = '\u{E8A9}';
    pub const MIN: char = '\u{E921}';
    pub const MAX: char = '\u{E922}';
    pub const RESTORE: char = '\u{E923}';
    pub const CLOSE: char = '\u{E8BB}';
    pub const PROPERTIES: char = '\u{E946}';
    pub const PIN: char = '\u{E718}';
    pub const SEARCH_OPTIONS: char = '\u{E71C}';
    pub const PREVIEW: char = '\u{E8A1}';
    pub const GALLERY: char = '\u{EB9F}';
    pub const SETTINGS: char = '\u{E713}';
    pub const PLAY: char = '\u{E768}';
}

#[derive(Default, Clone)]
pub struct Geometry {
    pub items: Rect,
    pub files: Rect,
    pub nav: Rect,
    pub address: Rect,
    pub address_text: Rect,
    pub search: Rect,
    pub search_text: Rect,
    pub rename_text: Rect,
    pub crumbs: Vec<Location>,
    pub crumb_rects: Vec<Rect>,
    pub crumb_hidden: Vec<Location>,
    /// (left, right) of each details column.
    pub cols: Vec<(f32, f32)>,
    pub scroll_track: Rect,
    pub scroll_thumb: Rect,
    pub nav_track: Rect,
    pub nav_thumb: Rect,
    pub cmds: Vec<(Cmd, Rect)>,
    pub tab_rects: Vec<Rect>,
    pub preview: Rect,
    pub gallery_slider: Rect,
    pub settings_card: Rect,
}

const HQ: f32 = 4.0; // corner radius used throughout (Fluent "control" radius)

/// Explorer's own wording for emptying the bin.
const EMPTY_BIN_PROMPT: &str =
    "Are you sure that you want to permanently delete all the items in the Recycle Bin?";

/// Conflict cards show a file's date, but a missing/unreadable version has no timestamp to offer.
fn fmt_mtime(ft: u64) -> String {
    if ft == 0 {
        "\u{2014}".to_string()
    } else {
        crate::platform::format_date(ft)
    }
}

impl App {
    fn hit(&mut self, r: Rect, h: Hit) {
        if let Some(band) = self.hit_band {
            if !band.intersects(&r) {
                return;
            }
        }
        self.hits.push((r, h));
    }

    pub fn hit_test(&self, x: f32, y: f32) -> Hit {
        self.hits
            .iter()
            .rev()
            .find(|(r, _)| r.contains(x, y))
            .map(|(_, h)| *h)
            .unwrap_or(Hit::None)
    }

    fn button_bg(&self, s: &mut Scene, r: Rect, h: Hit) {
        if self.hover == h {
            let pressed = matches!(self.drag, Drag::Button(p) if p == h);
            s.round(
                r,
                HQ,
                if pressed {
                    self.theme.pressed
                } else {
                    self.theme.hover
                },
            );
        }
    }

    pub fn paint(&mut self, s: &mut Scene, m: &dyn Measure) {
        s.clear();
        self.hits.clear();
        let (w, h) = self.size;
        if w <= 0.0 || h <= 0.0 {
            return;
        }
        let th = self.theme.clone();
        // Chrome (transparent over Mica), toolbar surface, content surface.
        s.fill(Rect::new(0.0, 0.0, w, TAB_H), th.chrome);
        s.fill(Rect::new(0.0, TAB_H, w, TOOLBAR_B), th.toolbar);
        s.fill(Rect::new(0.0, TOOLBAR_B, w, h), th.content);
        self.paint_tabs(s, m, w);
        self.paint_address(s, m, w);
        self.paint_commands(s, m, w);
        s.line(0.0, TOOLBAR_B - 0.5, w, TOOLBAR_B - 0.5, 1.0, th.divider);
        let body = Rect::new(0.0, TOOLBAR_B, w, (h - STATUS_H).max(TOOLBAR_B));
        let nav_w = self
            .cfg
            .nav_width
            .clamp(NAV_MIN, (w * 0.6).max(NAV_MIN))
            .min(w);
        self.paint_nav(s, m, Rect::new(0.0, body.t, nav_w, body.b));
        s.line(nav_w + 0.5, body.t, nav_w + 0.5, body.b, 1.0, th.divider);
        self.hit(
            Rect::new(nav_w - 3.0, body.t, nav_w + 4.0, body.b),
            Hit::NavSplitter,
        );
        let files = Rect::new((nav_w + 1.0).min(w), body.t, w, body.b);
        if self.cfg.show_preview && files.w() > super::preview_pane::MIN_W + 40.0 {
            let pw = self
                .cfg
                .preview_width
                .clamp(
                    super::preview_pane::MIN_W,
                    (files.w() - 240.0).max(super::preview_pane::MIN_W),
                )
                .min(files.w());
            self.paint_files(
                s,
                m,
                Rect::new(files.l, files.t, (files.r - pw).max(files.l), files.b),
            );
            self.paint_preview(
                s,
                Rect::new((files.r - pw).max(files.l), files.t, files.r, files.b),
            );
        } else {
            self.geo.preview = Rect::default();
            self.paint_files(s, m, files);
        }
        self.sync_preview_closed();
        self.paint_status(s, m, Rect::new(0.0, (h - STATUS_H).max(0.0), w, h));
        if self.settings_alpha > 0.008 || self.settings_open {
            self.paint_settings_modal(s, m, w, h);
        }
        if self.lightbox.alpha > 0.008 || self.lightbox.open {
            self.paint_lightbox(s, m, w, h);
        }
        if self.ctx_menu.is_some() {
            self.paint_context_menu(s, m, w, h);
        }
        if !self.jobs.is_empty() || self.active_conflict.is_some() {
            self.paint_jobs_popup(s, m, w, h);
        }
        if self.active_locked.is_some() {
            self.paint_locked_card(s, m, w, h);
            return;
        }
        if self.rename_ask.is_some() {
            self.paint_rename_ask(s, m, w, h);
            return;
        }
        if self.confirm_del.is_some() {
            self.paint_del_warning(s, m, w, h);
            return;
        }
        if self.confirm_ext.is_some() {
            self.paint_ext_warning(s, m, w, h);
        }
        // Always paint window caption buttons LAST so Close/Min/Max work even above modals/lightbox.
        self.paint_caption(s, w);
        // Smooth fade-in veil during window open/restore (zero white flash, 144fps settle).
        if self.open_anim < 0.995 {
            let eased = 1.0 - (1.0 - self.open_anim.clamp(0.0, 1.0)).powi(3);
            s.fill(
                Rect::new(0.0, 0.0, w, h),
                th.content.with_alpha((1.0 - eased) * 0.92),
            );
        }
        if let Some((text, x, y)) = self.tooltip.clone() {
            let tw = m.text_width(&text, Font::Small) + 16.0;
            let r = Rect::xywh(x.min(w - tw - 4.0), y, tw, 26.0);
            s.round(r.offset(0.0, 1.0), HQ, rgba(0, 0, 0, 0.12));
            s.round(
                r,
                HQ,
                if th.dark {
                    rgba(43, 43, 43, 1.0)
                } else {
                    rgba(249, 249, 249, 1.0)
                },
            );
            s.stroke(r, HQ, 1.0, th.divider);
            s.text(r, text, Font::Small, th.text, Align::Center);
        }
    }

    // ---- tab strip ----------------------------------------------------------------------------

    fn paint_tabs(&mut self, s: &mut Scene, m: &dyn Measure, w: f32) {
        let th = self.theme.clone();
        let fg = if self.window_active {
            th.text
        } else {
            th.text_dim
        };
        let n = self.tabs.len().max(1);
        let avail = (w - CAPTION_W * 3.0 - 8.0 - 40.0 - 40.0).max(TAB_MIN_W);
        let tw = (avail / n as f32).clamp(TAB_MIN_W, TAB_MAX_W);
        let mut x = 8.0;
        self.geo.tab_rects.clear();
        for i in 0..n {
            let r = Rect::new(x, TAB_TOP, x + tw, TAB_H);
            self.geo.tab_rects.push(r);
            let active = i == self.active;
            if active {
                // Selected tab merges into the toolbar below it.
                s.round(Rect::new(r.l, r.t, r.r, r.b + 8.0), 8.0, th.toolbar);
                s.fill(Rect::new(r.l, r.b - 1.0, r.r, r.b + 1.0), th.toolbar);
            } else {
                if self.hover == Hit::Tab(i) || self.hover == Hit::TabClose(i) {
                    s.round(
                        r.inset(2.0, 4.0).offset(0.0, -2.0),
                        HQ,
                        th.tab_inactive_hover,
                    );
                } else if i + 1 != self.active && i + 1 < n {
                    s.line(
                        r.r - 0.5,
                        r.t + 10.0,
                        r.r - 0.5,
                        r.b - 10.0,
                        1.0,
                        th.divider,
                    );
                }
            }
            self.hit(r, Hit::Tab(i));
            let icon = self.tabs[i].icon;
            let ir = Rect::xywh(r.l + 12.0, r.cy() - 8.0, 16.0, 16.0);
            if self.tabs[i].loc == Location::Gallery {
                s.glyph(ir, glyph::GALLERY, Font::Icon14, th.accent);
            } else if self.tabs[i].loc == Location::RecycleBin {
                s.glyph(ir, glyph::DELETE, Font::Icon14, fg);
            } else if icon >= 0 {
                let key = self.icon_key(icon, 16.0);
                s.image(ir, key, 1.0);
            } else {
                s.glyph(ir, glyph::SEARCH, Font::Icon12, fg);
            }
            let close = Rect::xywh(r.r - 34.0, r.cy() - 13.0, 28.0, 26.0);
            let title = self.tabs[i].title();
            s.text(
                Rect::new(r.l + 36.0, r.t, close.l - 2.0, r.b),
                title,
                Font::Ui,
                fg,
                Align::Left,
            );
            if active || self.hover == Hit::Tab(i) || self.hover == Hit::TabClose(i) {
                self.button_bg(s, close, Hit::TabClose(i));
                s.glyph(close, glyph::CANCEL, Font::Icon10, fg);
                self.hit(close, Hit::TabClose(i));
            }
            x += tw;
        }
        let plus = Rect::xywh(x + 4.0, TAB_TOP + 2.0, 36.0, 28.0);
        self.button_bg(s, plus, Hit::NewTab);
        s.glyph(plus, glyph::ADD, Font::Icon12, fg);
        self.hit(plus, Hit::NewTab);
        let _ = m;
    }

    fn paint_caption(&mut self, s: &mut Scene, w: f32) {
        let th = &self.theme;
        let fg = if self.window_active {
            th.text
        } else {
            th.text_dim
        };
        // HTMINBUTTON = 8, HTMAXBUTTON = 9, HTCLOSE = 20
        let buttons = [
            (8u32, glyph::MIN, 3.0),
            (
                9u32,
                if self.maximized {
                    glyph::RESTORE
                } else {
                    glyph::MAX
                },
                2.0,
            ),
            (20u32, glyph::CLOSE, 1.0),
        ];
        let mut hits = Vec::new();
        for (code, g, slot) in buttons {
            let r = Rect::new(
                w - CAPTION_W * slot,
                0.0,
                w - CAPTION_W * (slot - 1.0),
                TAB_H,
            );
            let hot = self.caption_hover == code;
            let pressed = hot && self.caption_pressed == code;
            let close = code == 20 && !th.high_contrast;
            if hot {
                let fill = if close {
                    rgba(196, 43, 28, if pressed { 0.9 } else { 1.0 })
                } else if pressed {
                    th.pressed
                } else {
                    th.hover
                };
                s.fill(r, fill);
            }
            let color = if hot && close {
                rgba(255, 255, 255, 1.0)
            } else {
                fg
            };
            s.glyph(r, g, Font::Icon10, color);
            hits.push((r, Hit::Caption(code)));
        }
        self.hits.extend(hits);
    }

    // ---- address row --------------------------------------------------------------------------

    fn paint_address(&mut self, s: &mut Scene, m: &dyn Measure, w: f32) {
        let th = self.theme.clone();
        let y = TAB_H + (ADDR_H - BUTTON) / 2.0;
        let t = self.tab();
        let nav = [
            (Hit::Back, glyph::BACK, !t.back.is_empty()),
            (Hit::Forward, glyph::FORWARD, !t.fwd.is_empty()),
            (Hit::Up, glyph::UP, t.loc.parent().is_some()),
            (Hit::Refresh, glyph::REFRESH, true),
        ];
        let mut x = 8.0;
        for (hit, g, enabled) in nav {
            let r = Rect::xywh(x, y, 40.0, BUTTON);
            if enabled {
                self.button_bg(s, r, hit);
                self.hit(r, hit);
            }
            s.glyph(
                r,
                g,
                Font::Icon14,
                if enabled { th.text } else { th.text_disabled },
            );
            x += 40.0;
        }
        let search_w = (w * 0.25).clamp(160.0, 340.0);
        let addr = Rect::new(x + 8.0, y, w - search_w - 20.0, y + BUTTON);
        let search = Rect::new(addr.r + 8.0, y, w - 12.0, y + BUTTON);
        self.geo.address = addr;
        self.geo.search = search;
        let editing = self.address.is_some();
        self.field_bg(s, addr, editing && self.focus == Focus::Address);
        self.hit(addr, Hit::Address);
        if editing {
            let tr = Rect::new(addr.l + 10.0, addr.t, addr.r - 8.0, addr.b);
            self.geo.address_text = tr;
            let caret = self.caret_on && self.focus == Focus::Address;
            let focused = self.focus == Focus::Address;
            if let Some(f) = self.address.as_mut() {
                f.paint(s, tr, m, Font::Ui, &th, focused, caret);
            }
        } else {
            self.paint_crumbs(s, m, addr);
        }
        // Search box with quick Folder / All Drives scope toggle.
        let focused = self.focus == Focus::Search;
        self.field_bg(s, search, focused);
        self.hit(search, Hit::Search);
        let scope_label = if self.cfg.search_all_drives {
            "All"
        } else {
            "Folder"
        };
        let scope_w = m.text_width(scope_label, Font::Small) + 14.0;
        let scope_r = Rect::xywh(
            search.r - 32.0 - scope_w - 2.0,
            search.t + 5.0,
            scope_w,
            BUTTON - 10.0,
        );
        let scope_bg = if self.cfg.search_all_drives {
            th.accent.with_alpha(0.22)
        } else if self.hover == Hit::SearchScope {
            th.hover
        } else {
            th.item_hover.with_alpha(0.55)
        };
        s.round(scope_r, 3.0, scope_bg);
        if self.cfg.search_all_drives {
            s.stroke(scope_r, 3.0, 1.0, th.accent.with_alpha(0.5));
        }
        let scope_fg = if self.cfg.search_all_drives {
            th.accent
        } else {
            th.text_dim
        };
        s.text(scope_r, scope_label, Font::Small, scope_fg, Align::Center);
        self.hit(scope_r, Hit::SearchScope);

        let tr = Rect::new(search.l + 10.0, search.t, scope_r.l - 4.0, search.b);
        self.geo.search_text = tr;
        if self.search.text.is_empty() && !focused {
            let base = self.tab().loc.base().map(folder_name);
            let hint = if self.cfg.search_all_drives {
                "Search all drives".to_string()
            } else {
                match (&self.tab().loc, base) {
                    (Location::ThisPc, _) => "Search This PC".to_string(),
                    (Location::Shell(p), _) => {
                        format!("Search {}", crate::shell::shell_display_name(p))
                    }
                    (Location::Gallery, _) => "Search Gallery".to_string(),
                    (_, Some(n)) => format!("Search {n}"),
                    _ => "Search".to_string(),
                }
            };
            s.text(tr, hint, Font::Ui, th.text_dim, Align::Left);
        } else {
            let caret = self.caret_on && focused;
            let mut f = std::mem::take(&mut self.search);
            f.paint(s, tr, m, Font::Ui, &th, focused, caret);
            self.search = f;
        }
        let icon = Rect::xywh(search.r - 32.0, search.t + 2.0, 28.0, BUTTON - 4.0);
        if self.search.text.is_empty() {
            s.glyph(icon, glyph::SEARCH, Font::Icon12, th.text_dim);
        } else {
            self.button_bg(s, icon, Hit::SearchClear);
            s.glyph(icon, glyph::CANCEL, Font::Icon10, th.text_dim);
            self.hit(icon, Hit::SearchClear);
        }
    }

    fn field_bg(&self, s: &mut Scene, r: Rect, focused: bool) {
        let th = &self.theme;
        s.round(r, HQ, th.field);
        s.stroke(r, HQ, 1.0, th.field_border);
        if focused {
            // Fluent text box: accent underline when focused.
            s.clip(Rect::new(r.l, r.b - 2.0, r.r, r.b));
            s.round(r, HQ, th.field_focus);
            s.unclip();
        }
    }

    fn crumbs(&self) -> Vec<(Location, String)> {
        if self.tab().loc == Location::Gallery {
            return vec![(Location::Gallery, "Gallery".to_string())];
        }
        if self.tab().loc == Location::RecycleBin {
            return vec![(Location::RecycleBin, "Recycle Bin".to_string())];
        }
        if let Location::Zip { path, prefix } = &self.tab().loc {
            let mut out = vec![(Location::ThisPc, "This PC".to_string())];
            if let Some(parent) = path.parent() {
                let mut chain: Vec<std::path::PathBuf> =
                    parent.ancestors().map(|p| p.to_path_buf()).collect();
                chain.reverse();
                for p in chain {
                    if !p.as_os_str().is_empty() {
                        out.push((Location::Folder(p.clone()), folder_name(&p)));
                    }
                }
            }
            out.push((
                Location::Zip {
                    path: path.clone(),
                    prefix: String::new(),
                },
                folder_name(path),
            ));
            let mut acc = String::new();
            for part in prefix.split('/').filter(|s| !s.is_empty()) {
                if !acc.is_empty() {
                    acc.push('/');
                }
                acc.push_str(part);
                out.push((
                    Location::Zip {
                        path: path.clone(),
                        prefix: acc.clone(),
                    },
                    part.to_string(),
                ));
            }
            return out;
        }
        if let Location::Shell(p) = &self.tab().loc {
            let mut out = vec![
                (Location::ThisPc, String::new()),
                (Location::ThisPc, "This PC".to_string()),
            ];
            for (anc, name) in crate::shell::shell_ancestors(p) {
                out.push((Location::Shell(anc), name));
            }
            return out;
        }
        let mut out = vec![(Location::ThisPc, String::new())];
        let path = match &self.tab().loc {
            Location::ThisPc => return vec![(Location::ThisPc, "This PC".to_string())],
            Location::Gallery
            | Location::RecycleBin
            | Location::Zip { .. }
            | Location::Shell(_) => return out,
            Location::Folder(p) => p.clone(),
            Location::Search { root, .. } => root.clone(),
        };
        let is_unc = path.to_string_lossy().starts_with(r"\\");
        if is_unc {
            out.clear();
        }
        // Windows 11 Explorer-style breadcrumb:
        // - Known user folders (Downloads, Documents, Pictures...) -> `[PC icon] > Downloads > ...`
        // - Normal filesystem paths (C:\Users\...\AppData\Local\NVIDIA) -> `[PC icon] > This PC > OS (C:) > Users > ...`
        let known_roots: [Option<std::path::PathBuf>; 6] = [
            crate::platform::known_folder(&windows::Win32::UI::Shell::FOLDERID_Downloads),
            crate::platform::known_folder(&windows::Win32::UI::Shell::FOLDERID_Documents),
            crate::platform::known_folder(&windows::Win32::UI::Shell::FOLDERID_Desktop),
            crate::platform::known_folder(&windows::Win32::UI::Shell::FOLDERID_Pictures),
            crate::platform::known_folder(&windows::Win32::UI::Shell::FOLDERID_Videos),
            crate::platform::known_folder(&windows::Win32::UI::Shell::FOLDERID_Music),
        ];
        let path_key = crate::platform::folder_key(&path);
        let matched_known = if !is_unc {
            known_roots.iter().flatten().find(|k| {
                let kk = crate::platform::folder_key(k);
                path_key == kk || path_key.starts_with(&format!("{kk}\\"))
            })
        } else {
            None
        };
        if let Some(root) = matched_known {
            let mut chain: Vec<std::path::PathBuf> = Vec::new();
            let mut cur = path.as_path();
            loop {
                chain.push(cur.to_path_buf());
                if crate::platform::folder_key(cur) == crate::platform::folder_key(root) {
                    break;
                }
                match cur.parent() {
                    Some(p) => cur = p,
                    None => break,
                }
            }
            chain.reverse();
            for p in chain {
                out.push((Location::Folder(p.clone()), folder_name(&p)));
            }
        } else {
            if !is_unc {
                out.push((Location::ThisPc, "This PC".to_string()));
            }
            let mut chain: Vec<std::path::PathBuf> =
                path.ancestors().map(|p| p.to_path_buf()).collect();
            chain.reverse();
            for p in chain {
                if p.as_os_str().is_empty() {
                    continue;
                }
                // UNC: skip the bare "\\server" ancestor; "\\server\share" is the root.
                let s = p.to_string_lossy();
                if s.starts_with(r"\\") && s.trim_end_matches('\\').matches('\\').count() < 3 {
                    continue;
                }
                out.push((Location::Folder(p.clone()), folder_name(&p)));
            }
        }
        if let Location::Search { root, .. } = &self.tab().loc {
            out.push((
                self.tab().loc.clone(),
                format!("Search Results in {}", folder_name(root)),
            ));
        }
        out
    }

    fn paint_crumbs(&mut self, s: &mut Scene, m: &dyn Measure, addr: Rect) {
        let th = self.theme.clone();
        let crumbs = self.crumbs();
        let h = 24.0;
        let y = addr.cy() - h / 2.0;
        let icon = self.tab().icon;
        let leading_empty = crumbs.first().is_some_and(|(_, l)| l.is_empty());
        let ir = Rect::xywh(addr.l + 8.0, addr.cy() - 8.0, 16.0, 16.0);
        if self.tab().loc == Location::Gallery {
            s.glyph(ir, glyph::GALLERY, Font::Icon14, th.accent);
        } else if self.tab().loc == Location::RecycleBin {
            s.glyph(ir, glyph::DELETE, Font::Icon14, th.text);
        } else if leading_empty {
            // Windows 11 style: leading PC monitor icon is clickable straight to This PC!
            let btn = Rect::xywh(addr.l + 4.0, y, 26.0, h);
            self.button_bg(s, btn, Hit::Crumb(0));
            s.glyph(btn, '\u{E7F4}', Font::Icon14, th.text_dim);
            self.hit(btn, Hit::Crumb(0));
        } else if icon >= 0 {
            let key = self.icon_key(icon, 16.0);
            s.image(ir, key, 1.0);
        } else {
            s.glyph(ir, glyph::SEARCH, Font::Icon12, th.text);
        }
        let chev_w = 22.0;
        let mut start = ir.r + 6.0;
        let mut first = if leading_empty { 1 } else { 0 };
        self.geo.crumbs = crumbs.iter().map(|(l, _)| l.clone()).collect();
        self.geo.crumb_rects = vec![Rect::default(); crumbs.len()];
        if leading_empty {
            start = addr.l + 30.0;
            let chev0 = Rect::xywh(start, y, chev_w, h);
            self.button_bg(s, chev0, Hit::CrumbChevron(0));
            s.glyph(chev0, glyph::CHEVRON_R, Font::Icon8, th.text_dim);
            self.hit(chev0, Hit::CrumbChevron(0));
            self.geo.crumb_rects[0] = Rect::xywh(addr.l + 4.0, y, 26.0, h);
            start = chev0.r + 2.0;
        }
        let widths: Vec<f32> = crumbs
            .iter()
            .map(|(_, l)| (m.text_width(l, Font::Ui) + 18.0).ceil())
            .collect();
        let avail = addr.r - 8.0 - start;
        let min_first = first;
        let total = |from: usize| -> f32 {
            widths[from..].iter().sum::<f32>() + chev_w * (crumbs.len() - from) as f32
        };
        while first + 1 < crumbs.len()
            && total(first) + if first > min_first { 28.0 } else { 0.0 } > avail
        {
            first += 1;
        }
        self.geo.crumb_hidden = crumbs[min_first..first]
            .iter()
            .map(|(l, _)| l.clone())
            .collect();
        let mut x = start;
        if first > min_first {
            let r = Rect::xywh(x, y, 26.0, h);
            self.button_bg(s, r, Hit::CrumbOverflow);
            s.text(r, "\u{00AB}", Font::Ui, th.text, Align::Center);
            self.hit(r, Hit::CrumbOverflow);
            x += 28.0;
        }
        if crumbs.is_empty() {
            self.geo.crumbs.clear();
            self.geo.crumb_rects.clear();
            self.geo.crumb_hidden.clear();
            return;
        }
        let last = crumbs.len() - 1;
        for i in first..crumbs.len() {
            let cr = Rect::xywh(x, y, widths[i].min(addr.r - 8.0 - x).max(0.0), h);
            self.geo.crumb_rects[i] = cr;
            self.button_bg(s, cr, Hit::Crumb(i));
            // Generous inner rect (+6px slack beyond measured text width) so DirectWrite never
            // prematurely truncates short crumbs like "OS (C:)" or "Users".
            s.text(
                Rect::new(cr.l + 6.0, cr.t, (cr.r - 2.0).max(cr.l + 6.0), cr.b),
                crumbs[i].1.clone(),
                Font::Ui,
                th.text,
                Align::Left,
            );
            self.hit(cr, Hit::Crumb(i));
            x = cr.r;
            if i < last
                || matches!(
                    crumbs[i].0,
                    Location::Folder(_) | Location::ThisPc | Location::Shell(_)
                )
            {
                let chev = Rect::xywh(x, y, chev_w, h);
                if chev.r <= addr.r - 4.0 {
                    self.button_bg(s, chev, Hit::CrumbChevron(i));
                    s.glyph(chev, glyph::CHEVRON_R, Font::Icon8, th.text_dim);
                    self.hit(chev, Hit::CrumbChevron(i));
                }
                x += chev_w;
            }
        }
    }

    // ---- command bar --------------------------------------------------------------------------

    fn paint_commands(&mut self, s: &mut Scene, m: &dyn Measure, w: f32) {
        let th = self.theme.clone();
        let y = TAB_H + ADDR_H + (CMD_H - BUTTON) / 2.0;
        let t = self.tab();
        let has_sel = t.selection_count() > 0;
        let shell_writable = t.shell_writable();
        let can_write_dir = t.loc.base().is_some() || shell_writable;
        let is_virtual_real = matches!(t.loc, Location::Gallery | Location::Search { .. });
        let all_drives = has_sel && t.loc == Location::ThisPc;
        let sel_drive = has_sel && t.selection_has_drive();
        let is_zip = matches!(t.loc, Location::Zip { .. });
        let can_modify_sel =
            has_sel && !all_drives && !sel_drive && !is_zip && (can_write_dir || is_virtual_real);
        let can_copy_sel = has_sel && !all_drives && !sel_drive && !is_zip;
        let one = t.selection_count() == 1;
        let searching = matches!(t.loc, Location::Search { .. });
        let in_trash = t.loc == Location::RecycleBin;
        type CmdBtn<'a> = (Cmd, char, Option<&'a str>, bool, bool);
        let mut items: Vec<Option<CmdBtn<'_>>> = if in_trash {
            vec![
                Some((
                    Cmd::Restore,
                    glyph::REFRESH,
                    Some("Restore"),
                    false,
                    has_sel,
                )),
                Some((Cmd::Delete, glyph::DELETE, Some("Delete"), false, has_sel)),
                None,
                Some((
                    Cmd::EmptyTrash,
                    glyph::DELETE,
                    Some("Empty Recycle Bin"),
                    false,
                    !t.entries.is_empty(),
                )),
                None,
                Some((Cmd::Sort, glyph::SORT, Some("Sort"), true, true)),
                Some((Cmd::View, glyph::VIEW, Some("View"), true, true)),
            ]
        } else if is_zip {
            // Full editable ZIP toolbar: New, Cut, Copy, Paste, Rename, Delete, Extract all, Sort, View!
            let can_paste_zip = crate::shell::clipboard_has_files();
            vec![
                Some((Cmd::New, glyph::ADD, Some("New"), true, true)),
                None,
                Some((Cmd::Cut, glyph::CUT, None, false, has_sel)),
                Some((Cmd::Copy, glyph::COPY, None, false, has_sel)),
                Some((Cmd::Paste, glyph::PASTE, None, false, can_paste_zip)),
                Some((Cmd::Rename, glyph::RENAME, None, false, one)),
                Some((Cmd::Delete, glyph::DELETE, None, false, has_sel)),
                None,
                Some((
                    Cmd::ExtractAll,
                    '\u{F012}',
                    Some("Extract all"),
                    false,
                    true,
                )),
                None,
                Some((Cmd::Sort, glyph::SORT, Some("Sort"), true, true)),
                Some((Cmd::View, glyph::VIEW, Some("View"), true, true)),
            ]
        } else {
            vec![
                Some((Cmd::New, glyph::ADD, Some("New"), true, can_write_dir)),
                None,
                Some((Cmd::Cut, glyph::CUT, None, false, can_modify_sel)),
                Some((Cmd::Copy, glyph::COPY, None, false, can_copy_sel)),
                Some((
                    Cmd::Paste,
                    glyph::PASTE,
                    None,
                    false,
                    can_write_dir && crate::shell::clipboard_has_any_items(),
                )),
                Some((
                    Cmd::Rename,
                    glyph::RENAME,
                    None,
                    false,
                    one && can_modify_sel,
                )),
                Some((Cmd::Delete, glyph::DELETE, None, false, can_modify_sel)),
                None,
                Some((Cmd::Sort, glyph::SORT, Some("Sort"), true, true)),
                Some((Cmd::View, glyph::VIEW, Some("View"), true, true)),
            ]
        };
        if searching {
            items.push(None);
            items.push(Some((
                Cmd::SearchOptions,
                glyph::SEARCH_OPTIONS,
                Some("Search options"),
                true,
                true,
            )));
            items.push(Some((
                Cmd::CloseSearch,
                glyph::CANCEL,
                Some("Close search"),
                false,
                true,
            )));
            items.push(None);
        }
        items.push(Some((Cmd::More, glyph::MORE, None, false, true)));
        let mut x = 12.0;
        self.geo.cmds.clear();
        for item in items {
            let Some((cmd, g, label, dropdown, enabled)) = item else {
                s.line(x + 4.5, y + 6.0, x + 4.5, y + BUTTON - 6.0, 1.0, th.divider);
                x += 10.0;
                continue;
            };
            let mut bw = 40.0;
            if let Some(l) = label {
                bw = 12.0 + 16.0 + 8.0 + m.text_width(l, Font::Ui) + 10.0;
                if dropdown {
                    bw += 16.0;
                }
            }
            if x + bw > w - 12.0 {
                break;
            }
            let r = Rect::xywh(x, y, bw, BUTTON);
            let hit = Hit::Command(cmd);
            let fg = if enabled { th.text } else { th.text_disabled };
            if enabled {
                self.button_bg(s, r, hit);
                self.hit(r, hit);
            }
            if let Some(l) = label {
                let icon_color = if cmd == Cmd::New && enabled {
                    th.accent
                } else {
                    fg
                };
                s.glyph(
                    Rect::xywh(r.l + 10.0, r.t, 16.0, BUTTON),
                    g,
                    Font::Icon16,
                    icon_color,
                );
                s.text(
                    Rect::new(r.l + 34.0, r.t, r.r, r.b),
                    l,
                    Font::Ui,
                    fg,
                    Align::Left,
                );
                if dropdown {
                    s.glyph(
                        Rect::xywh(r.r - 22.0, r.t, 16.0, BUTTON),
                        glyph::CHEVRON_D,
                        Font::Icon8,
                        fg,
                    );
                }
            } else {
                s.glyph(r, g, Font::Icon16, fg);
            }
            self.geo.cmds.push((cmd, r));
            x += bw + 2.0;
        }
        // Right side: Settings button + Preview pane toggle (+ thumbnail size slider in Gallery).
        let label = "Preview";
        let bw = 12.0 + 16.0 + 8.0 + m.text_width(label, Font::Ui) + 12.0;
        let pr = Rect::xywh(w - 12.0 - bw, y, bw, BUTTON);
        let sr = Rect::xywh(pr.l - 38.0, y, 34.0, BUTTON);
        let mut right_edge = w - 12.0;
        if pr.l > x + 8.0 {
            let hit = Hit::Command(Cmd::Preview);
            if self.cfg.show_preview {
                s.round(pr, HQ, th.item_sel);
            }
            self.button_bg(s, pr, hit);
            s.glyph(
                Rect::xywh(pr.l + 10.0, pr.t, 16.0, BUTTON),
                glyph::PREVIEW,
                Font::Icon16,
                th.text,
            );
            s.text(
                Rect::new(pr.l + 34.0, pr.t, pr.r, pr.b),
                label,
                Font::Ui,
                th.text,
                Align::Left,
            );
            self.hit(pr, hit);
            self.geo.cmds.push((Cmd::Preview, pr));
            right_edge = pr.l - 4.0;
        }
        if sr.l > x + 8.0 {
            let hit = Hit::Command(Cmd::Settings);
            if self.settings_open {
                s.round(sr, HQ, th.item_sel);
            }
            self.button_bg(s, sr, hit);
            s.glyph(sr, glyph::SETTINGS, Font::Icon16, th.text);
            self.hit(sr, hit);
            self.geo.cmds.push((Cmd::Settings, sr));
            right_edge = sr.l - 8.0;
        }
        if self.tab().loc == Location::Gallery && right_edge > x + 160.0 {
            let slider_w = 120.0;
            let sx = right_edge - slider_w - 10.0;
            let label_r = Rect::new(sx - 44.0, y, sx - 6.0, y + BUTTON);
            s.text(
                label_r,
                format!("{}px", self.cfg.gallery_thumb_size.round() as i32),
                Font::Small,
                th.text_dim,
                Align::Right,
            );
            let sr = Rect::xywh(sx, y + (BUTTON - 16.0) / 2.0, slider_w, 16.0);
            self.geo.gallery_slider = sr;
            let t = ((self.cfg.gallery_thumb_size - 80.0) / (320.0 - 80.0)).clamp(0.0, 1.0);
            let track_y = sr.cy() - 2.0;
            let track = Rect::xywh(sr.l, track_y, sr.w(), 4.0);
            s.round(track, 2.0, th.divider.with_alpha(2.0));
            s.round(Rect::xywh(sr.l, track_y, sr.w() * t, 4.0), 2.0, th.accent);
            let tx = sr.l + sr.w() * t;
            let thumb = Rect::xywh(tx - 6.0, sr.cy() - 6.0, 12.0, 12.0);
            s.round(thumb, 6.0, th.accent);
            s.stroke(thumb, 6.0, 1.5, th.toolbar);
            self.hit(sr.inset(-4.0, -4.0), Hit::GallerySlider);
        } else {
            self.geo.gallery_slider = Rect::default();
        }
    }

    // ---- navigation pane ----------------------------------------------------------------------

    fn paint_nav(&mut self, s: &mut Scene, m: &dyn Measure, area: Rect) {
        let th = self.theme.clone();
        self.geo.nav = area;
        self.hit(area, Hit::NavArea);
        let rh = nav_row_h(self.cfg.compact);
        let gap = 12.0;
        let content: f32 = 8.0
            + self
                .nav
                .rows
                .iter()
                .map(|r| rh + if r.gap { gap } else { 0.0 })
                .sum::<f32>()
            + 8.0;
        let max = (content - area.h()).max(0.0);
        self.nav.scroll = self.nav.scroll.clamp(0.0, max);
        self.nav.scroll_target = self.nav.scroll_target.clamp(0.0, max);
        let cur = self.tab().loc.clone();
        s.clip(area);
        let mut y = area.t + 8.0 - self.nav.scroll;
        let drop = self.drop_target.clone();
        for i in 0..self.nav.rows.len() {
            let row = self.nav.rows[i].clone();
            if row.gap {
                let ly = y + gap / 2.0;
                s.line(area.l + 12.0, ly, area.r - 12.0, ly, 1.0, th.divider);
                y += gap;
            }
            let r = Rect::new(area.l + 4.0, y, area.r - 4.0, y + rh);
            y += rh;
            if r.b < area.t || r.t > area.b {
                continue;
            }
            let selected = row.loc == cur;
            let dropping = matches!((&row.loc, &drop), (Location::Folder(p), Some(d)) if p == d);
            let hovered = self.hover == Hit::Nav(i) || self.hover == Hit::NavExpand(i);
            if selected || dropping {
                s.round(
                    r,
                    HQ,
                    if hovered {
                        th.item_sel_hover
                    } else {
                        th.item_sel
                    },
                );
            } else if hovered {
                s.round(r, HQ, th.item_hover);
            }
            let visible = r.intersect(&area);
            if !visible.is_empty() {
                self.hit(visible, Hit::Nav(i));
            }
            let x = r.l + 4.0 + row.depth as f32 * 16.0;
            let chev = Rect::xywh(x, r.t, 16.0, rh);
            if row.expandable {
                let g = if row.expanded {
                    glyph::CHEVRON_D
                } else {
                    glyph::CHEVRON_R
                };
                s.glyph(chev, g, Font::Icon8, th.text_dim);
                let visible = chev.intersect(&area);
                if !visible.is_empty() {
                    self.hit(visible, Hit::NavExpand(i));
                }
            }
            let fg = if selected { th.item_sel_text } else { th.text };
            let ir = Rect::xywh(chev.r + 4.0, r.cy() - 8.0, 16.0, 16.0);
            if row.loc == Location::Gallery {
                s.glyph(ir, glyph::GALLERY, Font::Icon14, th.accent);
            } else if row.loc == Location::RecycleBin {
                s.glyph(ir, glyph::DELETE, Font::Icon14, fg);
            } else {
                let key = self.icon_key(row.icon, 16.0);
                s.image(ir, key, 1.0);
            }
            let text_r = if row.pinned { r.r - 28.0 } else { r.r - 4.0 };
            s.text(
                Rect::new(ir.r + 8.0, r.t, text_r, r.b),
                row.label.clone(),
                Font::Ui,
                fg,
                Align::Left,
            );
            if row.pinned {
                s.glyph(
                    Rect::xywh(r.r - 26.0, r.t, 20.0, rh),
                    glyph::PIN,
                    Font::Icon10,
                    th.text_dim,
                );
            }
        }
        s.unclip();
        // Overlay scrollbar.
        if max > 0.0 {
            let track = Rect::new(area.r - SCROLL_W, area.t + 2.0, area.r, area.b - 2.0);
            let thumb_h = (area.h() / content * track.h()).max(24.0);
            let ty = track.t + (track.h() - thumb_h) * (self.nav.scroll / max);
            let thumb = Rect::new(track.l, ty, track.r, ty + thumb_h);
            self.geo.nav_track = track;
            self.geo.nav_thumb = thumb;
            let hot = track.contains(self.mouse.0, self.mouse.1)
                || matches!(self.drag, Drag::Thumb { nav: true, .. });
            self.paint_scrollbar(s, track, thumb, hot, false);
            self.hit(thumb, Hit::NavScrollThumb);
        } else {
            self.geo.nav_track = Rect::default();
        }
        let _ = m;
    }

    fn paint_scrollbar(
        &self,
        s: &mut Scene,
        track: Rect,
        thumb: Rect,
        hot: bool,
        horizontal: bool,
    ) {
        let th = &self.theme;
        if hot {
            s.round(track, HQ, th.content.with_alpha(0.9));
            let t = if horizontal {
                thumb.inset(0.0, 3.0)
            } else {
                thumb.inset(3.0, 0.0)
            };
            s.round(t, 3.0, th.scroll);
        } else {
            let t = if horizontal {
                Rect::new(thumb.l, thumb.b - 4.0, thumb.r, thumb.b - 2.0)
            } else {
                Rect::new(thumb.r - 4.0, thumb.t, thumb.r - 2.0, thumb.b)
            };
            s.round(t, 1.0, th.scroll.with_alpha(0.8));
        }
    }

    // ---- items --------------------------------------------------------------------------------

    fn paint_files(&mut self, s: &mut Scene, m: &dyn Measure, area: Rect) {
        if self.tab().loc == Location::Gallery {
            self.paint_gallery(s, m, area);
            return;
        }
        let th = self.theme.clone();
        self.geo.files = area;
        let mode = self.tab().view.mode;
        let details = mode == ViewMode::Details;
        let items_area = if details {
            Rect::new(area.l, area.t + HEADER_H, area.r, area.b)
        } else {
            area
        };
        self.geo.items = Rect::new(items_area.l, items_area.t, items_area.r, items_area.b);
        self.hit(items_area, Hit::Items);
        self.clamp_scroll();
        let g = self.grid();
        let scroll = self.tab().scroll;

        if details {
            self.paint_header(s, Rect::new(area.l, area.t, area.r, area.t + HEADER_H));
        }
        s.clip(items_area);
        let t = self.tab();
        if t.order.is_empty() {
            let msg = if t.loading {
                (t.load_started.elapsed().as_millis() > 200).then_some("Working on it...")
            } else if let Some(e) = &t.error {
                Some(e.as_str())
            } else if matches!(t.loc, Location::Search { .. }) {
                Some("No items match your search.")
            } else {
                Some("This folder is empty.")
            };
            if let Some(msg) = msg {
                s.text(
                    Rect::new(
                        items_area.l + 16.0,
                        items_area.t + 12.0,
                        items_area.r - 16.0,
                        items_area.t + 40.0,
                    ),
                    msg,
                    Font::Ui,
                    th.text_dim,
                    Align::Center,
                );
            }
        }
        let range = g.visible(scroll);
        let rename_pos = self.rename.as_ref().map(|(p, _)| *p);
        let trans = self.tab().transition.clamp(0.0, 1.0);
        let tdir = self.tab().transition_dir;
        let eased = 1.0 - (1.0 - trans).powi(3);
        let slide_y = (1.0 - eased) * 18.0 * tdir;
        for pos in range {
            let r = g.screen(pos, scroll).offset(0.0, slide_y);
            let hr = if details {
                Rect::new(r.l + 4.0, r.t, r.r.min(items_area.r - 4.0), r.b)
            } else {
                r.inset(2.0, 1.0)
            };
            self.paint_item(s, m, &g, pos, r, hr, rename_pos == Some(pos));
            // Rows scrolled partly out of view must not catch clicks meant for the header or
            // toolbar above them.
            let visible = hr.intersect(&items_area);
            if !visible.is_empty() {
                self.hits.push((visible, Hit::Item(pos)));
            }
        }
        if trans < 0.994 {
            // Subtle fade-in veil over the items area during folder open/back transitions.
            s.fill(items_area, th.content.with_alpha((1.0 - eased) * 0.58));
        }
        // Rubber band.
        if let Drag::Band { x0, y0, x1, y1, .. } = &self.drag {
            let (sx0, sy0) = self.content_to_screen(*x0, *y0);
            let r = Rect::span(sx0, sy0, *x1, *y1);
            s.fill(r, th.band);
            s.stroke(r, 0.0, 1.0, th.band_border);
        }
        s.unclip();
        // Scrollbar.
        let max = g.max_scroll();
        if max > 0.0 {
            let horizontal = g.horizontal;
            let (track, thumb) = if horizontal {
                let track = Rect::new(
                    items_area.l + 2.0,
                    items_area.b - SCROLL_W,
                    items_area.r - 2.0,
                    items_area.b,
                );
                let len = (g.viewport() / g.extent() * track.w()).max(24.0);
                let x = track.l + (track.w() - len) * (scroll / max);
                (track, Rect::new(x, track.t, x + len, track.b))
            } else {
                let track = Rect::new(
                    items_area.r - SCROLL_W,
                    items_area.t + 2.0,
                    items_area.r,
                    items_area.b - 2.0,
                );
                let len = (g.viewport() / g.extent() * track.h()).max(24.0);
                let y = track.t + (track.h() - len) * (scroll / max);
                (track, Rect::new(track.l, y, track.r, y + len))
            };
            self.geo.scroll_track = track;
            self.geo.scroll_thumb = thumb;
            let hot = track.contains(self.mouse.0, self.mouse.1)
                || matches!(self.drag, Drag::Thumb { nav: false, .. });
            self.paint_scrollbar(s, track, thumb, hot, horizontal);
            self.hit(track, Hit::ScrollTrack);
            self.hit(thumb, Hit::ScrollThumb);
        } else {
            self.geo.scroll_track = Rect::default();
        }
    }

    pub fn content_to_screen(&self, x: f32, y: f32) -> (f32, f32) {
        let g = self.grid();
        let scroll = self.tab().scroll;
        if g.horizontal {
            (x + g.area.l - scroll, y + g.area.t)
        } else {
            (x + g.area.l, y + g.area.t - scroll)
        }
    }

    pub fn screen_to_content(&self, x: f32, y: f32) -> (f32, f32) {
        let g = self.grid();
        let scroll = self.tab().scroll;
        if g.horizontal {
            (x - g.area.l + scroll, y - g.area.t)
        } else {
            (x - g.area.l, y - g.area.t + scroll)
        }
    }

    // ---- Gallery view (virtualized, date-grouped thumbnail grid) -----------------------------

    fn paint_gallery(&mut self, s: &mut Scene, _m: &dyn Measure, area: Rect) {
        let th = self.theme.clone();
        self.geo.files = area;
        self.geo.items = area;
        self.hit(area, Hit::Items);
        self.clamp_scroll();
        let gl = self.gallery_layout();
        let scroll = self.tab().scroll;

        s.clip(area);
        if self.tab().order.is_empty() {
            let msg = if self.tab().loading {
                "Loading Gallery..."
            } else {
                "No photos or videos found."
            };
            s.text(
                Rect::new(area.l + 16.0, area.t + 24.0, area.r - 16.0, area.t + 56.0),
                msg,
                Font::Ui,
                th.text_dim,
                Align::Center,
            );
        }

        let top = scroll - 40.0;
        let bot = scroll + area.h() + 40.0;
        let show_ext = self.cfg.show_extensions;
        let rename_pos = self.rename.as_ref().map(|(p, _)| *p);
        let trans = self.tab().transition.clamp(0.0, 1.0);
        let tdir = self.tab().transition_dir;
        let eased = 1.0 - (1.0 - trans).powi(3);
        let slide_y = (1.0 - eased) * 18.0 * tdir;

        for sec in &gl.sections {
            if sec.end_y < top || sec.header_y > bot {
                continue;
            }
            // Month Year heading matching Windows 11 File Explorer Gallery.
            let hy = area.t + sec.header_y - scroll + slide_y;
            if hy + GALLERY_HEADER_H >= area.t && hy <= area.b {
                let hr = Rect::new(
                    area.l + GALLERY_PAD_X,
                    hy + 4.0,
                    area.r - GALLERY_TIMELINE_W,
                    hy + GALLERY_HEADER_H,
                );
                s.text(
                    hr,
                    sec.label.clone(),
                    Font::UiSemibold,
                    th.text,
                    Align::Left,
                );
            }

            for tile in &sec.tiles {
                if tile.rect.b < top || tile.rect.t > bot {
                    continue;
                }
                let pos = tile.pos;
                let r = tile.rect.offset(area.l, area.t - scroll + slide_y);
                if r.b < area.t || r.t > area.b {
                    continue;
                }
                let t = self.tab();
                let idx = t.order[pos] as usize;
                let e = t.entries[idx].clone();
                let selected = t.sel[idx];
                let hovered = self.hover == Hit::Item(pos);
                // Explorer-style edge-to-edge true aspect-ratio thumbnail with subtle 4px corners.
                let thumb_key = match e.thumb {
                    Thumb::Ready(id, _) if self.images.contains(&ImageKey::Thumb(id)) => {
                        Some(ImageKey::Thumb(id))
                    }
                    _ => None,
                };
                if let Some(key) = thumb_key {
                    s.image_crop(r, key, if selected { 0.96 } else { 1.0 }, 4.0);
                } else {
                    let placeholder = if th.dark {
                        rgba(255, 255, 255, 0.05)
                    } else {
                        rgba(0, 0, 0, 0.05)
                    };
                    s.round(r, 4.0, placeholder);
                    if e.icon >= 0 {
                        let ic_sz = (r.h() * 0.28).clamp(24.0, 44.0);
                        let ir =
                            Rect::xywh(r.cx() - ic_sz / 2.0, r.cy() - ic_sz / 2.0, ic_sz, ic_sz);
                        s.image(ir, self.icon_key(e.icon, ic_sz), 0.72);
                    }
                }
                if crate::fs::is_video_ext(&e.ext) {
                    let br = Rect::xywh(r.l + 6.0, r.b - 24.0, 20.0, 18.0);
                    s.round(br, 4.0, rgba(0, 0, 0, 0.65));
                    s.glyph(br, glyph::PLAY, Font::Icon8, rgba(255, 255, 255, 0.96));
                }
                // Windows blue selection border around selected Gallery pictures.
                if selected {
                    s.stroke(
                        r,
                        4.0,
                        2.5,
                        if th.dark {
                            rgba(76, 194, 255, 1.0)
                        } else {
                            rgba(0, 120, 212, 1.0)
                        },
                    );
                } else if hovered {
                    s.stroke(r, 4.0, 1.5, rgba(255, 255, 255, 0.45));
                }
                if rename_pos == Some(pos) {
                    let lr = Rect::new(r.l + 4.0, r.b - 22.0, r.r - 4.0, r.b - 4.0);
                    s.round(lr, 3.0, rgba(0, 0, 0, 0.68));
                    s.text(
                        lr.inset(5.0, 0.0),
                        e.display_name(show_ext).to_string(),
                        Font::Small,
                        rgba(255, 255, 255, 0.96),
                        Align::Left,
                    );
                }
                let visible = r.intersect(&area);
                if !visible.is_empty() {
                    self.hits.push((visible, Hit::Item(pos)));
                }
            }
        }
        if trans < 0.994 {
            s.fill(area, th.content.with_alpha((1.0 - eased) * 0.55));
        }
        s.unclip();

        // Right-side Explorer-style Year Timeline scrubber (`2026`, `2025`, `2024`, ...).
        let max = gl.max_scroll();
        if !gl.years.is_empty() && area.h() > 140.0 {
            let rail = Rect::new(
                area.r - GALLERY_TIMELINE_W + 2.0,
                area.t + 16.0,
                area.r - 4.0,
                area.b - 16.0,
            );
            let mut active_year = gl.years[0].0;
            for &(yr, sy) in &gl.years {
                if scroll + 20.0 >= sy {
                    active_year = yr;
                }
            }
            for &(yr, sy) in &gl.years {
                let frac = if max > 0.0 {
                    (sy / max).clamp(0.0, 1.0)
                } else {
                    0.0
                };
                let yy = rail.t + frac * (rail.h() - 20.0);
                let yr_rect = Rect::xywh(rail.l, yy, rail.w(), 18.0);
                let is_active = yr == active_year;
                let hot = self.hover == Hit::GalleryYear(sy);
                if hot {
                    s.round(yr_rect, 3.0, th.hover);
                }
                s.text(
                    yr_rect,
                    yr.to_string(),
                    if is_active {
                        Font::UiSemibold
                    } else {
                        Font::Small
                    },
                    if is_active { th.text } else { th.text_dim },
                    Align::Center,
                );
                self.hit(yr_rect, Hit::GalleryYear(sy));
            }
        }

        // Gallery scrollbar (subtle overlay strip on far right).
        if max > 0.0 {
            let track = Rect::new(area.r - 8.0, area.t + 2.0, area.r, area.b - 2.0);
            let len = (area.h() / gl.extent * track.h()).max(24.0);
            let y = track.t + (track.h() - len) * (scroll / max);
            let thumb = Rect::new(track.l, y, track.r, y + len);
            self.geo.scroll_track = track;
            self.geo.scroll_thumb = thumb;
            let hot = track.contains(self.mouse.0, self.mouse.1)
                || matches!(self.drag, Drag::Thumb { nav: false, .. });
            self.paint_scrollbar(s, track, thumb, hot, false);
            self.hit(track, Hit::ScrollTrack);
            self.hit(thumb, Hit::ScrollThumb);
        } else {
            self.geo.scroll_track = Rect::default();
        }
    }

    // ---- Settings modal (Ctrl+,) --------------------------------------------------------------

    /// Draw a label so that it always fits its box.
    ///
    /// `render.rs` multiplies every UI font by Windows' `TextScaleFactor`, but these boxes are fixed
    /// logical units, so at a text scale above 100% long option names were simply cut off mid-word.
    /// Step the text down to the smaller face first; ellipsize only if that still does not fit.
    fn fit_label(
        &self,
        s: &mut Scene,
        m: &dyn Measure,
        r: Rect,
        txt: &str,
        font: Font,
        col: Color,
        align: Align,
    ) {
        let mut font = font;
        if m.text_width(txt, font) > r.w() {
            font = Font::Small;
        }
        if m.text_width(txt, font) <= r.w() {
            s.text(r, txt, font, col, align);
            return;
        }
        let mut end = txt.len();
        while end > 0 {
            let head = &txt[..end];
            let probe = format!("{head}\u{2026}");
            if m.text_width(&probe, font) <= r.w() {
                s.text(r, probe, font, col, align);
                return;
            }
            // Step back one character (not one byte: these labels are not always ASCII).
            match head.chars().next_back() {
                Some(c) => end -= c.len_utf8(),
                None => break,
            }
        }
        s.text(r, "\u{2026}", font, col, align);
    }

    fn paint_settings_modal(&mut self, s: &mut Scene, m: &dyn Measure, w: f32, h: f32) {
        let a = self.settings_alpha.clamp(0.0, 1.0);
        let th = self.theme.clone();
        // Windows' "Make text bigger" factor scales every UI glyph this card draws (`render.rs`
        // sizes them as 12pt * TextScaleFactor) while these boxes were fixed logical units, so at
        // 110% and above the text outran its row and was cut off. The card grows with the text.
        let ts = th.text_scale.clamp(1.0, 2.25);
        let sc = |v: f32| v * ts;
        let full = Rect::new(0.0, 0.0, w, h);
        s.fill(
            full,
            rgba(0, 0, 0, if th.dark { 0.62 * a } else { 0.30 * a }),
        );
        if self.settings_open {
            self.hit(full, Hit::SettingsBackdrop);
        }

        let cw = (540.0f32 * ts).min((w - 40.0).max(240.0));
        let ch = (624.0f32 * ts).min((h - 32.0).max(240.0));
        let lift = (1.0 - a) * 14.0;
        let card = Rect::xywh((w - cw) * 0.5, (h - ch) * 0.5 + lift, cw, ch);
        self.geo.settings_card = card;
        let card_bg = if th.dark {
            rgba(14, 14, 14, a)
        } else {
            rgba(250, 250, 250, a)
        };
        s.round(card.offset(0.0, 8.0), 10.0, rgba(0, 0, 0, 0.34 * a));
        s.round(card, 10.0, card_bg);
        s.stroke(card, 10.0, 1.0, th.divider.with_alpha(1.8 * a));
        if self.settings_open {
            self.hit(card, Hit::None);
        }

        // Header.
        let hdr = Rect::new(
            card.l + 24.0,
            card.t + sc(16.0),
            card.r - 56.0,
            card.t + sc(46.0),
        );
        self.fit_label(
            s,
            m,
            hdr,
            "Settings",
            Font::UiSemibold,
            th.text.with_alpha(a),
            Align::Left,
        );
        let close = Rect::xywh(card.r - 44.0, card.t + sc(16.0), 30.0, 30.0);
        if self.settings_open {
            self.button_bg(s, close, Hit::SettingsClose);
            self.hit(close, Hit::SettingsClose);
        }
        s.glyph(close, glyph::CANCEL, Font::Icon10, th.text.with_alpha(a));
        s.line(
            card.l,
            card.t + sc(56.0),
            card.r,
            card.t + sc(56.0),
            1.0,
            th.divider.with_alpha(a),
        );

        let row_bg = if th.dark {
            rgba(255, 255, 255, 0.05 * a)
        } else {
            rgba(0, 0, 0, 0.03 * a)
        };
        let draw_toggle = |s: &mut Scene, r: Rect, on: bool| {
            if on {
                s.round(r, 11.0, th.accent.with_alpha(a));
                s.round(
                    Rect::xywh(r.r - 18.0, r.t + 4.0, 14.0, 14.0),
                    7.0,
                    rgba(255, 255, 255, a),
                );
            } else {
                s.round(r, 11.0, rgba(128, 128, 128, 0.25 * a));
                s.stroke(r, 11.0, 1.0, th.text_dim.with_alpha(a));
                s.round(
                    Rect::xywh(r.l + 4.0, r.t + 4.0, 14.0, 14.0),
                    7.0,
                    th.text_dim.with_alpha(a),
                );
            }
        };

        // The rows below the header form one scrolling column: the content stands taller than the
        // card whenever the window is short or the display scale is fractional, and without this the
        // bottom options were simply unreachable (clipped by the card, and unscrollable).
        //
        // The height of that column is what the last paint measured, not a number written down here.
        // A fixed one is what cut the panel off above 110%: rows laid out at a fractional scale do not
        // sum to the same total as at 100%, so the scroll stopped short of the last option — and only
        // in a window that was not maximised, because a tall card needs no scrolling at all and never
        // showed the shortfall.
        let head_h = sc(60.0);
        let band = Rect::new(card.l + 1.0, card.t + head_h, card.r - 1.0, card.b - 1.0);
        let content_h = if self.settings_content_h > 0.0 {
            self.settings_content_h
        } else {
            sc(566.0)
        };
        let max_scroll = (content_h - band.h() + sc(8.0)).max(0.0);
        self.settings_max_scroll = max_scroll;
        self.settings_scroll = self.settings_scroll.clamp(0.0, max_scroll);
        let mut y = card.t + sc(68.0) - self.settings_scroll;
        self.hit_band = Some(band);
        s.clip(band);

        // 1. Default Windows File Manager toggle.
        let row = Rect::new(card.l + 20.0, y, card.r - 20.0, y + sc(60.0));
        s.round(row, 6.0, row_bg);
        s.stroke(row, 6.0, 1.0, th.divider.with_alpha(a));
        self.fit_label(
            s,
            m,
            Rect::new(
                row.l + 14.0,
                row.t + sc(9.0),
                row.r - 76.0,
                row.t + sc(28.0),
            ),
            "Set as default Windows file manager (replaces Win+E and folder opens)",
            Font::UiSemibold,
            th.text.with_alpha(a),
            Align::Left,
        );
        let sub = if let Some(err) = &self.settings_error {
            err.clone()
        } else if self.default_explorer {
            "Active under HKCU\\SOFTWARE\\Classes (no admin needed). Toggle off to restore Explorer.".into()
        } else {
            "Safe per-user HKCU override. Leaves explorer.exe desktop and taskbar untouched.".into()
        };
        let sub_fg = if self.settings_error.is_some() {
            rgba(232, 80, 60, a)
        } else {
            th.text_dim.with_alpha(a)
        };
        s.text(
            Rect::new(
                row.l + 14.0,
                row.t + sc(30.0),
                row.r - 76.0,
                row.t + sc(50.0),
            ),
            sub,
            Font::Small,
            sub_fg,
            Align::Left,
        );
        draw_toggle(
            s,
            Rect::xywh(row.r - 58.0, row.cy() - 11.0, 44.0, 22.0),
            self.default_explorer,
        );
        if self.settings_open {
            self.hit(row, Hit::SettingsDefaultToggle);
        }
        y += sc(68.0);

        // 2. Silent background auto-start with Windows toggle.
        let ar = Rect::new(card.l + 20.0, y, card.r - 20.0, y + sc(46.0));
        s.round(ar, 6.0, row_bg);
        s.stroke(ar, 6.0, 1.0, th.divider.with_alpha(a));
        self.fit_label(
            s,
            m,
            Rect::new(ar.l + 14.0, ar.t, ar.r - 76.0, ar.b),
            "Start silently in background with Windows (tray + Win+V / Win+.)",
            Font::UiSemibold,
            th.text.with_alpha(a),
            Align::Left,
        );
        draw_toggle(
            s,
            Rect::xywh(ar.r - 58.0, ar.cy() - 11.0, 44.0, 22.0),
            self.autostart,
        );
        if self.settings_open {
            self.hit(ar, Hit::SettingsAutostartToggle);
        }
        y += sc(52.0);

        // 3. Folders always at top toggle (defaults ON except Downloads).
        let fr = Rect::new(card.l + 20.0, y, card.r - 20.0, y + sc(46.0));
        s.round(fr, 6.0, row_bg);
        s.stroke(fr, 6.0, 1.0, th.divider.with_alpha(a));
        self.fit_label(
            s,
            m,
            Rect::new(fr.l + 14.0, fr.t + 6.0, fr.r - 76.0, fr.t + 24.0),
            "Keep folders always at top when sorting",
            Font::UiSemibold,
            th.text.with_alpha(a),
            Align::Left,
        );
        self.fit_label(
            s,
            m,
            Rect::new(fr.l + 14.0, fr.t + 24.0, fr.r - 76.0, fr.t + 40.0),
            "Applies to all folders except Downloads (always mixed).",
            Font::Small,
            th.text_dim.with_alpha(a),
            Align::Left,
        );
        draw_toggle(
            s,
            Rect::xywh(fr.r - 58.0, fr.cy() - 11.0, 44.0, 22.0),
            self.cfg.folders_on_top,
        );
        if self.settings_open {
            self.hit(fr, Hit::SettingsFoldersTopToggle);
        }
        y += sc(52.0);

        // 4. Double-click empty space to scroll to top toggle.
        let dr = Rect::new(card.l + 20.0, y, card.r - 20.0, y + sc(44.0));
        s.round(dr, 6.0, row_bg);
        s.stroke(dr, 6.0, 1.0, th.divider.with_alpha(a));
        self.fit_label(
            s,
            m,
            Rect::new(dr.l + 14.0, dr.t, dr.r - 76.0, dr.b),
            "Double-click empty space to scroll to top",
            Font::UiSemibold,
            th.text.with_alpha(a),
            Align::Left,
        );
        draw_toggle(
            s,
            Rect::xywh(dr.r - 58.0, dr.cy() - 11.0, 44.0, 22.0),
            self.cfg.dblclick_scroll_top,
        );
        if self.settings_open {
            self.hit(dr, Hit::SettingsDblScrollToggle);
        }
        y += sc(50.0);

        // 5. Crisp native text & UI scaling (Direct2D logical scale — zero blur).
        let sc_row = Rect::new(card.l + 20.0, y, card.r - 20.0, y + sc(44.0));
        s.round(sc_row, 6.0, row_bg);
        s.stroke(sc_row, 6.0, 1.0, th.divider.with_alpha(a));
        self.fit_label(
            s,
            m,
            Rect::new(sc_row.l + 14.0, sc_row.t, sc_row.r - 170.0, sc_row.b),
            "Text & UI scaling (sharp vector zoom)",
            Font::UiSemibold,
            th.text.with_alpha(a),
            Align::Left,
        );
        let minus_r = Rect::xywh(sc_row.r - 144.0, sc_row.cy() - 13.0, 32.0, 26.0);
        let pct_r = Rect::xywh(sc_row.r - 106.0, sc_row.cy() - 13.0, 56.0, 26.0);
        let plus_r = Rect::xywh(sc_row.r - 44.0, sc_row.cy() - 13.0, 32.0, 26.0);
        s.round(minus_r, 4.0, row_bg);
        s.stroke(minus_r, 4.0, 1.0, th.divider.with_alpha(a));
        s.text(
            minus_r,
            "-",
            Font::UiSemibold,
            th.text.with_alpha(a),
            Align::Center,
        );
        s.text(
            pct_r,
            format!("{:.0}%", self.cfg.ui_scale * 100.0),
            Font::UiSemibold,
            th.accent.with_alpha(a),
            Align::Center,
        );
        s.round(plus_r, 4.0, row_bg);
        s.stroke(plus_r, 4.0, 1.0, th.divider.with_alpha(a));
        s.text(
            plus_r,
            "+",
            Font::UiSemibold,
            th.text.with_alpha(a),
            Align::Center,
        );
        if self.settings_open {
            self.hit(minus_r, Hit::SettingsScaleDown);
            self.hit(plus_r, Hit::SettingsScaleUp);
        }
        y += sc(50.0);

        // 6. Clipboard clear-unpinned-on-reboot toggle.
        let cr = Rect::new(card.l + 20.0, y, card.r - 20.0, y + sc(44.0));
        s.round(cr, 6.0, row_bg);
        s.stroke(cr, 6.0, 1.0, th.divider.with_alpha(a));
        self.fit_label(
            s,
            m,
            Rect::new(cr.l + 14.0, cr.t, cr.r - 76.0, cr.b),
            "Clear unpinned Win+V clipboard items on reboot",
            Font::UiSemibold,
            th.text.with_alpha(a),
            Align::Left,
        );
        draw_toggle(
            s,
            Rect::xywh(cr.r - 58.0, cr.cy() - 11.0, 44.0, 22.0),
            self.cfg.clipboard_clear_on_reboot,
        );
        if self.settings_open {
            self.hit(cr, Hit::SettingsClipboardRebootToggle);
        }
        y += sc(50.0);

        // 7. Global chords: each one can be handed back to Windows.
        let hr = Rect::new(card.l + 20.0, y, card.r - 20.0, y + sc(50.0));
        s.round(hr, 6.0, row_bg);
        s.stroke(hr, 6.0, 1.0, th.divider.with_alpha(a));
        self.fit_label(
            s,
            m,
            Rect::new(hr.l + 14.0, hr.t + sc(4.0), hr.r - 14.0, hr.t + sc(18.0)),
            "T-explorer takes over these system shortcuts",
            Font::Small,
            th.text_dim.with_alpha(a),
            Align::Left,
        );
        let gw = (hr.w() - 28.0) / 2.0 - 6.0;
        let groups: [(Hit, &str, bool); 2] = [
            (
                Hit::SettingsHotkeyClipboardToggle,
                "Win+V clipboard",
                self.cfg.hotkey_clipboard,
            ),
            (
                Hit::SettingsHotkeyEmojiToggle,
                "Win+. emoji",
                self.cfg.hotkey_emoji,
            ),
        ];
        for (gi, (hit, lbl, on)) in groups.into_iter().enumerate() {
            // The group is taller than the toggle: at a text scale above 100% a 22-unit band is
            // shorter than the glyphs, which is what clipped these two labels.
            let g = Rect::xywh(
                hr.l + 14.0 + gi as f32 * (gw + 12.0),
                hr.t + sc(22.0),
                gw,
                sc(26.0),
            );
            let sw = Rect::xywh(g.r - 44.0, g.t + sc(2.0), 44.0, 22.0);
            self.fit_label(
                s,
                m,
                Rect::new(g.l, g.t, g.r - 52.0, g.b),
                lbl,
                Font::UiSemibold,
                th.text.with_alpha(a),
                Align::Left,
            );
            draw_toggle(s, sw, on);
            if self.settings_open {
                self.hit(g, hit);
            }
        }
        y += sc(56.0);

        // 5. Everything IPC status.
        let ev_row = Rect::new(card.l + 20.0, y, card.r - 20.0, y + sc(44.0));
        s.round(ev_row, 6.0, row_bg);
        s.stroke(ev_row, 6.0, 1.0, th.divider.with_alpha(a));
        self.fit_label(
            s,
            m,
            Rect::new(ev_row.l + 14.0, ev_row.t, ev_row.r - 180.0, ev_row.b),
            "Everything IPC Integration",
            Font::UiSemibold,
            th.text.with_alpha(a),
            Align::Left,
        );
        let (badge_txt, badge_col) = if self.everything_connected {
            ("Connected (MFT-speed)", rgba(46, 204, 113, a))
        } else {
            ("Not running (fallback)", th.text_dim.with_alpha(a))
        };
        s.text(
            Rect::new(ev_row.r - 190.0, ev_row.t, ev_row.r - 14.0, ev_row.b),
            badge_txt,
            Font::Small,
            badge_col,
            Align::Right,
        );
        y += sc(58.0);

        // 5. Appearance & quick toggles.
        self.fit_label(
            s,
            m,
            Rect::new(card.l + 24.0, y, card.r - 24.0, y + sc(20.0)),
            "Appearance",
            Font::UiSemibold,
            th.text_dim.with_alpha(a),
            Align::Left,
        );
        y += sc(26.0);
        let themes = [
            (crate::theme::PREF_SYSTEM, "System"),
            (crate::theme::PREF_LIGHT, "Light"),
            (crate::theme::PREF_DARK, "Dark"),
            (crate::theme::PREF_OLED, "OLED"),
        ];
        let mut tx = card.l + 20.0;
        let pill_w = (cw - 40.0 - 24.0) / 4.0;
        for (pref, lbl) in themes {
            let r = Rect::xywh(tx, y, pill_w, 30.0);
            let active = self.cfg.theme == pref;
            s.round(
                r,
                5.0,
                if active {
                    th.accent.with_alpha(a)
                } else {
                    row_bg
                },
            );
            if !active {
                s.stroke(r, 5.0, 1.0, th.divider.with_alpha(a));
            }
            s.text(
                r,
                lbl,
                Font::Small,
                if active {
                    rgba(255, 255, 255, a)
                } else {
                    th.text.with_alpha(a)
                },
                Align::Center,
            );
            if self.settings_open {
                self.hit(r, Hit::SettingsTheme(pref));
            }
            tx += pill_w + 8.0;
        }
        y += sc(40.0);

        let checks = [
            (Hit::SettingsMica, "Mica", self.cfg.mica),
            (Hit::SettingsHidden, "Hidden files", self.cfg.show_hidden),
            (Hit::SettingsExt, "Extensions", self.cfg.show_extensions),
            (Hit::SettingsCompact, "Compact", self.cfg.compact),
        ];
        let mut cx = card.l + 20.0;
        let cw_chip = (cw - 40.0 - 24.0) / 4.0;
        for (hit, lbl, on) in checks {
            let r = Rect::xywh(cx, y, cw_chip, 30.0);
            s.round(
                r,
                5.0,
                if on {
                    th.item_sel.with_alpha(a)
                } else {
                    row_bg
                },
            );
            s.stroke(
                r,
                5.0,
                1.0,
                if on {
                    th.accent.with_alpha(0.7 * a)
                } else {
                    th.divider.with_alpha(a)
                },
            );
            s.text(
                r,
                lbl,
                Font::Small,
                if on {
                    th.item_sel_text.with_alpha(a)
                } else {
                    th.text_dim.with_alpha(a)
                },
                Align::Center,
            );
            if self.settings_open {
                self.hit(r, hit);
            }
            cx += cw_chip + 8.0;
        }
        s.unclip();
        self.hit_band = None;
        // What this paint laid out is what the next one scrolls by: `y` has come to the bottom of the
        // last row, and adding the scroll back takes the measurement out of the viewport's reach.
        self.settings_content_h =
            (y + self.settings_scroll - band.t + sc(16.0)).max(content_h);
        // A slim thumb, only while there is something to reach.
        if max_scroll > 0.0 {
            let track = Rect::xywh(card.r - 9.0, band.t + 4.0, 4.0, band.h() - 8.0);
            let frac = (band.h() / self.settings_content_h.max(1.0)).clamp(0.12, 1.0);
            let th_h = (track.h() * frac).max(28.0);
            let p = (self.settings_scroll / max_scroll).clamp(0.0, 1.0);
            s.round(
                Rect::xywh(track.l, track.t + (track.h() - th_h) * p, track.w(), th_h),
                2.0,
                th.text_dim.with_alpha(0.65 * a),
            );
        }
    }

    // ---- Spacebar Quick Image Viewer (pure OLED black, images only) --------------------------

    fn paint_lightbox(&mut self, s: &mut Scene, _m: &dyn Measure, w: f32, h: f32) {
        let a = self.lightbox.alpha.clamp(0.0, 1.0);
        let full = Rect::new(0.0, 0.0, w, h);
        s.fill(full, rgba(0, 0, 0, 0.94 * a));
        if self.lightbox.open {
            self.hit(full, Hit::LightboxBackdrop);
        }

        // Subtle spring zoom-in when opening the image lightbox.
        let eased = 1.0 - (1.0 - a).powi(3);
        let zoom_pad = (1.0 - eased) * 28.0;
        let img_area = Rect::new(
            56.0 + zoom_pad,
            48.0 + zoom_pad * 0.7,
            w - 56.0 - zoom_pad,
            h - 72.0 - zoom_pad * 0.7,
        );
        if let Some(key) = self.lightbox.image {
            s.image(img_area, key, a);
        } else if self.lightbox.loading {
            s.text(
                img_area,
                "Loading image...",
                Font::Ui,
                rgba(255, 255, 255, 0.7 * a),
                Align::Center,
            );
        } else {
            s.text(
                img_area,
                "Unable to decode image.",
                Font::Ui,
                rgba(255, 255, 255, 0.7 * a),
                Align::Center,
            );
        }

        // Top-right close button.
        let close = Rect::xywh(w - 50.0, 14.0, 36.0, 36.0);
        if self.lightbox.open {
            self.button_bg(s, close, Hit::LightboxClose);
            self.hit(close, Hit::LightboxClose);
        }
        s.glyph(
            close,
            glyph::CANCEL,
            Font::Icon12,
            rgba(255, 255, 255, 0.9 * a),
        );

        // Left / Right navigation arrows if multiple images exist.
        if self.lightbox.total_images > 1 {
            let prev = Rect::xywh(12.0, h * 0.5 - 24.0, 36.0, 48.0);
            let next = Rect::xywh(w - 48.0, h * 0.5 - 24.0, 36.0, 48.0);
            s.round(
                prev,
                6.0,
                rgba(
                    255,
                    255,
                    255,
                    (if self.hover == Hit::LightboxPrev {
                        0.16
                    } else {
                        0.06
                    }) * a,
                ),
            );
            s.round(
                next,
                6.0,
                rgba(
                    255,
                    255,
                    255,
                    (if self.hover == Hit::LightboxNext {
                        0.16
                    } else {
                        0.06
                    }) * a,
                ),
            );
            s.glyph(
                prev,
                '\u{E76B}',
                Font::Icon16,
                rgba(255, 255, 255, 0.92 * a),
            );
            s.glyph(
                next,
                '\u{E76C}',
                Font::Icon16,
                rgba(255, 255, 255, 0.92 * a),
            );
            if self.lightbox.open {
                self.hit(prev, Hit::LightboxPrev);
                self.hit(next, Hit::LightboxNext);
            }
        }

        // Bottom info pill.
        let mut info = self.lightbox.name.clone();
        if let Some((iw, ih)) = self.lightbox.dims {
            info.push_str(&format!("   ·   {iw}×{ih}"));
        }
        if self.lightbox.size > 0 {
            info.push_str(&format!(
                "   ·   {}",
                crate::everything_ipc::format_size(self.lightbox.size)
            ));
        }
        if self.lightbox.total_images > 1 {
            info.push_str(&format!(
                "   ·   {} / {}",
                self.lightbox.pos_in_images, self.lightbox.total_images
            ));
        }
        let bar = Rect::new(24.0, h - 54.0, w - 24.0, h - 18.0);
        s.round(bar, 8.0, rgba(16, 16, 16, 0.78 * a));
        s.stroke(bar, 8.0, 1.0, rgba(255, 255, 255, 0.12 * a));
        s.text(
            bar.inset(14.0, 0.0),
            info,
            Font::Ui,
            rgba(255, 255, 255, 0.95 * a),
            Align::Center,
        );
    }

    // ---- Modern Windows 11-style themed right-click context menu ------------------------------

    fn paint_context_menu(&mut self, s: &mut Scene, m: &dyn Measure, w: f32, h: f32) {
        let Some(menu) = self.ctx_menu.clone() else {
            return;
        };
        let th = self.theme.clone();
        // Do NOT cover items underneath with a full-screen blocker — clicking another file/folder
        // outside the menu card immediately closes the menu AND selects that item on the first click!

        let row_h = 32.0;
        let sep_h = 9.0;
        let pad_y = 6.0;
        let quick_h = if menu.quick_bar.is_empty() { 0.0 } else { 46.0 };

        let mut mw: f32 = 248.0;
        for it in &menu.items {
            if it.sep {
                continue;
            }
            let lw = m.text_width(&it.label, Font::Ui);
            let sw = if it.shortcut.is_empty() {
                0.0
            } else {
                m.text_width(it.shortcut, Font::Small) + 28.0
            };
            mw = mw.max(38.0 + lw + sw + 22.0);
        }
        mw = mw.min((w - 16.0).max(200.0));

        let mut mh = pad_y * 2.0 + quick_h;
        for it in &menu.items {
            mh += if it.sep { sep_h } else { row_h };
        }

        let x = menu.x.min(w - mw - 8.0).max(8.0);
        let y = menu.y.min(h - mh - 8.0).max(8.0);
        let card = Rect::xywh(x, y, mw, mh);
        if let Some(cm) = self.ctx_menu.as_mut() {
            cm.rect = card;
        }

        // Layered shadow + OLED/Dark/Light surface + crisp border.
        let bg = if th.dark && th.content.r < 0.05 {
            rgba(18, 18, 18, 0.99)
        } else if th.dark {
            rgba(40, 40, 40, 0.99)
        } else {
            rgba(250, 250, 250, 0.99)
        };
        s.round(
            card.offset(0.0, 6.0),
            9.0,
            rgba(0, 0, 0, if th.dark { 0.55 } else { 0.20 }),
        );
        s.round(card, 9.0, bg);
        s.stroke(
            card,
            9.0,
            1.0,
            if th.dark {
                rgba(255, 255, 255, 0.14)
            } else {
                rgba(0, 0, 0, 0.12)
            },
        );
        self.hit(card, Hit::None);

        let mut cy = card.t + pad_y;

        // Windows 11-style top icon action bar (Cut / Copy / Rename / Delete).
        if !menu.quick_bar.is_empty() {
            let n = menu.quick_bar.len() as f32;
            let slot_w = (mw - 12.0) / n;
            for (i, &(id, g, _tip, enabled)) in menu.quick_bar.iter().enumerate() {
                let br = Rect::xywh(
                    card.l + 6.0 + i as f32 * slot_w,
                    cy + 2.0,
                    slot_w - 2.0,
                    36.0,
                );
                let hit = Hit::CtxQuick(id);
                if enabled && self.hover == hit {
                    s.round(br, 6.0, th.item_hover);
                }
                let color = if !enabled {
                    th.text_disabled
                } else if id == super::input::M_CTX_DELETE && self.hover == hit {
                    rgba(235, 85, 75, 1.0)
                } else {
                    th.text
                };
                s.glyph(br, g, Font::Icon16, color);
                if enabled {
                    self.hit(br, hit);
                }
            }
            cy += 40.0;
            s.line(
                card.l + 10.0,
                cy + 2.0,
                card.r - 10.0,
                cy + 2.0,
                1.0,
                th.divider,
            );
            cy += 6.0;
        }

        for (i, it) in menu.items.iter().enumerate() {
            if it.sep {
                s.line(
                    card.l + 12.0,
                    cy + sep_h * 0.5,
                    card.r - 12.0,
                    cy + sep_h * 0.5,
                    1.0,
                    th.divider,
                );
                cy += sep_h;
                continue;
            }
            let rr = Rect::xywh(card.l + 5.0, cy, mw - 10.0, row_h);
            let hit = Hit::CtxItem(i);
            let hot = it.enabled
                && (self.hover == hit || menu.hover == Some(i) || menu.open_sub == Some(i));
            if hot {
                let fill = if it.danger {
                    rgba(220, 60, 50, 0.22)
                } else {
                    th.item_hover
                };
                s.round(rr, 5.0, fill);
            }
            let fg = if !it.enabled {
                th.text_disabled
            } else if it.danger {
                rgba(245, 95, 85, 1.0)
            } else {
                th.text
            };
            if let Some(icon_key) = it.icon {
                s.image(
                    Rect::xywh(rr.l + 9.0, rr.t + (row_h - 16.0) * 0.5, 16.0, 16.0),
                    icon_key,
                    if it.enabled { 1.0 } else { 0.45 },
                );
            } else {
                s.glyph(
                    Rect::xywh(rr.l + 8.0, rr.t, 20.0, row_h),
                    it.glyph,
                    Font::Icon14,
                    fg,
                );
            }
            s.text(
                Rect::new(rr.l + 34.0, rr.t, rr.r - 24.0, rr.b),
                it.label.clone(),
                Font::Ui,
                fg,
                Align::Left,
            );
            if !it.sub.is_empty() {
                s.glyph(
                    Rect::xywh(rr.r - 22.0, rr.t, 18.0, row_h),
                    '\u{E76C}',
                    Font::Icon10,
                    th.text_dim,
                );
            } else if !it.shortcut.is_empty() {
                s.text(
                    Rect::new(rr.l + 34.0, rr.t, rr.r - 10.0, rr.b),
                    it.shortcut,
                    Font::Small,
                    th.text_dim,
                    Align::Right,
                );
            }
            if it.enabled {
                self.hit(rr, hit);
            }
            cy += row_h;
        }

        // Render cascading submenu (WinRAR >, 7-Zip >, Compress to >, View >, Sort by >, New >).
        if let Some(open_i) = menu.open_sub {
            if let Some(parent_it) = menu.items.get(open_i) {
                if !parent_it.sub.is_empty() {
                    // Compute parent row's vertical top.
                    let mut py = card.t + pad_y + quick_h;
                    for (k, it) in menu.items.iter().enumerate() {
                        if k == open_i {
                            break;
                        }
                        py += if it.sep { sep_h } else { row_h };
                    }
                    let mut sw: f32 = 220.0;
                    for sit in &parent_it.sub {
                        if sit.sep {
                            continue;
                        }
                        let lw = m.text_width(&sit.label, Font::Ui);
                        let scw = if sit.shortcut.is_empty() {
                            0.0
                        } else {
                            m.text_width(sit.shortcut, Font::Small) + 24.0
                        };
                        sw = sw.max(38.0 + lw + scw + 18.0);
                    }
                    sw = sw.min((w - 16.0).max(180.0));
                    let mut sh = pad_y * 2.0;
                    for sit in &parent_it.sub {
                        sh += if sit.sep { sep_h } else { row_h };
                    }
                    let sx = if card.r + 2.0 + sw <= w - 8.0 {
                        card.r - 2.0
                    } else {
                        (card.l - sw + 2.0).max(8.0)
                    };
                    let sy = (py - pad_y).min(h - sh - 8.0).max(8.0);
                    let scard = Rect::xywh(sx, sy, sw, sh);
                    if let Some(cm) = self.ctx_menu.as_mut() {
                        cm.sub_rect = scard;
                    }
                    s.round(
                        scard.offset(0.0, 6.0),
                        9.0,
                        rgba(0, 0, 0, if th.dark { 0.55 } else { 0.20 }),
                    );
                    s.round(scard, 9.0, bg);
                    s.stroke(
                        scard,
                        9.0,
                        1.0,
                        if th.dark {
                            rgba(255, 255, 255, 0.14)
                        } else {
                            rgba(0, 0, 0, 0.12)
                        },
                    );
                    self.hit(scard, Hit::None);

                    let mut scy = scard.t + pad_y;
                    for (j, sit) in parent_it.sub.iter().enumerate() {
                        if sit.sep {
                            s.line(
                                scard.l + 12.0,
                                scy + sep_h * 0.5,
                                scard.r - 12.0,
                                scy + sep_h * 0.5,
                                1.0,
                                th.divider,
                            );
                            scy += sep_h;
                            continue;
                        }
                        let rr = Rect::xywh(scard.l + 5.0, scy, sw - 10.0, row_h);
                        let hit = Hit::CtxSubItem(j);
                        let hot = sit.enabled && (self.hover == hit || menu.sub_hover == Some(j));
                        if hot {
                            s.round(
                                rr,
                                5.0,
                                if sit.danger {
                                    rgba(220, 60, 50, 0.22)
                                } else {
                                    th.item_hover
                                },
                            );
                        }
                        let fg = if !sit.enabled {
                            th.text_disabled
                        } else if sit.danger {
                            rgba(245, 95, 85, 1.0)
                        } else {
                            th.text
                        };
                        if let Some(icon_key) = sit.icon {
                            s.image(
                                Rect::xywh(rr.l + 9.0, rr.t + (row_h - 16.0) * 0.5, 16.0, 16.0),
                                icon_key,
                                if sit.enabled { 1.0 } else { 0.45 },
                            );
                        } else {
                            s.glyph(
                                Rect::xywh(rr.l + 8.0, rr.t, 20.0, row_h),
                                sit.glyph,
                                Font::Icon14,
                                fg,
                            );
                        }
                        s.text(
                            Rect::new(rr.l + 34.0, rr.t, rr.r - 10.0, rr.b),
                            sit.label.clone(),
                            Font::Ui,
                            fg,
                            Align::Left,
                        );
                        if !sit.shortcut.is_empty() {
                            s.text(
                                Rect::new(rr.l + 34.0, rr.t, rr.r - 10.0, rr.b),
                                sit.shortcut,
                                Font::Small,
                                th.text_dim,
                                Align::Right,
                            );
                        }
                        if sit.enabled {
                            self.hit(rr, hit);
                        }
                        scy += row_h;
                    }
                    return;
                }
            }
        }
        if let Some(cm) = self.ctx_menu.as_mut() {
            cm.sub_rect = Rect::default();
        }
    }

    // ---- Permanent delete confirmation (Explorer asks before data is gone for good) -----------

    /// The name the listing shows for `path`. A Recycle Bin row carries the item's original name, not
    /// the `$R47GQDJ.exe` file Windows keeps it in - and glint's point about its own delete dialog is
    /// exactly why that matters here: the prompt has to name what goes the way the user knows it.
    fn row_name_for(&self, path: &std::path::Path) -> String {
        let t = self.tab();
        if let Some(e) = t.entries.iter().find(|e| e.path == path) {
            return e.display_name(self.cfg.show_extensions).to_string();
        }
        let parsing = path.display().to_string();
        let cached = crate::shell::shell_display_name(&parsing);
        if !cached.is_empty() && cached != parsing {
            return cached;
        }
        match path.file_name() {
            Some(n) => n.to_string_lossy().into_owned(),
            None => parsing,
        }
    }

    fn paint_del_warning(&mut self, s: &mut Scene, _m: &dyn Measure, w: f32, h: f32) {
        let Some(conf) = self.confirm_del.clone() else {
            return;
        };
        let th = self.theme.clone();
        let full = Rect::new(0.0, 0.0, w, h);
        s.fill(full, rgba(0, 0, 0, if th.dark { 0.62 } else { 0.30 }));
        self.hit(full, Hit::None);

        let cw = 430.0f32.min((w - 40.0).max(240.0));
        let ch = 172.0;
        let card = Rect::xywh((w - cw) * 0.5, (h - ch) * 0.5, cw, ch);
        let bg = if th.dark && th.content.r < 0.05 {
            rgba(18, 18, 18, 1.0)
        } else if th.dark {
            rgba(40, 40, 40, 1.0)
        } else {
            rgba(250, 250, 250, 1.0)
        };
        s.round(card.offset(0.0, 6.0), 10.0, rgba(0, 0, 0, 0.45));
        s.round(card, 10.0, bg);
        s.stroke(card, 10.0, 1.0, th.divider.with_alpha(2.0));

        s.glyph(
            Rect::xywh(card.l + 20.0, card.t + 18.0, 24.0, 24.0),
            '\u{E7BA}',
            Font::Icon16,
            rgba(245, 190, 65, 1.0),
        );
        let (title, msg) = match &conf {
            super::ConfirmDel::Empty => ("Recycle Bin", EMPTY_BIN_PROMPT.to_string()),
            super::ConfirmDel::Items(paths) => {
                let n = paths.len();
                if n == 1 {
                    let what = if paths[0].is_dir() { "folder" } else { "file" };
                    (
                        "File Explorer",
                        format!("Are you sure that you want to permanently delete this {what}?"),
                    )
                } else {
                    (
                        "File Explorer",
                        format!(
                            "Are you sure that you want to permanently delete these {n} items?"
                        ),
                    )
                }
            }
        };
        s.text(
            Rect::new(card.l + 52.0, card.t + 16.0, card.r - 20.0, card.t + 44.0),
            title,
            Font::UiSemibold,
            th.text,
            Align::Left,
        );
        s.text_wrap(
            Rect::new(card.l + 22.0, card.t + 52.0, card.r - 22.0, card.t + 112.0),
            msg,
            Font::Small,
            th.text_dim,
        );
        let names = match &conf {
            super::ConfirmDel::Empty => String::new(),
            super::ConfirmDel::Items(paths) => {
                let mut shown: Vec<String> =
                    paths.iter().take(3).map(|p| self.row_name_for(p)).collect();
                if paths.len() > shown.len() {
                    shown.push(format!("+{}", paths.len() - shown.len()));
                }
                shown.join(", ")
            }
        };
        if !names.is_empty() {
            s.text(
                Rect::new(card.l + 22.0, card.t + 112.0, card.r - 22.0, card.t + 128.0),
                names,
                Font::Small,
                th.text_dim,
                Align::Left,
            );
        }

        let no_r = Rect::xywh(card.r - 110.0, card.b - 48.0, 88.0, 32.0);
        let yes_r = Rect::xywh(no_r.l - 98.0, card.b - 48.0, 88.0, 32.0);
        s.round(
            yes_r,
            5.0,
            if self.hover == Hit::DelWarnYes {
                th.accent
            } else {
                th.accent.with_alpha(0.86)
            },
        );
        s.text(
            yes_r,
            "Yes",
            Font::Ui,
            rgba(255, 255, 255, 1.0),
            Align::Center,
        );
        self.hit(yes_r, Hit::DelWarnYes);

        let no_bg = if self.hover == Hit::DelWarnNo {
            th.item_hover
        } else {
            rgba(128, 128, 128, 0.14)
        };
        s.round(no_r, 5.0, no_bg);
        s.stroke(no_r, 5.0, 1.0, th.divider);
        s.text(no_r, "No", Font::Ui, th.text, Align::Center);
        self.hit(no_r, Hit::DelWarnNo);
    }

    /// Explorer's locked-item question. Its caption is "File In Use" (or "Folder In Use"), the
    /// instruction names the program when the system can say which one it is, and the three commands
    /// are Try Again / Skip / Cancel, with "Do this for all current items" while other items remain.
    fn paint_locked_card(&mut self, s: &mut Scene, _m: &dyn Measure, w: f32, h: f32) {
        let Some(locked) = self.active_locked.clone() else {
            return;
        };
        let th = self.theme.clone();
        let full = Rect::new(0.0, 0.0, w, h);
        s.fill(full, rgba(0, 0, 0, if th.dark { 0.62 } else { 0.30 }));
        self.hit(full, Hit::None);

        let cw = 452.0f32.min((w - 40.0).max(240.0));
        let ch = 236.0;
        let card = Rect::xywh((w - cw) * 0.5, (h - ch) * 0.5, cw, ch);
        let bg = if th.dark && th.content.r < 0.05 {
            rgba(18, 18, 18, 1.0)
        } else if th.dark {
            rgba(40, 40, 40, 1.0)
        } else {
            rgba(250, 250, 250, 1.0)
        };
        s.round(card.offset(0.0, 6.0), 10.0, rgba(0, 0, 0, 0.45));
        s.round(card, 10.0, bg);
        s.stroke(card, 10.0, 1.0, th.divider.with_alpha(2.0));
        self.hit(card, Hit::None);

        s.glyph(
            Rect::xywh(card.l + 20.0, card.t + 18.0, 24.0, 24.0),
            '\u{E72E}',
            Font::Icon16,
            rgba(245, 190, 65, 1.0),
        );
        s.text(
            Rect::new(card.l + 52.0, card.t + 16.0, card.r - 20.0, card.t + 44.0),
            if locked.is_dir {
                "Folder In Use"
            } else {
                "File In Use"
            },
            Font::UiSemibold,
            th.text,
            Align::Left,
        );
        let holder = if locked.holder.trim().is_empty() {
            "another program"
        } else {
            locked.holder.as_str()
        };
        let what = if locked.is_dir {
            "the folder or a file in it is"
        } else {
            "the file is"
        };
        s.text_wrap(
            Rect::new(card.l + 22.0, card.t + 48.0, card.r - 22.0, card.t + 86.0),
            format!("The action can't be completed because {what} open in {holder}."),
            Font::Small,
            th.text,
        );
        s.text(
            Rect::new(card.l + 22.0, card.t + 88.0, card.r - 22.0, card.t + 104.0),
            "Close the file and try again.",
            Font::Small,
            th.text_dim,
            Align::Left,
        );
        let detail = format!(
            "{}  \u{00B7}  {}  \u{00B7}  {}",
            locked.file_name,
            crate::everything_ipc::format_size(locked.size),
            fmt_mtime(locked.mtime),
        );
        s.text(
            Rect::new(card.l + 22.0, card.t + 108.0, card.r - 22.0, card.t + 124.0),
            detail,
            Font::Small,
            th.text_dim,
            Align::Left,
        );

        let cb_r = Rect::xywh(card.l + 20.0, card.t + 128.0, cw - 40.0, 22.0);
        let box_r = Rect::xywh(cb_r.l, cb_r.t + 4.0, 15.0, 15.0);
        if self.locked_apply_all {
            s.round(box_r, 3.0, th.accent);
            s.glyph(box_r, '\u{E73E}', Font::Icon10, rgba(255, 255, 255, 1.0));
        } else {
            s.stroke(box_r, 3.0, 1.0, th.text_dim);
        }
        s.text(
            Rect::new(box_r.r + 8.0, cb_r.t, cb_r.r, cb_r.b),
            "Do this for all current items",
            Font::Small,
            th.text_dim,
            Align::Left,
        );
        self.hit(cb_r, Hit::LockedApplyAll);

        let rows: [(Hit, &str, bool); 3] = [
            (Hit::LockedRetry, "Try Again", true),
            (Hit::LockedSkip, "Skip", false),
            (Hit::LockedCancel, "Cancel", false),
        ];
        let first_row = card.t + 156.0;
        for (idx, (hit, lbl, primary)) in rows.into_iter().enumerate() {
            let br = Rect::xywh(
                card.l + 20.0,
                first_row + idx as f32 * 26.0,
                cw - 40.0,
                24.0,
            );
            let fill = if primary {
                if self.hover == hit {
                    th.accent
                } else {
                    th.accent.with_alpha(0.86)
                }
            } else if self.hover == hit {
                th.item_hover
            } else {
                rgba(128, 128, 128, 0.12)
            };
            s.round(br, 5.0, fill);
            if !primary {
                s.stroke(br, 5.0, 1.0, th.divider);
            }
            s.text(
                Rect::new(br.l + 12.0, br.t, br.r - 12.0, br.b),
                lbl,
                Font::Small,
                if primary {
                    rgba(255, 255, 255, 1.0)
                } else {
                    th.text
                },
                Align::Left,
            );
            self.hit(br, hit);
        }
    }

    /// Explorer's rename collision prompt: "An item named ... already exists in this location. Do
    /// you want to replace it?" with Yes / No.
    fn paint_rename_ask(&mut self, s: &mut Scene, _m: &dyn Measure, w: f32, h: f32) {
        let Some(ask) = self.rename_ask.clone() else {
            return;
        };
        let th = self.theme.clone();
        let full = Rect::new(0.0, 0.0, w, h);
        s.fill(full, rgba(0, 0, 0, if th.dark { 0.62 } else { 0.30 }));
        self.hit(full, Hit::None);

        let cw = 430.0f32.min((w - 40.0).max(240.0));
        let ch = 152.0;
        let card = Rect::xywh((w - cw) * 0.5, (h - ch) * 0.5, cw, ch);
        let bg = if th.dark && th.content.r < 0.05 {
            rgba(18, 18, 18, 1.0)
        } else if th.dark {
            rgba(40, 40, 40, 1.0)
        } else {
            rgba(250, 250, 250, 1.0)
        };
        s.round(card.offset(0.0, 6.0), 10.0, rgba(0, 0, 0, 0.45));
        s.round(card, 10.0, bg);
        s.stroke(card, 10.0, 1.0, th.divider.with_alpha(2.0));

        s.glyph(
            Rect::xywh(card.l + 20.0, card.t + 18.0, 24.0, 24.0),
            '\u{E70F}',
            Font::Icon16,
            th.accent,
        );
        s.text(
            Rect::new(card.l + 52.0, card.t + 16.0, card.r - 20.0, card.t + 44.0),
            "Rename Item",
            Font::UiSemibold,
            th.text,
            Align::Left,
        );
        s.text_wrap(
            Rect::new(card.l + 22.0, card.t + 52.0, card.r - 22.0, card.t + 108.0),
            format!(
                "An item named \"{}\" already exists in this location. Do you want to replace it?",
                ask.new_name
            ),
            Font::Small,
            th.text,
        );
        let no_r = Rect::xywh(card.r - 110.0, card.b - 48.0, 88.0, 32.0);
        let yes_r = Rect::xywh(no_r.l - 98.0, card.b - 48.0, 88.0, 32.0);
        s.round(
            yes_r,
            5.0,
            if self.hover == Hit::RenameAskYes {
                th.accent
            } else {
                th.accent.with_alpha(0.86)
            },
        );
        s.text(
            yes_r,
            "Yes",
            Font::Ui,
            rgba(255, 255, 255, 1.0),
            Align::Center,
        );
        self.hit(yes_r, Hit::RenameAskYes);

        let no_bg = if self.hover == Hit::RenameAskNo {
            th.item_hover
        } else {
            rgba(128, 128, 128, 0.14)
        };
        s.round(no_r, 5.0, no_bg);
        s.stroke(no_r, 5.0, 1.0, th.divider);
        s.text(no_r, "No", Font::Ui, th.text, Align::Center);
        self.hit(no_r, Hit::RenameAskNo);
    }

    /// Explorer's second conflict window: "Which files do you want to keep?" with the two versions
    /// side by side, the "same date and size" shortcut, and Continue / Cancel.
    fn paint_compare_card(&mut self, s: &mut Scene, card: &Rect, conf: &crate::ops::JobConflict) {
        let th = self.theme.clone();
        let pick = self.conflict_pick;
        use crate::ops::ConflictChoice as C;

        s.text(
            Rect::new(card.l + 18.0, card.t + 12.0, card.r - 18.0, card.t + 32.0),
            "Which files do you want to keep?",
            Font::UiSemibold,
            th.text,
            Align::Left,
        );
        s.text(
            Rect::new(card.l + 18.0, card.t + 34.0, card.r - 18.0, card.t + 52.0),
            format!(
                "The destination already has a file named \"{}\"",
                conf.file_name
            ),
            Font::Small,
            th.text_dim,
            Align::Left,
        );

        let col_top = card.t + 58.0;
        let col_h = (card.b - 110.0) - col_top;
        let card_w = card.r - card.l;
        let col_w = (card_w - 44.0) * 0.5;
        let cols = [
            (
                card.l + 18.0,
                if conf.src_label.is_empty() {
                    "Files from the source".to_string()
                } else {
                    format!("Files from \"{}\"", conf.src_label)
                },
                conf.src_size,
                conf.src_mtime,
                C::Replace,
                Hit::ConflictPick(C::Replace),
            ),
            (
                card.l + 18.0 + col_w + 8.0,
                if conf.dst_folder.is_empty() {
                    "Files already there".to_string()
                } else {
                    format!("Files already in \"{}\"", conf.dst_folder)
                },
                conf.dst_size,
                conf.dst_mtime,
                C::Skip,
                Hit::ConflictPick(C::Skip),
            ),
        ];
        for (x, head, size, mtime, chosen, hit) in cols.into_iter() {
            let r = Rect::xywh(x, col_top, col_w, col_h);
            let on = pick == chosen;
            s.round(
                r,
                6.0,
                if on {
                    th.accent.with_alpha(0.16)
                } else {
                    rgba(128, 128, 128, 0.08)
                },
            );
            s.stroke(
                r,
                6.0,
                if on { 2.0 } else { 1.0 },
                if on { th.accent } else { th.divider },
            );
            s.text(
                Rect::new(r.l + 10.0, r.t + 8.0, r.r - 10.0, r.t + 26.0),
                head,
                Font::Small,
                th.text,
                Align::Left,
            );
            s.text(
                Rect::new(r.l + 10.0, r.t + 28.0, r.r - 10.0, r.t + 46.0),
                crate::everything_ipc::format_size(size),
                Font::UiSemibold,
                th.text,
                Align::Left,
            );
            s.text(
                Rect::new(r.l + 10.0, r.t + 46.0, r.r - 10.0, r.t + 64.0),
                format!("Modified: {}", fmt_mtime(mtime)),
                Font::Small,
                th.text_dim,
                Align::Left,
            );
            self.hit(r, hit);
        }

        // "Keep both" only exists here, exactly where Explorer puts it - and only when the
        // operation can really rename the incoming item.
        let both_r = Rect::xywh(card.l + 18.0, card.b - 104.0, col_w * 2.0 + 8.0, 22.0);
        let both_on = pick == C::KeepBoth;
        s.glyph(
            Rect::xywh(both_r.l, both_r.t + 3.0, 14.0, 14.0),
            if both_on { '\u{E73E}' } else { '\u{EB4F}' },
            Font::Icon10,
            if both_on { th.accent } else { th.text_dim },
        );
        s.text(
            Rect::new(both_r.l + 20.0, both_r.t, both_r.r, both_r.b),
            "Keep both files",
            Font::Small,
            th.text,
            Align::Left,
        );
        if !conf.no_keep_both {
            self.hit(both_r, Hit::ConflictPick(C::KeepBoth));
        }

        let cb_r = Rect::xywh(card.l + 18.0, card.b - 78.0, card_w - 36.0, 22.0);
        let same_on = crate::ops::get(conf.id)
            .map(|c| c.skip_identical())
            .unwrap_or(false);
        let box_r = Rect::xywh(cb_r.l, cb_r.t + 3.0, 15.0, 15.0);
        if same_on {
            s.round(box_r, 3.0, th.accent);
            s.glyph(box_r, '\u{E73E}', Font::Icon10, rgba(255, 255, 255, 1.0));
        } else {
            s.stroke(box_r, 3.0, 1.0, th.text_dim);
        }
        s.text(
            Rect::new(box_r.r + 8.0, cb_r.t, cb_r.r, cb_r.b),
            "Skip file(s) with the same date and size",
            Font::Small,
            th.text_dim,
            Align::Left,
        );
        self.hit(cb_r, Hit::ConflictSkipSame);

        let cancel_r = Rect::xywh(card.r - 196.0, card.b - 44.0, 88.0, 30.0);
        let go_r = Rect::xywh(card.r - 104.0, card.b - 44.0, 88.0, 30.0);
        s.round(
            go_r,
            5.0,
            if self.hover == Hit::ConflictContinue {
                th.accent
            } else {
                th.accent.with_alpha(0.86)
            },
        );
        s.text(
            go_r,
            "Continue",
            Font::Small,
            rgba(255, 255, 255, 1.0),
            Align::Center,
        );
        self.hit(go_r, Hit::ConflictContinue);
        let cancel_hover = self.hover == Hit::ConflictCompareCancel;
        s.round(
            cancel_r,
            5.0,
            if cancel_hover {
                th.item_hover
            } else {
                rgba(128, 128, 128, 0.12)
            },
        );
        s.stroke(cancel_r, 5.0, 1.0, th.divider);
        s.text(cancel_r, "Cancel", Font::Small, th.text, Align::Center);
        self.hit(cancel_r, Hit::ConflictCompareCancel);
    }

    // ---- Extension change confirmation dialog (Explorer-style warning) ------------------------

    fn paint_ext_warning(&mut self, s: &mut Scene, _m: &dyn Measure, w: f32, h: f32) {
        let Some((_path, new_name, new_ext)) = self.confirm_ext.clone() else {
            return;
        };
        let th = self.theme.clone();
        let full = Rect::new(0.0, 0.0, w, h);
        s.fill(full, rgba(0, 0, 0, if th.dark { 0.62 } else { 0.30 }));
        self.hit(full, Hit::None);

        let cw = 430.0f32.min((w - 40.0).max(240.0));
        let ch = 178.0;
        let card = Rect::xywh((w - cw) * 0.5, (h - ch) * 0.5, cw, ch);
        let bg = if th.dark && th.content.r < 0.05 {
            rgba(18, 18, 18, 1.0)
        } else if th.dark {
            rgba(40, 40, 40, 1.0)
        } else {
            rgba(250, 250, 250, 1.0)
        };
        s.round(card.offset(0.0, 6.0), 10.0, rgba(0, 0, 0, 0.45));
        s.round(card, 10.0, bg);
        s.stroke(card, 10.0, 1.0, th.divider.with_alpha(2.0));

        // Header with warning icon.
        s.glyph(
            Rect::xywh(card.l + 20.0, card.t + 18.0, 24.0, 24.0),
            '\u{E7BA}',
            Font::Icon16,
            rgba(245, 190, 65, 1.0),
        );
        s.text(
            Rect::new(card.l + 52.0, card.t + 16.0, card.r - 20.0, card.t + 44.0),
            "Rename",
            Font::UiSemibold,
            th.text,
            Align::Left,
        );
        let msg = format!(
            "If you change a file name extension to \"{new_ext}\", the file might become unusable.\n\nAre you sure you want to rename it to \"{new_name}\"?"
        );
        s.text_wrap(
            Rect::new(card.l + 22.0, card.t + 54.0, card.r - 22.0, card.t + 118.0),
            msg,
            Font::Small,
            th.text_dim,
        );

        let no_r = Rect::xywh(card.r - 110.0, card.b - 48.0, 88.0, 32.0);
        let yes_r = Rect::xywh(no_r.l - 98.0, card.b - 48.0, 88.0, 32.0);
        s.round(
            yes_r,
            5.0,
            if self.hover == Hit::ExtWarnYes {
                th.accent
            } else {
                th.accent.with_alpha(0.86)
            },
        );
        s.text(
            yes_r,
            "Yes",
            Font::Ui,
            rgba(255, 255, 255, 1.0),
            Align::Center,
        );
        self.hit(yes_r, Hit::ExtWarnYes);

        let no_bg = if self.hover == Hit::ExtWarnNo {
            th.item_hover
        } else {
            rgba(128, 128, 128, 0.14)
        };
        s.round(no_r, 5.0, no_bg);
        s.stroke(no_r, 5.0, 1.0, th.divider);
        s.text(no_r, "No", Font::Ui, th.text, Align::Center);
        self.hit(no_r, Hit::ExtWarnNo);
    }

    // ---- Unified Centered Progress Popup (Minimize + Cancel Each / Cancel All) --------------

    fn paint_jobs_popup(&mut self, s: &mut Scene, _m: &dyn Measure, w: f32, h: f32) {
        let th = self.theme.clone();
        let bg = if th.dark && th.content.r < 0.05 {
            rgba(18, 18, 18, 0.99)
        } else if th.dark {
            rgba(38, 38, 38, 0.99)
        } else {
            rgba(250, 250, 250, 0.99)
        };
        let jobs_snap: Vec<crate::ops::JobProgress> = self.jobs.clone();
        if jobs_snap.is_empty() && self.active_conflict.is_none() {
            return;
        }

        // If minimized (and no blocking conflict), collapse into a compact bottom-right pill.
        if self.jobs_minimized && self.active_conflict.is_none() {
            let total_b: u64 = jobs_snap.iter().map(|j| j.total_bytes).sum();
            let done_b: u64 = jobs_snap.iter().map(|j| j.done_bytes).sum();
            let pct_txt = if total_b > 0 {
                format!(
                    "{:.0}%",
                    (done_b as f32 / total_b as f32 * 100.0).clamp(0.0, 100.0)
                )
            } else {
                "Working".into()
            };
            let pill_w = 228.0f32.min((w - 24.0).max(120.0));
            let pill = Rect::xywh(w - pill_w - 14.0, h - STATUS_H - 44.0, pill_w, 34.0);
            s.round(pill.offset(0.0, 4.0), 8.0, rgba(0, 0, 0, 0.42));
            s.round(pill, 8.0, bg);
            s.stroke(pill, 8.0, 1.0, th.accent.with_alpha(0.65));
            let label = if jobs_snap.len() == 1 {
                format!("1 operation · {pct_txt}")
            } else {
                format!("{} operations · {pct_txt}", jobs_snap.len())
            };
            s.text(
                Rect::new(pill.l + 12.0, pill.t, pill.r - 32.0, pill.b),
                label,
                Font::Small,
                th.text,
                Align::Left,
            );
            s.glyph(
                Rect::xywh(pill.r - 28.0, pill.t, 24.0, 34.0),
                '\u{E70E}',
                Font::Icon10,
                th.text_dim,
            );
            self.hit(pill, Hit::JobsRestore);
            return;
        }

        let card_w = 480.0f32.min((w - 32.0).max(240.0));
        let conf_h = if self.active_conflict.is_some() {
            212.0
        } else {
            0.0
        };
        let header_h = if !jobs_snap.is_empty() { 44.0 } else { 0.0 };
        let row_h = 84.0;
        let max_rows = jobs_snap.len().min(5);
        let body_h = max_rows as f32 * row_h;
        let container_h = if !jobs_snap.is_empty() {
            header_h + body_h + 10.0
        } else {
            0.0
        };
        let gap = if conf_h > 0.0 && container_h > 0.0 {
            12.0
        } else {
            0.0
        };
        let total_h = conf_h + gap + container_h;

        if self.active_conflict.is_some() {
            let full = Rect::new(0.0, 0.0, w, h);
            s.fill(full, rgba(0, 0, 0, if th.dark { 0.45 } else { 0.22 }));
            self.hit(full, Hit::None);
        }

        let left_x = ((w - card_w) * 0.5).max(16.0);
        let mut cur_y = ((h - total_h) * 0.5).max(48.0);

        // Centered conflict resolution prompt.
        if let Some(conf) = self
            .active_conflict
            .clone()
            .filter(|_| self.active_locked.is_none())
        {
            // The compare view needs room for both file panels; Explorer grows too.
            let ch = if self.conflict_compare { 250.0 } else { 212.0 };
            let card = Rect::xywh(left_x, cur_y, card_w, ch);
            s.round(card.offset(0.0, 6.0), 10.0, rgba(0, 0, 0, 0.48));
            s.round(card, 10.0, bg);
            s.stroke(card, 10.0, 1.0, rgba(245, 190, 65, 0.62));
            self.hit(card, Hit::None);

            // Wording follows Explorer's "Replace or Skip Files" dialog, including its plural
            // forms once more than one conflict is queued.
            s.text(
                Rect::new(card.l + 18.0, card.t + 12.0, card.r - 18.0, card.t + 32.0),
                "Replace or Skip Files",
                Font::UiSemibold,
                th.text,
                Align::Left,
            );
            // Explorer names the clashing file here regardless of how many conflicts are queued;
            // only its command rows change to the plural forms.
            let head = format!(
                "The destination already has a file named \"{}\"",
                conf.file_name
            );
            s.text(
                Rect::new(card.l + 18.0, card.t + 34.0, card.r - 18.0, card.t + 52.0),
                head,
                Font::Small,
                th.text,
                Align::Left,
            );
            let existing = if conf.dst_folder.is_empty() {
                format!(
                    "Existing: {}  \u{00B7}  {}",
                    crate::everything_ipc::format_size(conf.dst_size),
                    fmt_mtime(conf.dst_mtime),
                )
            } else {
                format!(
                    "Existing in \"{}\": {}  \u{00B7}  {}",
                    conf.dst_folder,
                    crate::everything_ipc::format_size(conf.dst_size),
                    fmt_mtime(conf.dst_mtime),
                )
            };
            let incoming = format!(
                "Incoming: {}  \u{00B7}  {}",
                crate::everything_ipc::format_size(conf.src_size),
                fmt_mtime(conf.src_mtime),
            );
            s.text(
                Rect::new(card.l + 18.0, card.t + 56.0, card.r - 18.0, card.t + 72.0),
                existing,
                Font::Small,
                th.text_dim,
                Align::Left,
            );
            s.text(
                Rect::new(card.l + 18.0, card.t + 72.0, card.r - 18.0, card.t + 88.0),
                incoming,
                Font::Small,
                th.text_dim,
                Align::Left,
            );

            let cb_r = Rect::xywh(card.l + 18.0, card.t + 88.0, card_w - 36.0, 22.0);
            let box_r = Rect::xywh(cb_r.l, cb_r.t + 4.0, 15.0, 15.0);
            if self.conflict_apply_all {
                s.round(box_r, 3.0, th.accent);
                s.glyph(box_r, '\u{E73E}', Font::Icon10, rgba(255, 255, 255, 1.0));
            } else {
                s.stroke(box_r, 3.0, 1.0, th.text_dim);
            }
            s.text(
                Rect::new(box_r.r + 8.0, cb_r.t, cb_r.r, cb_r.b),
                "Do this for all conflicts",
                Font::Small,
                th.text_dim,
                Align::Left,
            );
            self.hit(cb_r, Hit::ConflictApplyAll);

            let plural = conf.remaining > 0;
            if self.conflict_compare {
                self.paint_compare_card(s, &card, &conf);
            } else {
                // Explorer lists its commands as full-width rows, which also gives the long labels
                // room that three side-by-side buttons never have.
                let row_w = card_w - 36.0;
                let first_row = card.t + 116.0;
                let rows: [(Hit, &str, bool); 3] = [
                    (
                        Hit::ConflictChoice(conf.id, crate::ops::ConflictChoice::Replace),
                        if plural {
                            "Replace the files in the destination"
                        } else {
                            "Replace the file in the destination"
                        },
                        true,
                    ),
                    (
                        Hit::ConflictChoice(conf.id, crate::ops::ConflictChoice::Skip),
                        if plural {
                            "Skip these files"
                        } else {
                            "Skip this file"
                        },
                        false,
                    ),
                    (
                        Hit::ConflictCompare(conf.id),
                        "Compare info for both files",
                        false,
                    ),
                ];
                for (idx, (hit, lbl, primary)) in rows.into_iter().enumerate() {
                    let br = Rect::xywh(card.l + 18.0, first_row + idx as f32 * 30.0, row_w, 26.0);
                    let fill = if primary {
                        if self.hover == hit {
                            th.accent
                        } else {
                            th.accent.with_alpha(0.86)
                        }
                    } else if self.hover == hit {
                        th.item_hover
                    } else {
                        rgba(128, 128, 128, 0.12)
                    };
                    s.round(br, 5.0, fill);
                    if !primary {
                        s.stroke(br, 5.0, 1.0, th.divider);
                    }
                    s.text(
                        Rect::new(br.l + 12.0, br.t, br.r - 12.0, br.b),
                        lbl,
                        Font::Small,
                        if primary {
                            rgba(255, 255, 255, 1.0)
                        } else {
                            th.text
                        },
                        Align::Left,
                    );
                    self.hit(br, hit);
                }
            }
            cur_y = card.b + gap;
        }

        if jobs_snap.is_empty() {
            return;
        }

        // Single unified card containing ALL active operations!
        let card = Rect::xywh(left_x, cur_y, card_w, container_h);
        s.round(card.offset(0.0, 6.0), 10.0, rgba(0, 0, 0, 0.48));
        s.round(card, 10.0, bg);
        s.stroke(card, 10.0, 1.0, th.divider.with_alpha(1.8));
        self.hit(card, Hit::None);

        let hdr_title = if jobs_snap.len() == 1 {
            "1 operation in progress".to_string()
        } else {
            format!("{} operations in progress", jobs_snap.len())
        };
        s.text(
            Rect::new(
                card.l + 18.0,
                card.t + 6.0,
                card.r - 146.0,
                card.t + header_h,
            ),
            hdr_title,
            Font::UiSemibold,
            th.text,
            Align::Left,
        );

        // Minimize button (—)
        let min_r = Rect::xywh(card.r - 122.0, card.t + 9.0, 26.0, 26.0);
        self.button_bg(s, min_r, Hit::JobsMinimize);
        s.glyph(min_r, '\u{E921}', Font::Icon10, th.text);
        self.hit(min_r, Hit::JobsMinimize);

        // Cancel all button
        let cancel_all_r = Rect::xywh(card.r - 90.0, card.t + 9.0, 74.0, 26.0);
        let ca_bg = if self.hover == Hit::JobsCancelAll {
            rgba(220, 60, 50, 0.25)
        } else {
            rgba(128, 128, 128, 0.14)
        };
        s.round(cancel_all_r, 5.0, ca_bg);
        s.stroke(cancel_all_r, 5.0, 1.0, th.divider);
        s.text(
            cancel_all_r,
            "Cancel all",
            Font::Small,
            th.text,
            Align::Center,
        );
        self.hit(cancel_all_r, Hit::JobsCancelAll);

        s.line(
            card.l + 14.0,
            card.t + header_h,
            card.r - 14.0,
            card.t + header_h,
            1.0,
            th.divider,
        );

        let mut ry = card.t + header_h + 4.0;
        for (idx, job) in jobs_snap.iter().take(max_rows).enumerate() {
            if idx > 0 {
                s.line(card.l + 18.0, ry, card.r - 18.0, ry, 1.0, th.divider);
            }
            // Title + per-job Pause/Resume + Cancel.
            s.text(
                Rect::new(card.l + 18.0, ry + 6.0, card.r - 86.0, ry + 26.0),
                job.title.clone(),
                Font::UiSemibold,
                th.text,
                Align::Left,
            );
            let cancel_r = Rect::xywh(card.r - 40.0, ry + 4.0, 26.0, 24.0);
            self.button_bg(s, cancel_r, Hit::JobCancel(job.id));
            s.glyph(cancel_r, glyph::CANCEL, Font::Icon10, th.text);
            self.hit(cancel_r, Hit::JobCancel(job.id));

            if matches!(
                job.kind,
                crate::ops::JobKind::Copy
                    | crate::ops::JobKind::Move
                    | crate::ops::JobKind::Extract
            ) {
                let pause_r = Rect::xywh(cancel_r.l - 30.0, ry + 4.0, 26.0, 24.0);
                self.button_bg(s, pause_r, Hit::JobPause(job.id));
                s.glyph(
                    pause_r,
                    if job.paused { glyph::PLAY } else { '\u{E769}' },
                    Font::Icon10,
                    th.text,
                );
                self.hit(pause_r, Hit::JobPause(job.id));
            }

            let bar = Rect::xywh(card.l + 18.0, ry + 32.0, card_w - 36.0, 7.0);
            s.round(bar, 3.5, rgba(128, 128, 128, 0.25));
            let frac = if job.total_bytes > 0 {
                (job.done_bytes as f32 / job.total_bytes as f32).clamp(0.0, 1.0)
            } else if job.total_files > 0 {
                (job.done_files as f32 / job.total_files as f32).clamp(0.0, 1.0)
            } else if job.indeterminate {
                0.45
            } else {
                0.0
            };
            let fill_col = if job.paused {
                rgba(245, 190, 65, 1.0)
            } else {
                th.accent
            };
            if frac > 0.01 {
                s.round(
                    Rect::xywh(bar.l, bar.t, (bar.w() * frac).max(7.0), bar.h()),
                    3.5,
                    fill_col,
                );
            }

            let eta_text = if job.paused {
                String::from("Paused")
            } else if job.total_bytes > 0 && job.speed_bps > 0 && job.done_bytes < job.total_bytes {
                let rem_secs = (job.total_bytes - job.done_bytes) / job.speed_bps.max(1);
                format_eta(rem_secs)
            } else if job.total_bytes > 0 && job.done_bytes >= job.total_bytes {
                String::from("Finishing...")
            } else {
                String::from("Calculating time remaining...")
            };
            let pct = if job.total_bytes > 0 {
                format!("{:.0}%", frac * 100.0)
            } else {
                String::new()
            };
            let speed = if job.speed_bps > 0 && !job.paused {
                format!("{}/s", crate::everything_ipc::format_size(job.speed_bps))
            } else {
                String::new()
            };
            let meta = match job.kind {
                crate::ops::JobKind::Extract => {
                    if !pct.is_empty() {
                        format!("{pct}  ·  {eta_text}")
                    } else {
                        eta_text
                    }
                }
                _ => {
                    let mut parts = Vec::new();
                    if !pct.is_empty() {
                        parts.push(pct);
                    }
                    if !speed.is_empty() {
                        parts.push(speed);
                    }
                    parts.push(eta_text);
                    parts.join("  ·  ")
                }
            };
            s.text(
                Rect::new(card.l + 18.0, ry + 43.0, card.r - 18.0, ry + 61.0),
                meta,
                Font::Small,
                th.text_dim,
                Align::Left,
            );
            let sub_right = if job.total_files > 0 {
                format!(
                    "{}/{} items  ·  {}",
                    job.done_files,
                    job.total_files,
                    crate::everything_ipc::format_size(job.done_bytes)
                )
            } else {
                crate::everything_ipc::format_size(job.done_bytes)
            };
            s.text(
                Rect::new(card.l + 18.0, ry + 61.0, card.r - 180.0, ry + 79.0),
                job.current_file.clone(),
                Font::Small,
                th.text_dim,
                Align::Left,
            );
            s.text(
                Rect::new(card.r - 175.0, ry + 61.0, card.r - 18.0, ry + 79.0),
                sub_right,
                Font::Small,
                th.text_dim,
                Align::Right,
            );
            ry += row_h;
        }
    }

    fn paint_header(&mut self, s: &mut Scene, r: Rect) {
        let th = self.theme.clone();
        let view = self.tab().view.clone();
        let in_bin = self.tab().loc == Location::RecycleBin;
        let mut x = r.l + 4.0;
        self.geo.cols.clear();
        self.hit(r, Hit::HeaderArea);
        s.clip(r);
        for (i, (col, w)) in view.cols.iter().enumerate() {
            let cr = Rect::new(x, r.t, x + w, r.b);
            self.geo.cols.push((cr.l, cr.r));
            let hot = self.hover == Hit::Header(i);
            if hot {
                s.fill(cr, th.hover);
            }
            // Always-visible separators show where columns can be resized.
            s.line(
                cr.r - 0.5,
                r.t + 8.0,
                cr.r - 0.5,
                r.b - 8.0,
                1.0,
                th.divider,
            );
            let align = if col.right_aligned() {
                Align::Right
            } else {
                Align::Left
            };
            let label_r = if col.right_aligned() {
                Rect::new(cr.l + 8.0, cr.t, cr.r - 10.0, cr.b)
            } else {
                Rect::new(cr.l + 10.0, cr.t, cr.r - 8.0, cr.b)
            };
            s.text(label_r, col.title_in(in_bin), Font::Ui, th.text_dim, align);
            if view.sort == *col {
                let g = if view.asc {
                    glyph::CHEVRON_U
                } else {
                    glyph::CHEVRON_D
                };
                s.glyph(
                    Rect::xywh(cr.cx() - 6.0, r.t + 2.0, 12.0, 10.0),
                    g,
                    Font::Icon8,
                    th.text_dim,
                );
            }
            self.hits.push((cr, Hit::Header(i)));
            self.hits.push((
                Rect::new(cr.r - 4.0, r.t, cr.r + 4.0, r.b),
                Hit::HeaderEdge(i),
            ));
            x += w;
        }
        s.unclip();
    }

    #[allow(clippy::too_many_arguments)]
    fn paint_item(
        &mut self,
        s: &mut Scene,
        m: &dyn Measure,
        g: &Grid,
        pos: usize,
        cell: Rect,
        hr: Rect,
        renaming: bool,
    ) {
        let th = self.theme.clone();
        let t = self.tab();
        let idx = t.order[pos] as usize;
        let e: Entry = t.entries[idx].clone();
        let selected = t.sel[idx];
        let focused = t.focus == Some(pos);
        let hovered = self.hover == Hit::Item(pos);
        let dropping = self.drop_target.as_deref() == Some(e.path.as_path());
        let cut = self.cut.contains(&e.path);
        let show_ext = self.cfg.show_extensions;
        if renaming {
            // Hide the selection highlight color completely while renaming; it returns right after.
        } else if selected || dropping {
            s.round(
                hr,
                HQ,
                if hovered {
                    th.item_sel_hover
                } else {
                    th.item_sel
                },
            );
            if th.item_sel_border.a > 0.0 && focused && self.window_active {
                s.stroke(hr, HQ, 1.0, th.item_sel_border);
            }
        } else if hovered {
            s.round(hr, HQ, th.item_hover);
        } else if focused
            && self.focus == Focus::Items
            && self.window_active
            && t.selection_count() == 0
        {
            s.stroke(hr, HQ, 1.0, th.divider);
        }
        let fg = if selected && !renaming {
            th.item_sel_text
        } else {
            th.text
        };
        let opacity = if cut || e.hidden() { 0.5 } else { 1.0 };
        let name = e.display_name(show_ext).to_string();
        match g.mode {
            ViewMode::Details => {
                let cols = self.tab().view.cols.clone();
                let mut x = cell.l + 4.0;
                for (i, (col, w)) in cols.iter().enumerate() {
                    let cr = Rect::new(x, cell.t, x + w, cell.b);
                    x += w;
                    if i == 0 {
                        let ir = Rect::xywh(cr.l + 10.0, cr.cy() - 8.0, 16.0, 16.0);
                        self.paint_icon(s, &e, ir, 16.0, opacity);
                        let tr = Rect::new(ir.r + 8.0, cr.t, cr.r - 6.0, cr.b);
                        if renaming {
                            let max_r = (self.geo.items.r - 16.0).max(cr.r);
                            let box_r = (tr.l + 320.0).max(cr.r).min(max_r);
                            self.paint_rename(
                                s,
                                m,
                                Rect::new(tr.l - 3.0, cr.t + 2.0, box_r, cr.b - 2.0),
                            );
                        } else {
                            s.text(tr, name.clone(), Font::Ui, fg, Align::Left);
                        }
                        continue;
                    }
                    let text = if *col == Column::Folder && self.tab().loc == Location::RecycleBin {
                        self.tab()
                            .trash_orig
                            .get(&e.path)
                            .cloned()
                            .unwrap_or_default()
                    } else {
                        column_text(&e, *col)
                    };
                    if text.is_empty() {
                        continue;
                    }
                    let (align, tr) = if col.right_aligned() {
                        (Align::Right, Rect::new(cr.l + 6.0, cr.t, cr.r - 10.0, cr.b))
                    } else {
                        (Align::Left, Rect::new(cr.l + 10.0, cr.t, cr.r - 6.0, cr.b))
                    };
                    s.text(
                        tr,
                        text,
                        Font::Ui,
                        if selected { fg } else { th.text_dim },
                        align,
                    );
                }
            }
            ViewMode::List | ViewMode::Small => {
                let ir = Rect::xywh(hr.l + 6.0, hr.cy() - 8.0, 16.0, 16.0);
                self.paint_icon(s, &e, ir, 16.0, opacity);
                let tr = Rect::new(ir.r + 6.0, hr.t, hr.r - 4.0, hr.b);
                if renaming {
                    self.paint_rename(
                        s,
                        m,
                        Rect::new(tr.l - 3.0, hr.t + 2.0, tr.r + 40.0, hr.b - 2.0),
                    );
                } else {
                    s.text(tr, name, Font::Ui, fg, Align::Left);
                }
            }
            ViewMode::Tiles => {
                let ir = Rect::xywh(hr.l + 8.0, hr.cy() - 24.0, 48.0, 48.0);
                self.paint_icon(s, &e, ir, 48.0, opacity);
                let x = ir.r + 10.0;
                let tx = Rect::new(x, hr.t, hr.r - 8.0, hr.b);
                if let Some((total, free)) = e.drive {
                    s.text(
                        Rect::new(tx.l, hr.t + 8.0, tx.r, hr.t + 26.0),
                        name,
                        Font::Ui,
                        fg,
                        Align::Left,
                    );
                    if total > 0 {
                        let bar = Rect::new(tx.l, hr.t + 30.0, tx.r.min(tx.l + 190.0), hr.t + 42.0);
                        let used = 1.0 - free as f32 / total as f32;
                        s.fill(bar, th.usage_track);
                        let color = if (free as f32) < total as f32 * 0.1 {
                            th.usage_full
                        } else {
                            th.usage
                        };
                        s.fill(
                            Rect::new(bar.l, bar.t, bar.l + bar.w() * used, bar.b),
                            color,
                        );
                        s.stroke(bar, 0.0, 1.0, th.usage_border);
                        let info =
                            format!("{} free of {}", format_bytes(free), format_bytes(total));
                        s.text(
                            Rect::new(tx.l, hr.t + 44.0, tx.r, hr.t + 62.0),
                            info,
                            Font::Small,
                            th.text_dim,
                            Align::Left,
                        );
                    }
                } else if renaming {
                    self.paint_rename(s, m, Rect::new(tx.l - 3.0, hr.t + 6.0, tx.r, hr.t + 30.0));
                } else {
                    s.text(
                        Rect::new(tx.l, hr.t + 8.0, tx.r, hr.t + 26.0),
                        name,
                        Font::Ui,
                        fg,
                        Align::Left,
                    );
                    s.text(
                        Rect::new(tx.l, hr.t + 26.0, tx.r, hr.t + 44.0),
                        e.type_name.to_string(),
                        Font::Small,
                        th.text_dim,
                        Align::Left,
                    );
                    if !e.is_dir {
                        s.text(
                            Rect::new(tx.l, hr.t + 43.0, tx.r, hr.t + 61.0),
                            format_bytes(e.size),
                            Font::Small,
                            th.text_dim,
                            Align::Left,
                        );
                    }
                }
            }
            _ => {
                let isz = g.mode.icon();
                let ir = Rect::xywh(cell.cx() - isz / 2.0, cell.t + 6.0, isz, isz);
                self.paint_icon(s, &e, ir, isz, opacity);
                let tr = Rect::new(hr.l + 4.0, ir.b + 4.0, hr.r - 4.0, hr.b - 2.0);
                if renaming {
                    self.paint_rename(s, m, Rect::new(hr.l - 6.0, tr.t, hr.r + 6.0, tr.t + 24.0));
                } else {
                    s.text_wrap(tr, name, Font::Ui, fg);
                }
            }
        }
    }

    fn paint_icon(&self, s: &mut Scene, e: &Entry, r: Rect, dip: f32, opacity: f32) {
        if let Thumb::Ready(id, _) = e.thumb {
            if self.tab().view.mode.shows_thumbnails() {
                s.image(r, ImageKey::Thumb(id), opacity);
                if e.is_admin {
                    if let Some(shield) = crate::icons::shield_icon_key() {
                        let b = (dip * 0.42).clamp(10.0, 18.0);
                        s.image(
                            Rect::xywh(r.r - b + 2.0, r.b - b + 2.0, b, b),
                            shield,
                            opacity,
                        );
                    }
                }
                return;
            }
        }
        if e.icon >= 0 {
            s.image(r, self.icon_key(e.icon, dip), opacity);
        }
        // Native Windows UAC shield badge beside executables requiring admin rights.
        if e.is_admin {
            if let Some(shield) = crate::icons::shield_icon_key() {
                let b = (dip * 0.56).clamp(10.0, 18.0);
                s.image(
                    Rect::xywh(r.r - b + 3.0, r.b - b + 2.0, b, b),
                    shield,
                    opacity,
                );
            }
        }
    }

    fn paint_rename(&mut self, s: &mut Scene, m: &dyn Measure, r: Rect) {
        let th = self.theme.clone();
        s.fill(
            r,
            th.field.with_alpha(1.0).max_alpha(if th.dark {
                rgba(32, 32, 32, 1.0)
            } else {
                rgba(255, 255, 255, 1.0)
            }),
        );
        s.stroke(r, 2.0, 1.0, th.accent);
        let tr = Rect::new(r.l + 4.0, r.t, r.r - 4.0, r.b);
        self.geo.rename_text = tr;
        self.hits.push((r, Hit::Rename));
        let caret = self.caret_on;
        if let Some((_, f)) = self.rename.as_mut() {
            f.paint(s, tr, m, Font::Ui, &th, true, caret);
        }
    }

    // ---- status bar ---------------------------------------------------------------------------

    fn paint_status(&mut self, s: &mut Scene, m: &dyn Measure, r: Rect) {
        let th = self.theme.clone();
        let t = self.tab();
        let n = t.order.len();
        let mut text = format!("{} {}", n, if n == 1 { "item" } else { "items" });
        let k = t.selection_count();
        if k > 0 {
            text.push_str(&format!(
                "    {} {} selected",
                k,
                if k == 1 { "item" } else { "items" }
            ));
            let files: Vec<&Entry> = t
                .order
                .iter()
                .filter(|&&i| t.sel[i as usize])
                .map(|&i| &t.entries[i as usize])
                .collect();
            if files.iter().all(|e| !e.is_dir) {
                let total: u64 = files.iter().map(|e| e.size).sum();
                text.push_str(&format!("  {}", format_bytes(total)));
            }
        }
        if matches!(t.loc, Location::Search { .. }) {
            if let Some(st) = crate::index::status() {
                text.push_str(&format!("    {st}…"));
            } else if t.loading {
                text.push_str("    Searching...");
            }
            if n >= crate::index::MAX_RESULTS {
                text.push_str("    (showing the first 200,000)");
            }
        }
        s.text(
            Rect::new(r.l + 12.0, r.t, r.r - 90.0, r.b),
            text,
            Font::Small,
            th.text,
            Align::Left,
        );
        let mode = t.view.mode;
        let b1 = Rect::xywh(r.r - 66.0, r.t + 1.0, 28.0, r.h() - 2.0);
        let b2 = Rect::xywh(r.r - 36.0, r.t + 1.0, 28.0, r.h() - 2.0);
        for (b, hit, g, on) in [
            (
                b1,
                Hit::StatusDetails,
                glyph::DETAILS,
                mode == ViewMode::Details,
            ),
            (b2, Hit::StatusTiles, glyph::TILES, mode == ViewMode::Large),
        ] {
            if on {
                s.round(b, HQ, th.item_sel);
            }
            self.button_bg(s, b, hit);
            s.glyph(b, g, Font::Icon12, th.text);
            self.hit(b, hit);
        }
        let _ = m;
    }
}

trait MaxAlpha {
    fn max_alpha(self, opaque: Color) -> Color;
}

impl MaxAlpha for Color {
    /// Composites a translucent fill over an opaque base (rename box must hide what's under it).
    fn max_alpha(self, base: Color) -> Color {
        let a = self.a;
        Color {
            r: self.r * a + base.r * (1.0 - a),
            g: self.g * a + base.g * (1.0 - a),
            b: self.b * a + base.b * (1.0 - a),
            a: 1.0,
        }
    }
}

fn format_eta(secs: u64) -> String {
    if secs < 5 {
        "About 5 seconds remaining".into()
    } else if secs < 60 {
        format!("About {} seconds remaining", secs.div_ceil(5) * 5)
    } else if secs < 3600 {
        let m = (secs + 30) / 60;
        if m == 1 {
            "About 1 minute remaining".into()
        } else {
            format!("About {m} minutes remaining")
        }
    } else {
        let h = secs / 3600;
        let m = (secs % 3600) / 60;
        format!("About {h}h {m}m remaining")
    }
}

pub fn column_text(e: &Entry, col: Column) -> String {
    match col {
        Column::Name => e.name.clone(),
        Column::Modified => format_date(e.modified),
        Column::Type => e.type_name.to_string(),
        Column::Size => {
            if e.size_known {
                crate::everything_ipc::format_size(e.size)
            } else {
                String::new()
            }
        }
        Column::Folder => e
            .path
            .parent()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default(),
        Column::Total => e.drive.map(|d| format_bytes(d.0)).unwrap_or_default(),
        Column::Free => e.drive.map(|d| format_bytes(d.1)).unwrap_or_default(),
    }
}
