//! Input handling and the actions behind buttons, menus and shortcuts.

use std::path::{Path, PathBuf};
use std::time::Instant;

use crate::fs::Column;
use crate::scene::{Font, Measure};
use crate::shell::{self, Op};

use super::layout::*;
use super::tab::Location;
use super::textfield::{FieldAction, TextField};
use super::{
    App, Button, Cmd, Cursor, Drag, Effect, Focus, Hit, Input, MenuKind, Mods, ViewMode,
    TIMER_CARET, TIMER_LOADING, TIMER_REFRESH, TIMER_SEARCH,
};

// Menu command ids.
const M_VIEW: u32 = 100;
const M_COMPACT: u32 = 120;
const M_HIDDEN: u32 = 121;
const M_EXT: u32 = 122;
const M_PREVIEW: u32 = 123;
const M_SORT: u32 = 200;
const M_ASC: u32 = 220;
const M_DESC: u32 = 221;
const M_NEW_FOLDER: u32 = 300;
const M_NEW_TEXT: u32 = 301;
const M_SELECT_ALL: u32 = 400;
const M_SELECT_NONE: u32 = 401;
const M_INVERT: u32 = 402;
const M_PROPERTIES: u32 = 403;
const M_TERMINAL: u32 = 404;
const M_PIN: u32 = 405;
const M_COPY_PATH: u32 = 406;
const M_PROTECTED: u32 = 407;
const M_THUMB_STORE: u32 = 408;
const M_THEME: u32 = 410; // +0 system, +1 light, +2 dark, +3 oled
const M_MICA: u32 = 414;
const M_NEW_WINDOW: u32 = 415;
const M_SETTINGS: u32 = 416;
const M_FOLDERS_TOP: u32 = 417;
const M_CRUMB: u32 = 500;
const M_SUB_ALL: u32 = 800;
const M_SUB_HERE: u32 = 801;
const M_DATE: u32 = 810;
const M_KIND: u32 = 830;
const M_SIZE: u32 = 850;
const M_SYSTEM: u32 = 870;
const M_INDEX: u32 = 872;
const M_TAB_CLOSE: u32 = 600;
const M_TAB_OTHERS: u32 = 601;
const M_TAB_DUP: u32 = 602;
pub const M_OPEN_TAB: u32 = 700;
pub const M_OPEN_WINDOW: u32 = 701;
pub const M_ITEM_COPY_PATH: u32 = 702;
pub const M_ITEM_PIN: u32 = 703;
pub const M_REFRESH: u32 = 704;
pub const M_PASTE: u32 = 705;
pub const M_RUN_ADMIN: u32 = 706;
pub const M_EXTRACT_HERE: u32 = 707;
pub const M_EXTRACT_FOLDER: u32 = 708;
pub const M_TRASH_RESTORE: u32 = 709;
pub const M_TRASH_DELETE: u32 = 710;
pub const M_TRASH_EMPTY: u32 = 711;
// Modern Windows 11-style context menu action ids.
pub const M_CTX_OPEN: u32 = 900;
pub const M_CTX_OPEN_WITH: u32 = 901;
pub const M_CTX_CUT: u32 = 902;
pub const M_CTX_COPY: u32 = 903;
pub const M_CTX_RENAME: u32 = 904;
pub const M_CTX_DELETE: u32 = 905;
pub const M_CTX_DELETE_PERM: u32 = 906;
pub const M_CTX_PASTE: u32 = 907;
pub const M_CTX_COPY_PATH: u32 = 908;
pub const M_CTX_TERMINAL: u32 = 909;
pub const M_CTX_PIN: u32 = 910;
pub const M_CTX_PROPS: u32 = 911;
pub const M_CTX_MORE_CLASSIC: u32 = 912;
pub const M_CTX_NEW_FOLDER: u32 = 913;
pub const M_CTX_NEW_TEXT: u32 = 914;
pub const M_CTX_REFRESH: u32 = 915;
pub const M_CTX_SELECT_ALL: u32 = 916;
pub const M_CTX_ADMIN: u32 = 917;
pub const M_CTX_OPEN_TAB: u32 = 918;
pub const M_CTX_OPEN_WIN: u32 = 919;
pub const M_CTX_EXTRACT_HERE: u32 = 920;
pub const M_CTX_EXTRACT_DIR: u32 = 921;
pub const M_CTX_SETTINGS: u32 = 922;
pub const M_CTX_COMPRESS_ZIP: u32 = 923;
pub const M_CTX_NOTEPAD: u32 = 924;
pub const M_CTX_NPP: u32 = 925;
pub const M_CTX_VSCODE: u32 = 926;
pub const M_CTX_WINRAR: u32 = 927;
pub const M_CTX_7ZIP: u32 = 928;
pub const M_CTX_OPEN_LOC: u32 = 929;
// WinRAR cascading submenu actions.
pub const M_CTX_WINRAR_OPEN: u32 = 930;
pub const M_CTX_WINRAR_EXTRACT_FILES: u32 = 931;
pub const M_CTX_WINRAR_EXTRACT_HERE: u32 = 932;
pub const M_CTX_WINRAR_EXTRACT_DIR: u32 = 933;
pub const M_CTX_WINRAR_TEST: u32 = 934;
pub const M_CTX_WINRAR_ADD: u32 = 935;
pub const M_CTX_WINRAR_ADD_RAR: u32 = 936;
pub const M_CTX_WINRAR_ADD_ZIP: u32 = 937;
// 7-Zip cascading submenu actions.
pub const M_CTX_7Z_OPEN: u32 = 940;
pub const M_CTX_7Z_EXTRACT_FILES: u32 = 941;
pub const M_CTX_7Z_EXTRACT_HERE: u32 = 942;
pub const M_CTX_7Z_EXTRACT_DIR: u32 = 943;
pub const M_CTX_7Z_TEST: u32 = 944;
pub const M_CTX_7Z_ADD: u32 = 945;
pub const M_CTX_7Z_ADD_7Z: u32 = 946;
pub const M_CTX_7Z_ADD_ZIP: u32 = 947;
// Background View / Sort cascading submenu actions.
pub const M_CTX_VIEW_BASE: u32 = 960;
pub const M_CTX_SORT_NAME: u32 = 970;
pub const M_CTX_SORT_DATE: u32 = 971;
pub const M_CTX_SORT_TYPE: u32 = 972;
pub const M_CTX_SORT_SIZE: u32 = 973;
pub const M_CTX_SORT_ASC: u32 = 974;
pub const M_CTX_SORT_DESC: u32 = 975;

fn reg_app_path(exe_name: &str) -> Option<PathBuf> {
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::ERROR_SUCCESS;
    use windows::Win32::System::Registry::{
        RegGetValueW, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ,
    };
    let subkey = format!(r"SOFTWARE\Microsoft\Windows\CurrentVersion\App Paths\{exe_name}");
    let wsub = crate::platform::wide(&subkey);
    for root in [HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE] {
        let mut buf = [0u16; 1024];
        let mut sz = std::mem::size_of_val(&buf) as u32;
        let st = unsafe {
            RegGetValueW(
                root,
                PCWSTR(wsub.as_ptr()),
                PCWSTR::null(),
                RRF_RT_REG_SZ,
                None,
                Some(buf.as_mut_ptr() as *mut _),
                Some(&mut sz),
            )
        };
        if st == ERROR_SUCCESS {
            let s = crate::platform::from_wide(&buf);
            let cleaned = s.trim().trim_matches('"');
            if !cleaned.is_empty() {
                let p = PathBuf::from(cleaned);
                if p.exists() {
                    return Some(p);
                }
            }
        }
    }
    None
}

fn find_in_path(exe_name: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let cand = dir.join(exe_name);
        if cand.exists() {
            return Some(cand);
        }
    }
    None
}

fn find_installed_exe(exe_name: &str, candidates: &[&str]) -> Option<PathBuf> {
    if let Some(p) = reg_app_path(exe_name) {
        return Some(p);
    }
    if let Some(p) = find_in_path(exe_name) {
        return Some(p);
    }
    candidates.iter().find_map(|s| {
        let p = PathBuf::from(s);
        p.exists().then_some(p)
    })
}

fn find_npp() -> Option<PathBuf> {
    find_installed_exe(
        "notepad++.exe",
        &[
            r"C:\Program Files\Notepad++\notepad++.exe",
            r"C:\Program Files (x86)\Notepad++\notepad++.exe",
        ],
    )
}

fn find_vscode() -> Option<PathBuf> {
    if let Some(p) = find_installed_exe(
        "Code.exe",
        &[r"C:\Program Files\Microsoft VS Code\Code.exe"],
    ) {
        return Some(p);
    }
    std::env::var("LOCALAPPDATA")
        .ok()
        .map(|local| PathBuf::from(format!(r"{local}\Programs\Microsoft VS Code\Code.exe")))
        .filter(|p| p.exists())
}

fn find_winrar() -> Option<PathBuf> {
    find_installed_exe(
        "WinRAR.exe",
        &[
            r"C:\Program Files\WinRAR\WinRAR.exe",
            r"C:\Program Files (x86)\WinRAR\WinRAR.exe",
        ],
    )
}

fn cached_app_icon(path: &Path) -> Option<crate::scene::ImageKey> {
    use std::collections::HashMap;
    use std::sync::{Mutex, OnceLock};
    static CACHE: OnceLock<Mutex<HashMap<String, i32>>> = OnceLock::new();
    let key = crate::platform::folder_key(path);
    let idx = {
        let mut g = CACHE
            .get_or_init(Default::default)
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(&i) = g.get(&key) {
            i
        } else {
            let i = crate::icons::path_icon(path, false);
            if i >= 0 {
                g.insert(key, i);
            }
            i
        }
    };
    (idx >= 0).then_some(crate::scene::ImageKey::SysIcon {
        index: idx,
        list: crate::icons::LIST_SMALL,
    })
}

fn find_notepad() -> Option<PathBuf> {
    let sys = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into());
    let p = PathBuf::from(sys).join("System32").join("notepad.exe");
    p.exists().then_some(p)
}

fn find_7zip() -> Option<PathBuf> {
    find_installed_exe(
        "7zFM.exe",
        &[
            r"C:\Program Files\7-Zip\7zFM.exe",
            r"C:\Program Files (x86)\7-Zip\7zFM.exe",
        ],
    )
}

const VK_BACK: u32 = 0x08;
const VK_TAB: u32 = 0x09;
const VK_RETURN: u32 = 0x0D;
const VK_ESCAPE: u32 = 0x1B;
const VK_SPACE: u32 = 0x20;
const VK_PRIOR: u32 = 0x21;
const VK_HOME: u32 = 0x24;
const VK_LEFT: u32 = 0x25;
const VK_UP: u32 = 0x26;
const VK_RIGHT: u32 = 0x27;
const VK_DOWN: u32 = 0x28;
const VK_DELETE: u32 = 0x2E;
const VK_APPS: u32 = 0x5D;
const VK_F2: u32 = 0x71;
const VK_F3: u32 = 0x72;
const VK_F4: u32 = 0x73;
const VK_F5: u32 = 0x74;
const VK_ADD: u32 = 0x6B;

fn item(
    id: u32,
    label: impl Into<String>,
    checked: bool,
    enabled: bool,
) -> (u32, String, bool, bool) {
    (id, label.into(), checked, enabled)
}

fn sep() -> (u32, String, bool, bool) {
    (0, "-".into(), false, true)
}

impl App {
    pub fn cursor(&self) -> Cursor {
        match (&self.drag, self.hover) {
            (Drag::Column { .. } | Drag::Splitter { .. } | Drag::PreviewSplitter { .. }, _) => {
                Cursor::SizeWE
            }
            (_, Hit::HeaderEdge(_) | Hit::NavSplitter | Hit::PreviewSplitter) => Cursor::SizeWE,
            (_, Hit::Search | Hit::Rename) => Cursor::IBeam,
            (_, Hit::Address) if self.address.is_some() => Cursor::IBeam,
            _ => Cursor::Arrow,
        }
    }

    pub fn input(&mut self, ev: Input, m: &dyn Measure) {
        match ev {
            Input::Move { x, y } => self.on_move(x, y, m),
            Input::Down {
                x,
                y,
                button,
                double,
                mods,
            } => self.on_down(x, y, button, double, mods, m),
            Input::Up { x, y, button, mods } => self.on_up(x, y, button, mods),
            Input::Wheel {
                x,
                y,
                delta,
                horizontal,
                mods,
            } => self.on_wheel(x, y, delta, horizontal, mods),
            Input::Leave => {
                if matches!(self.drag, Drag::None) {
                    self.hover = Hit::None;
                    self.mouse = (-1.0, -1.0);
                }
            }
            Input::Key { vk, mods } => self.on_key(vk, mods),
            Input::Char(c) => self.on_char(c),
            Input::CaptureLost => {
                self.drag = Drag::None;
            }
        }
        self.invalidate();
    }

    fn capture(&mut self, on: bool) {
        self.effects.push(Effect::Capture(on));
    }

    // ---- mouse --------------------------------------------------------------------------------

    fn on_move(&mut self, x: f32, y: f32, m: &dyn Measure) {
        self.mouse = (x, y);
        self.hover = self.hit_test(x, y);
        if let Some(cm) = self.ctx_menu.as_mut() {
            match self.hover {
                Hit::CtxItem(i) => {
                    cm.hover = Some(i);
                    cm.sub_hover = None;
                    let has_sub = cm
                        .items
                        .get(i)
                        .is_some_and(|e| e.enabled && !e.sub.is_empty());
                    cm.open_sub = if has_sub { Some(i) } else { None };
                }
                Hit::CtxSubItem(j) => {
                    cm.sub_hover = Some(j);
                    if let Some(oi) = cm.open_sub {
                        cm.hover = Some(oi);
                    }
                }
                _ => {
                    let in_main = cm.rect.contains(x, y);
                    let in_sub = cm.open_sub.is_some() && cm.sub_rect.contains(x, y);
                    if !in_main && !in_sub {
                        cm.hover = None;
                        cm.sub_hover = None;
                    }
                }
            }
        }
        match &mut self.drag {
            Drag::Pending { x: x0, y: y0, .. } => {
                if (x - *x0).abs() > 4.0 || (y - *y0).abs() > 4.0 {
                    let paths = self.tab().selected_paths();
                    self.drag = Drag::None;
                    self.capture(false);
                    if !paths.is_empty()
                        && self.tab().loc != Location::ThisPc
                        && self.tab().loc != Location::RecycleBin
                        && !matches!(self.tab().loc, Location::Shell(_) | Location::Zip { .. })
                    {
                        self.effects.push(Effect::Drag(paths));
                    }
                }
            }
            Drag::Band { .. } => self.update_band(x, y),
            Drag::Column { col, x: x0, w } => {
                let (col, nw) = (*col, (*w + x - *x0).max(40.0));
                if let Some(c) = self.tab_mut().view.cols.get_mut(col) {
                    c.1 = nw;
                }
            }
            Drag::Splitter { x: x0, w } => {
                self.cfg.nav_width = (*w + x - *x0).clamp(NAV_MIN, NAV_MAX);
            }
            Drag::PreviewSplitter { x: x0, w } => {
                self.cfg.preview_width = (*w - (x - *x0)).max(super::preview_pane::MIN_W);
            }
            Drag::GallerySlider => {
                self.set_gallery_slider_from_x(x);
            }
            Drag::Thumb { y: y0, scroll, nav } => {
                let (y0, scroll, nav) = (*y0, *scroll, *nav);
                if nav {
                    let track = self.geo.nav_track;
                    let thumb = self.geo.nav_thumb;
                    let rh = nav_row_h(self.cfg.compact);
                    let content: f32 = 16.0
                        + self
                            .nav
                            .rows
                            .iter()
                            .map(|r| rh + if r.gap { 12.0 } else { 0.0 })
                            .sum::<f32>();
                    let max = (content - self.geo.nav.h()).max(0.0);
                    let range = (track.h() - thumb.h()).max(1.0);
                    let next = (scroll + (y - y0) / range * max).clamp(0.0, max);
                    self.nav.scroll = next;
                    self.nav.scroll_target = next;
                } else if self.tab().loc == Location::Gallery {
                    let (track, thumb) = (self.geo.scroll_track, self.geo.scroll_thumb);
                    let range = (track.h() - thumb.h()).max(1.0);
                    let max = self.max_scroll();
                    let next = (scroll + (y - y0) / range * max).clamp(0.0, max);
                    let t = self.tab_mut();
                    t.scroll = next;
                    t.scroll_target = next;
                    self.request_thumbnails();
                } else {
                    let g = self.grid();
                    let (track, thumb) = (self.geo.scroll_track, self.geo.scroll_thumb);
                    let (delta, range) = if g.horizontal {
                        (x - y0, (track.w() - thumb.w()).max(1.0))
                    } else {
                        (y - y0, (track.h() - thumb.h()).max(1.0))
                    };
                    let max = g.max_scroll();
                    let next = (scroll + delta / range * max).clamp(0.0, max);
                    let t = self.tab_mut();
                    t.scroll = next;
                    t.scroll_target = next;
                    self.request_thumbnails();
                }
            }
            Drag::Text { field } => {
                let field = *field;
                match field {
                    Focus::Address => {
                        let l = self.geo.address_text.l;
                        if let Some(f) = self.address.as_mut() {
                            f.drag_to(x - l, m, Font::Ui);
                        }
                    }
                    Focus::Search => {
                        let l = self.geo.search_text.l;
                        self.search.drag_to(x - l, m, Font::Ui);
                    }
                    Focus::Rename => {
                        let l = self.geo.rename_text.l;
                        if let Some((_, f)) = self.rename.as_mut() {
                            f.drag_to(x - l, m, Font::Ui);
                        }
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }

    fn update_band(&mut self, x: f32, y: f32) {
        let Drag::Band {
            x0,
            y0,
            base,
            x1,
            y1,
        } = &mut self.drag
        else {
            return;
        };
        *x1 = x;
        *y1 = y;
        let (bx0, by0) = (*x0, *y0);
        let base = base.clone();
        // Auto-scroll when dragging past the edge.
        let g = self.grid();
        let area = g.area;
        let step = if g.horizontal {
            if x > area.r {
                x - area.r
            } else if x < area.l {
                x - area.l
            } else {
                0.0
            }
        } else if y > area.b {
            y - area.b
        } else if y < area.t {
            y - area.t
        } else {
            0.0
        };
        if step != 0.0 {
            let t = self.tab_mut();
            t.scroll = (t.scroll + step).clamp(0.0, g.max_scroll());
        }
        let (cx, cy) = self.screen_to_content(x, y);
        let r = crate::scene::Rect::span(bx0, by0, cx, cy);
        let hits = self.grid().intersecting(r);
        let t = self.tab_mut();
        t.sel.clone_from(&base);
        for pos in hits {
            if let Some(&idx) = t.order.get(pos) {
                let i = idx as usize;
                if i < t.sel.len() && i < base.len() {
                    t.sel[i] = !base[i];
                    t.focus = Some(pos);
                }
            }
        }
    }

    fn on_down(
        &mut self,
        x: f32,
        y: f32,
        button: Button,
        double: bool,
        mods: Mods,
        m: &dyn Measure,
    ) {
        self.mouse = (x, y);
        self.tooltip = None;
        let hit = self.hit_test(x, y);
        self.hover = hit;
        // Clicking outside the modern context menu closes it immediately AND falls through
        // so selecting another file/folder/tab/button happens on the very first click (like Explorer).
        if let Some(ref cm) = self.ctx_menu {
            let inside =
                cm.rect.contains(x, y) || (cm.open_sub.is_some() && cm.sub_rect.contains(x, y));
            if !inside {
                self.ctx_menu = None;
            } else if !matches!(hit, Hit::CtxItem(_) | Hit::CtxSubItem(_) | Hit::CtxQuick(_)) {
                return;
            }
        }
        // Clicking elsewhere ends text editing (rename commits, like Explorer).
        if self.rename_pending_pos.take().is_some() {
            self.effects
                .push(Effect::KillTimer(super::TIMER_RENAME_CLICK));
        }
        if self.rename.is_some() && hit != Hit::Rename {
            self.commit_rename();
        }
        if self.address.is_some() && hit != Hit::Address {
            self.address = None;
            if self.focus == Focus::Address {
                self.focus = Focus::Items;
            }
        }
        match button {
            Button::Back => return self.go_back(),
            Button::Forward => return self.go_forward(),
            Button::Middle => {
                match hit {
                    Hit::Tab(i) => self.close_tab(i),
                    Hit::Item(pos) => {
                        if let Some(e) = self.tab().entry_at(pos) {
                            if e.is_dir {
                                let p = e.path.clone();
                                self.new_tab(Location::Folder(p));
                            }
                        }
                    }
                    Hit::Nav(i) => {
                        if let Some(row) = self.nav.rows.get(i) {
                            let loc = row.loc.clone();
                            self.new_tab(loc);
                        }
                    }
                    _ => {}
                }
                return;
            }
            Button::Right => {
                match hit {
                    Hit::Item(pos) => {
                        if !self.tab().is_selected(pos) {
                            self.tab_mut().select_only(pos);
                        }
                        self.tab_mut().focus = Some(pos);
                    }
                    Hit::Items => self.tab_mut().clear_selection(),
                    _ => {}
                }
                self.focus = if matches!(hit, Hit::Search) {
                    Focus::Search
                } else {
                    self.focus
                };
                return;
            }
            Button::Left => {}
        }
        match hit {
            Hit::Tab(i) => {
                if i < self.tabs.len() {
                    self.activate_tab(i);
                }
            }
            Hit::Address => {
                self.focus = Focus::Address;
                if self.address.is_none() {
                    let mut f = TextField::new(&self.address_text());
                    f.select_all();
                    self.address = Some(f);
                    self.start_caret();
                } else {
                    let l = self.geo.address_text.l;
                    if let Some(f) = self.address.as_mut() {
                        if double {
                            f.select_word_at(x - l, m, Font::Ui);
                        } else {
                            f.click(x - l, m, Font::Ui, mods.shift);
                        }
                    }
                    self.drag = Drag::Text {
                        field: Focus::Address,
                    };
                    self.capture(true);
                }
            }
            Hit::Search => {
                let l = self.geo.search_text.l;
                if self.focus != Focus::Search {
                    self.focus = Focus::Search;
                    self.search.select_all();
                    self.start_caret();
                } else {
                    if double {
                        self.search.select_word_at(x - l, m, Font::Ui);
                    } else {
                        self.search.click(x - l, m, Font::Ui, mods.shift);
                    }
                    self.drag = Drag::Text {
                        field: Focus::Search,
                    };
                    self.capture(true);
                }
            }
            Hit::Rename => {
                let l = self.geo.rename_text.l;
                if let Some((_, f)) = self.rename.as_mut() {
                    if double {
                        f.select_word_at(x - l, m, Font::Ui);
                    } else {
                        f.click(x - l, m, Font::Ui, mods.shift);
                    }
                }
                self.drag = Drag::Text {
                    field: Focus::Rename,
                };
                self.capture(true);
            }
            Hit::HeaderEdge(i) => {
                if double {
                    self.autofit_column(i, m);
                } else if let Some(&(_, w)) = self.tab().view.cols.get(i) {
                    self.drag = Drag::Column { col: i, x, w };
                    self.capture(true);
                }
            }
            Hit::NavSplitter => {
                self.drag = Drag::Splitter {
                    x,
                    w: self.cfg.nav_width,
                };
                self.capture(true);
            }
            Hit::PreviewSplitter => {
                let w = self.geo.preview.w();
                self.drag = Drag::PreviewSplitter { x, w };
                self.capture(true);
            }
            Hit::GallerySlider => {
                self.set_gallery_slider_from_x(x);
                self.drag = Drag::GallerySlider;
                self.capture(true);
            }
            Hit::ScrollThumb => {
                let horiz = self.tab().loc != Location::Gallery && self.grid().horizontal;
                self.drag = Drag::Thumb {
                    y: if horiz { x } else { y },
                    scroll: self.tab().scroll,
                    nav: false,
                };
                self.capture(true);
            }
            Hit::NavScrollThumb => {
                self.drag = Drag::Thumb {
                    y,
                    scroll: self.nav.scroll,
                    nav: true,
                };
                self.capture(true);
            }
            Hit::ScrollTrack => {
                if self.tab().loc == Location::Gallery {
                    let thumb = self.geo.scroll_thumb;
                    let before = y < thumb.t;
                    let page = self.geo.items.h() * 0.9;
                    let max = self.max_scroll();
                    let t = self.tab_mut();
                    t.scroll_target =
                        (t.scroll_target + if before { -page } else { page }).clamp(0.0, max);
                } else {
                    let g = self.grid();
                    let thumb = self.geo.scroll_thumb;
                    let before = if g.horizontal {
                        x < thumb.l
                    } else {
                        y < thumb.t
                    };
                    let page = g.viewport() * 0.9;
                    let t = self.tab_mut();
                    t.scroll_target = (t.scroll_target + if before { -page } else { page })
                        .clamp(0.0, g.max_scroll());
                }
                self.request_thumbnails();
            }
            Hit::Item(pos) => {
                self.focus = Focus::Items;
                if self.tab().order.get(pos).is_none() {
                    return;
                }
                if double && !mods.ctrl && !mods.shift {
                    self.tab_mut().select_only(pos);
                    self.open_selection(mods);
                    return;
                }
                let t = self.tab_mut();
                let mut select_on_up = false;
                if mods.ctrl && !mods.shift {
                    let on = !t.is_selected(pos);
                    t.set_selected(pos, on);
                    t.focus = Some(pos);
                    t.anchor = Some(pos);
                } else if mods.shift {
                    let a = t.anchor.unwrap_or(0);
                    t.select_range(a, pos, mods.ctrl);
                    t.focus = Some(pos);
                } else if t.is_selected(pos) {
                    select_on_up = true;
                    t.focus = Some(pos);
                } else {
                    t.select_only(pos);
                }
                self.drag = Drag::Pending {
                    x,
                    y,
                    pos,
                    select_on_up,
                };
                self.capture(true);
            }
            Hit::Items => {
                self.focus = Focus::Items;
                if double && !mods.ctrl && !mods.shift && self.cfg.dblclick_scroll_top {
                    self.tab_mut().scroll_target = 0.0;
                    self.request_thumbnails();
                    return;
                }
                if !mods.ctrl && !mods.shift {
                    self.tab_mut().clear_selection();
                }
                let (cx, cy) = self.screen_to_content(x, y);
                let base = self.tab().sel.clone();
                self.drag = Drag::Band {
                    x0: cx,
                    y0: cy,
                    base,
                    x1: x,
                    y1: y,
                };
                self.capture(true);
            }
            Hit::Nav(_) | Hit::NavExpand(_) | Hit::NavArea => {
                self.focus = Focus::Nav;
                if hit.is_button() {
                    self.drag = Drag::Button(hit);
                    self.capture(true);
                }
            }
            h if h.is_button() => {
                if double && matches!(h, Hit::Command(_)) {
                    return;
                }
                self.drag = Drag::Button(h);
                self.capture(true);
            }
            _ => {}
        }
    }

    fn on_up(&mut self, x: f32, y: f32, button: Button, mods: Mods) {
        let hit = self.hit_test(x, y);
        if button == Button::Right {
            match hit {
                Hit::Item(_) => {
                    if self.tab().loc == Location::RecycleBin {
                        self.open_trash_menu(x, y, true);
                    } else {
                        let paths = self.tab().selected_paths();
                        if !paths.is_empty() {
                            if mods.shift {
                                // Shift+Right-click jumps straight to classic extended shell menu.
                                self.effects.push(Effect::ItemMenu {
                                    paths,
                                    x,
                                    y,
                                    extended: true,
                                });
                            } else {
                                self.open_item_ctx_menu(paths, x, y);
                            }
                        }
                    }
                }
                Hit::Items | Hit::HeaderArea | Hit::Header(_) => {
                    if self.tab().loc == Location::RecycleBin {
                        self.open_trash_menu(x, y, false);
                    } else if mods.shift {
                        let folder = self.tab().loc.folder().map(Path::to_path_buf);
                        self.effects.push(Effect::BackgroundMenu { folder, x, y });
                    } else {
                        self.open_bg_ctx_menu(x, y);
                    }
                }
                Hit::Nav(i) => {
                    if let Some(row) = self.nav.rows.get(i) {
                        match &row.loc {
                            Location::Folder(p) => {
                                if mods.shift {
                                    self.effects.push(Effect::ItemMenu {
                                        paths: vec![p.clone()],
                                        x,
                                        y,
                                        extended: true,
                                    });
                                } else {
                                    self.open_item_ctx_menu(vec![p.clone()], x, y);
                                }
                            }
                            Location::Shell(s) => {
                                self.effects.push(Effect::ItemMenu {
                                    paths: vec![PathBuf::from(s)],
                                    x,
                                    y,
                                    extended: mods.shift,
                                });
                            }
                            _ => {}
                        }
                    }
                }
                Hit::Tab(i) if i < self.tabs.len() => {
                    let items = vec![
                        item(M_TAB_DUP, "Duplicate tab", false, true),
                        sep(),
                        item(M_TAB_CLOSE, "Close tab", false, true),
                        item(M_TAB_OTHERS, "Close other tabs", false, self.tabs.len() > 1),
                    ];
                    self.effects.push(Effect::Menu {
                        kind: MenuKind::TabMenu(i),
                        x,
                        y,
                        items,
                    });
                }
                _ => {}
            }
            return;
        }
        if button != Button::Left {
            return;
        }
        let drag = std::mem::replace(&mut self.drag, Drag::None);
        if !matches!(drag, Drag::None) {
            self.capture(false);
        }
        match drag {
            Drag::Pending {
                pos,
                select_on_up: true,
                ..
            } => {
                if self.tab().order.get(pos).is_some() {
                    let was_single =
                        self.tab().selection_count() == 1 && self.tab().is_selected(pos);
                    self.tab_mut().select_only(pos);
                    // Slow single-click on an already-selected item starts inline rename (like Explorer).
                    let can_rename = (self.tab().loc.base().is_some()
                        || matches!(self.tab().loc, Location::Gallery | Location::Search { .. }))
                        && !self.tab().selection_has_drive();
                    if was_single && can_rename {
                        self.rename_pending_pos = Some(pos);
                        self.effects.push(Effect::Timer {
                            id: super::TIMER_RENAME_CLICK,
                            ms: 520,
                        });
                    }
                }
            }
            Drag::Button(h) if h == hit => self.click(h, x, y, mods),
            Drag::Column { .. } => self.tab_mut().save_view(),
            Drag::Splitter { .. } | Drag::PreviewSplitter { .. } | Drag::GallerySlider => {
                self.effects.push(Effect::SaveConfig);
            }
            _ => {}
        }
    }

    fn set_gallery_slider_from_x(&mut self, x: f32) {
        let sr = self.geo.gallery_slider;
        if sr.w() <= 1.0 {
            return;
        }
        let t = ((x - sr.l) / sr.w()).clamp(0.0, 1.0);
        let size = (80.0 + t * (320.0 - 80.0)).round();
        if (size - self.cfg.gallery_thumb_size).abs() >= 1.0 {
            self.cfg.gallery_thumb_size = size;
            self.clamp_scroll();
            self.request_thumbnails();
        }
    }

    fn on_wheel(&mut self, x: f32, y: f32, delta: f32, horizontal: bool, mods: Mods) {
        self.tooltip = None;
        if self.lightbox.open {
            return;
        }
        if self.settings_open {
            // The card scrolls: its column is taller than the visible area on short windows, and
            // the wheel used to be swallowed here entirely, leaving the lower options unreachable.
            if !horizontal {
                // The limit is the one the panel computed as it was laid out, so the wheel cannot
                // scroll past the last option and leave it looking like there is nothing more.
                self.settings_scroll = (self.settings_scroll - delta * 88.0 * self.scale)
                    .clamp(0.0, self.settings_max_scroll.max(0.0));
            }
            return;
        }
        if self.geo.preview.contains(x, y) {
            self.scroll_preview(delta);
            return;
        }
        if self.geo.nav.contains(x, y) {
            let rh = nav_row_h(self.cfg.compact);
            let content: f32 = 16.0
                + self
                    .nav
                    .rows
                    .iter()
                    .map(|r| rh + if r.gap { 12.0 } else { 0.0 })
                    .sum::<f32>();
            let max = (content - self.geo.nav.h()).max(0.0);
            self.nav.scroll_target = (self.nav.scroll_target - delta * 3.0 * rh).clamp(0.0, max);
            return;
        }
        if !self.geo.files.contains(x, y) {
            return;
        }
        if self.tab().loc == Location::Gallery {
            if mods.ctrl {
                self.cfg.gallery_thumb_size =
                    (self.cfg.gallery_thumb_size + delta * 18.0).clamp(80.0, 320.0);
                self.effects.push(Effect::SaveConfig);
                self.clamp_scroll();
                self.request_thumbnails();
                return;
            }
            let max = self.max_scroll();
            let step = (self.cfg.gallery_thumb_size * 0.72).max(96.0);
            let t = self.tab_mut();
            t.scroll_target = (t.scroll_target - delta * step).clamp(0.0, max);
            return;
        }
        if mods.ctrl {
            // Ctrl+wheel cycles icon sizes, as in Explorer.
            const ORDER: [ViewMode; 6] = [
                ViewMode::Details,
                ViewMode::List,
                ViewMode::Small,
                ViewMode::Medium,
                ViewMode::Large,
                ViewMode::ExtraLarge,
            ];
            let cur = self.tab().view.mode;
            let i = ORDER.iter().position(|&m| m == cur).unwrap_or(0) as i32;
            let j = (i + if delta > 0.0 { 1 } else { -1 }).clamp(0, ORDER.len() as i32 - 1);
            self.set_view_mode(ORDER[j as usize]);
            return;
        }
        let g = self.grid();
        let line = if g.horizontal {
            g.cell_w * 0.9
        } else if g.mode == ViewMode::Details || g.cell_h < 40.0 {
            g.cell_h * 3.5
        } else {
            g.cell_h * 1.15
        };
        let d = if horizontal { -delta } else { delta };
        let t = self.tab_mut();
        t.scroll_target = (t.scroll_target - d * line).clamp(0.0, g.max_scroll());
    }

    fn click(&mut self, h: Hit, x: f32, y: f32, mods: Mods) {
        match h {
            Hit::GalleryYear(sy) => {
                let max = self.max_scroll();
                self.tab_mut().scroll_target = sy.clamp(0.0, max);
            }
            Hit::ExtWarnYes => {
                if let Some((path, new_name, _)) = self.confirm_ext.take() {
                    self.dispatch_rename(path, new_name, usize::MAX);
                }
            }
            Hit::RenameAskYes => self.answer_rename_ask(true),
            Hit::RenameAskNo => self.answer_rename_ask(false),
            Hit::DelWarnYes => {
                self.run_confirm_delete();
            }
            Hit::DelWarnNo => {
                self.confirm_del = None;
            }
            Hit::ExtWarnNo => {
                self.confirm_ext = None;
            }
            Hit::JobPause(id) => {
                if let Some(ctrl) = crate::ops::get(id) {
                    let paused = ctrl.toggle_pause();
                    if let Some(j) = self.jobs.iter_mut().find(|j| j.id == id) {
                        j.paused = paused;
                    }
                }
            }
            Hit::JobCancel(id) => {
                self.cancel_job(id);
                if self.jobs.is_empty() {
                    self.jobs_minimized = false;
                }
            }
            Hit::JobsMinimize => {
                self.jobs_minimized = true;
            }
            Hit::JobsRestore => {
                self.jobs_minimized = false;
            }
            Hit::JobsCancelAll => {
                let ids: Vec<u64> = self.jobs.iter().map(|j| j.id).collect();
                for id in ids {
                    if let Some(ctrl) = crate::ops::get(id) {
                        ctrl.cancel();
                    }
                }
                self.jobs.clear();
                self.active_conflict = None;
                self.active_locked = None;
                self.conflict_queue.clear();
                self.locked_queue.clear();
                self.conflict_compare = false;
                self.locked_apply_all = false;
                self.jobs_minimized = false;
            }
            Hit::LockedApplyAll => {
                self.locked_apply_all = !self.locked_apply_all;
                self.invalidate();
            }
            Hit::LockedRetry => self.answer_locked(crate::ops::LockAction::Retry),
            Hit::LockedSkip => self.answer_locked(crate::ops::LockAction::Skip),
            Hit::LockedCancel => self.answer_locked(crate::ops::LockAction::Cancel),
            Hit::ConflictApplyAll => {
                self.conflict_apply_all = !self.conflict_apply_all;
            }
            Hit::ConflictChoice(id, choice) => {
                self.answer_conflict(id, choice);
            }
            Hit::ConflictCompare(_) => {
                self.conflict_compare = true;
                self.conflict_pick = crate::ops::ConflictChoice::Replace;
                self.invalidate();
            }
            Hit::ConflictPick(choice) => {
                self.conflict_pick = choice;
                self.invalidate();
            }
            Hit::ConflictSkipSame => {
                if let Some(id) = self.active_conflict.as_ref().map(|c| c.id) {
                    if let Some(ctrl) = crate::ops::get(id) {
                        let on = !ctrl.skip_identical();
                        ctrl.set_skip_identical(on);
                    }
                }
                self.invalidate();
            }
            Hit::ConflictContinue => {
                if let Some(conf) = self.active_conflict.clone() {
                    let pick = self.conflict_pick;
                    self.conflict_compare = false;
                    self.answer_conflict(conf.id, pick);
                }
            }
            Hit::ConflictCompareCancel => {
                if let Some(id) = self.active_conflict.as_ref().map(|c| c.id) {
                    self.cancel_job(id);
                    self.invalidate();
                }
            }
            Hit::CtxBackdrop => {
                self.ctx_menu = None;
            }
            Hit::CtxQuick(id) => {
                self.run_ctx_action(id, mods);
            }
            Hit::CtxItem(i) => {
                let info = self
                    .ctx_menu
                    .as_ref()
                    .and_then(|m| m.items.get(i).map(|e| (e.id, !e.sub.is_empty())));
                if let Some((id, has_sub)) = info {
                    if has_sub {
                        if let Some(cm) = self.ctx_menu.as_mut() {
                            cm.open_sub = Some(i);
                            cm.sub_hover = None;
                        }
                    } else {
                        self.run_ctx_action(id, mods);
                    }
                }
            }
            Hit::CtxSubItem(j) => {
                let id = self.ctx_menu.as_ref().and_then(|m| {
                    let oi = m.open_sub?;
                    m.items.get(oi)?.sub.get(j).map(|e| e.id)
                });
                if let Some(id) = id {
                    self.run_ctx_action(id, mods);
                }
            }
            Hit::TabClose(i) => self.close_tab(i),
            Hit::NewTab => self.new_tab(Location::ThisPc),
            Hit::Back => self.go_back(),
            Hit::Forward => self.go_forward(),
            Hit::Up => self.go_up(),
            Hit::Refresh => {
                self.nav.refresh_drives();
                self.refresh();
            }
            Hit::Crumb(i) => {
                if let Some(loc) = self.geo.crumbs.get(i).cloned() {
                    if mods.ctrl {
                        self.new_tab(loc);
                    } else {
                        self.navigate(loc);
                    }
                }
            }
            Hit::CrumbChevron(i) => {
                let r = self.geo.crumb_rects.get(i).copied().unwrap_or_default();
                if let Some(loc) = self.geo.crumbs.get(i).cloned() {
                    self.crumb_menu(&loc, r.r, r.b + 4.0);
                }
            }
            Hit::CrumbOverflow => {
                let hidden = self.geo.crumb_hidden.clone();
                let paths: Vec<PathBuf> = hidden
                    .iter()
                    .filter_map(|l| l.folder().map(Path::to_path_buf))
                    .collect();
                let mut items: Vec<_> = hidden
                    .iter()
                    .enumerate()
                    .map(|(i, l)| item(M_CRUMB + i as u32, l.name(), false, true))
                    .collect();
                items.reverse();
                let has_pc = hidden.first() == Some(&Location::ThisPc);
                let paths = if has_pc {
                    // Index 0 is This PC (no path); keep indices aligned.
                    std::iter::once(PathBuf::from("::thispc"))
                        .chain(paths)
                        .collect()
                } else {
                    paths
                };
                self.effects.push(Effect::Menu {
                    kind: MenuKind::Crumb(paths),
                    x,
                    y: y + 12.0,
                    items,
                });
            }
            Hit::SearchScope => {
                self.cfg.search_all_drives = !self.cfg.search_all_drives;
                self.effects.push(Effect::SaveConfig);
                if !self.search.text.trim().is_empty() {
                    self.run_search();
                }
            }
            Hit::SettingsBackdrop | Hit::SettingsClose => {
                self.settings_open = false;
            }
            Hit::LightboxBackdrop | Hit::LightboxClose => {
                self.close_lightbox();
            }
            Hit::LightboxPrev => self.step_lightbox(-1),
            Hit::LightboxNext => self.step_lightbox(1),
            Hit::SettingsAutostartToggle => {
                let target = !self.autostart;
                match crate::default_handler::set_autostart(target) {
                    Ok(()) => {
                        self.autostart = crate::default_handler::is_autostart_enabled();
                        self.settings_error = None;
                    }
                    Err(e) => {
                        self.settings_error = Some(e);
                    }
                }
            }
            Hit::SettingsFoldersTopToggle => {
                self.cfg.folders_on_top = !self.cfg.folders_on_top;
                self.effects.push(Effect::SaveConfig);
                self.reapply_filters();
            }
            Hit::SettingsDblScrollToggle => {
                self.cfg.dblclick_scroll_top = !self.cfg.dblclick_scroll_top;
                self.effects.push(Effect::SaveConfig);
            }
            Hit::SettingsScaleDown => {
                self.cfg.ui_scale = (self.cfg.ui_scale - 0.1).clamp(0.8, 1.75);
                self.effects.push(Effect::SaveConfig);
                self.effects.push(Effect::ApplyScale);
            }
            Hit::SettingsScaleUp => {
                self.cfg.ui_scale = (self.cfg.ui_scale + 0.1).clamp(0.8, 1.75);
                self.effects.push(Effect::SaveConfig);
                self.effects.push(Effect::ApplyScale);
            }
            Hit::SettingsClipboardRebootToggle => {
                self.cfg.clipboard_clear_on_reboot = !self.cfg.clipboard_clear_on_reboot;
                self.effects.push(Effect::SetClipboardClearOnReboot(
                    self.cfg.clipboard_clear_on_reboot,
                ));
                self.effects.push(Effect::SaveConfig);
            }
            Hit::SettingsHotkeyClipboardToggle => {
                self.cfg.hotkey_clipboard = !self.cfg.hotkey_clipboard;
                crate::tray::apply_hotkeys(self.cfg.hotkey_clipboard, self.cfg.hotkey_emoji);
                self.effects.push(Effect::SaveConfig);
            }
            Hit::SettingsHotkeyEmojiToggle => {
                self.cfg.hotkey_emoji = !self.cfg.hotkey_emoji;
                crate::tray::apply_hotkeys(self.cfg.hotkey_clipboard, self.cfg.hotkey_emoji);
                self.effects.push(Effect::SaveConfig);
            }
            Hit::SettingsDefaultToggle => {
                let target = !self.default_explorer;
                match crate::default_handler::set_default_explorer(target) {
                    Ok(()) => {
                        self.default_explorer = crate::default_handler::is_default_explorer();
                        self.settings_error = None;
                    }
                    Err(e) => {
                        self.settings_error = Some(e);
                    }
                }
            }
            Hit::SettingsTheme(pref) => {
                self.cfg.theme = pref;
                self.effects.push(Effect::SaveConfig);
                self.effects.push(Effect::ApplyTheme);
            }
            Hit::SettingsMica => {
                self.cfg.mica = !self.cfg.mica;
                self.effects.push(Effect::SaveConfig);
                self.effects.push(Effect::ApplyTheme);
            }
            Hit::SettingsHidden => {
                self.cfg.show_hidden = !self.cfg.show_hidden;
                self.effects.push(Effect::SaveConfig);
                self.reapply_filters();
            }
            Hit::SettingsExt => {
                self.cfg.show_extensions = !self.cfg.show_extensions;
                self.effects.push(Effect::SaveConfig);
            }
            Hit::SettingsCompact => {
                self.cfg.compact = !self.cfg.compact;
                self.effects.push(Effect::SaveConfig);
                self.clamp_scroll();
            }
            Hit::SearchClear => {
                self.search.set("");
                if let Location::Search { root, .. } = self.tab().loc.clone() {
                    if root.as_os_str().is_empty() {
                        self.navigate(Location::ThisPc);
                    } else {
                        self.navigate(Location::Folder(root));
                    }
                }
            }
            Hit::Command(c) => self.command(c, x, y, mods),
            Hit::Nav(i) => {
                if let Some(row) = self.nav.rows.get(i) {
                    let loc = row.loc.clone();
                    if mods.ctrl {
                        self.new_tab(loc);
                    } else {
                        self.navigate(loc);
                    }
                }
            }
            Hit::NavExpand(i) => self.nav.toggle(i),
            Hit::Header(i) => {
                if let Some(&(col, _)) = self.tab().view.cols.get(i) {
                    self.set_sort(col, None);
                }
            }
            Hit::StatusDetails => self.set_view_mode(ViewMode::Details),
            Hit::StatusTiles => self.set_view_mode(ViewMode::Large),
            _ => {}
        }
    }

    /// Opens the breadcrumb drop-down. Listing a folder (or a shell/MTP folder) can take a long
    /// time, so the work runs on a worker thread and `Msg::CrumbMenu` brings the menu back.
    fn crumb_menu(&mut self, loc: &Location, x: f32, y: f32) {
        let loc = loc.clone();
        let show_hidden = self.cfg.show_hidden;
        let cur = self.tab().loc.folder().map(Path::to_path_buf);
        let notifier = self.notifier.clone();
        std::thread::spawn(move || {
            let dirs = crumb_subfolders(&loc, show_hidden);
            if !dirs.is_empty() {
                notifier.send(crate::msg::Msg::CrumbMenu { dirs, cur, x, y });
            }
        });
    }

    /// Builds the breadcrumb drop-down once its subfolders have arrived.
    pub(super) fn on_crumb_menu(
        &mut self,
        dirs: Vec<(PathBuf, String)>,
        cur: Option<PathBuf>,
        x: f32,
        y: f32,
    ) {
        if dirs.is_empty() {
            return;
        }
        let items = dirs
            .iter()
            .enumerate()
            .map(|(i, (p, n))| {
                item(
                    M_CRUMB + i as u32,
                    n.clone(),
                    cur.as_ref().is_some_and(|c| c.starts_with(p)),
                    true,
                )
            })
            .collect();
        let paths = dirs.into_iter().map(|(p, _)| p).collect();
        self.effects.push(Effect::Menu {
            kind: MenuKind::Crumb(paths),
            x,
            y,
            items,
        });
    }

    fn command(&mut self, c: Cmd, x: f32, y: f32, mods: Mods) {
        let anchor = self.geo.cmds.iter().find(|(k, _)| *k == c).map(|(_, r)| *r);
        let (mx, my) = anchor.map(|r| (r.l, r.b + 2.0)).unwrap_or((x, y));
        match c {
            Cmd::New => {
                let is_shell = matches!(self.tab().loc, Location::Shell(_));
                let mut items = vec![item(M_NEW_FOLDER, "Folder", false, true)];
                if !is_shell {
                    items.push(item(M_NEW_TEXT, "Text Document", false, true));
                }
                self.effects.push(Effect::Menu {
                    kind: MenuKind::New,
                    x: mx,
                    y: my,
                    items,
                });
            }
            Cmd::Cut => self.copy_selection(true),
            Cmd::Copy => self.copy_selection(false),
            Cmd::Paste => self.paste(),
            Cmd::Rename => self.begin_rename(),
            Cmd::Delete => self.delete_selection(mods.shift),
            Cmd::Restore => {
                let paths = self.tab().selected_paths();
                if !paths.is_empty() {
                    self.effects.push(Effect::TrashRestore(paths));
                }
            }
            Cmd::EmptyTrash => self.ask_empty_trash(),
            Cmd::ExtractAll => {
                if let Location::Zip { path, .. } = self.tab().loc.clone() {
                    let stem = path
                        .file_stem()
                        .map(|s| s.to_string_lossy().into_owned())
                        .unwrap_or_else(|| "Extracted".into());
                    let dest = path.parent().unwrap_or_else(|| Path::new(".")).join(stem);
                    self.effects.push(Effect::ExtractZip { zip: path, dest });
                }
            }
            Cmd::Sort => {
                let items = self.sort_items(0);
                self.effects.push(Effect::Menu {
                    kind: MenuKind::Sort,
                    x: mx,
                    y: my,
                    items,
                });
            }
            Cmd::View => {
                let items = self.view_items(0);
                self.effects.push(Effect::Menu {
                    kind: MenuKind::View,
                    x: mx,
                    y: my,
                    items,
                });
            }
            Cmd::More => {
                let t = self.tab();
                let has_sel = t.selection_count() > 0;
                let folder = t.loc.folder().is_some();
                let th = self.cfg.theme;
                let items = vec![
                    item(
                        M_PIN,
                        if t.loc.folder().is_some_and(|p| self.nav.is_pinned(p)) {
                            "Unpin from Quick access"
                        } else {
                            "Pin to Quick access"
                        },
                        false,
                        folder,
                    ),
                    item(M_COPY_PATH, "Copy path", false, t.loc.base().is_some()),
                    item(M_TERMINAL, "Open in Terminal", false, folder),
                    item(M_NEW_WINDOW, "New window", false, true),
                    sep(),
                    item(M_SELECT_ALL, "Select all", false, true),
                    item(M_SELECT_NONE, "Select none", false, has_sel),
                    item(M_INVERT, "Invert selection", false, true),
                    sep(),
                    item(M_HIDDEN, "Show hidden items", self.cfg.show_hidden, true),
                    item(
                        M_PROTECTED,
                        "Show protected operating system files",
                        self.cfg.show_protected,
                        true,
                    ),
                    item(
                        M_EXT,
                        "Show file name extensions",
                        self.cfg.show_extensions,
                        true,
                    ),
                    item(M_COMPACT, "Compact view", self.cfg.compact, true),
                    item(
                        M_THUMB_STORE,
                        "Store thumbnails inside folders (thumbs26.db)",
                        self.cfg.thumbs == crate::config::ThumbLocation::InFolder,
                        true,
                    ),
                    sep(),
                    item(
                        M_THEME,
                        "Theme: Windows default",
                        th == crate::theme::PREF_SYSTEM,
                        true,
                    ),
                    item(
                        M_THEME + 1,
                        "Theme: Light",
                        th == crate::theme::PREF_LIGHT,
                        true,
                    ),
                    item(
                        M_THEME + 2,
                        "Theme: Dark",
                        th == crate::theme::PREF_DARK,
                        true,
                    ),
                    item(
                        M_THEME + 3,
                        "Theme: OLED Black",
                        th == crate::theme::PREF_OLED,
                        true,
                    ),
                    item(
                        M_MICA,
                        "Mica backdrop",
                        self.cfg.mica,
                        crate::theme::mica_supported(),
                    ),
                    sep(),
                    item(M_SETTINGS, "Settings\tCtrl+,", false, true),
                    item(M_PROPERTIES, "Properties", false, true),
                ];
                let mx = anchor.map(|r| r.l).unwrap_or(x);
                self.effects.push(Effect::Menu {
                    kind: MenuKind::More,
                    x: mx,
                    y: my,
                    items,
                });
            }
            Cmd::Properties => self.properties(),
            Cmd::Preview => self.toggle_preview(),
            Cmd::Settings => self.toggle_settings(),
            Cmd::SearchOptions => {
                let items = self.search_option_items();
                self.effects.push(Effect::Menu {
                    kind: MenuKind::SearchOptions,
                    x: mx,
                    y: my,
                    items,
                });
            }
            Cmd::CloseSearch => self.close_search(),
        }
    }

    fn search_opts(&self) -> crate::fs::SearchOpts {
        match &self.tab().loc {
            Location::Search { opts, .. } => *opts,
            _ => crate::fs::SearchOpts {
                system: self.cfg.search_system_files,
                ..Default::default()
            },
        }
    }

    fn search_option_items(&self) -> Vec<(u32, String, bool, bool)> {
        use crate::fs::{DateFilter, KindFilter, SizeFilter};
        let o = self.search_opts();
        let has_folder = matches!(&self.tab().loc, Location::Search { root, .. } if !root.as_os_str().is_empty());
        let mut v = vec![
            item(M_SUB_ALL, "All subfolders", o.subfolders, true),
            item(M_SUB_HERE, "Current folder", !o.subfolders, has_folder),
            sep(),
            item(0, ">Date modified", false, true),
        ];
        for (i, d) in DateFilter::ALL.iter().enumerate() {
            v.push(item(M_DATE + i as u32, d.label(), o.date == Some(*d), true));
        }
        v.push(item(0, "<", false, true));
        v.push(item(0, ">Type", false, true));
        for (i, k) in KindFilter::ALL.iter().enumerate() {
            v.push(item(M_KIND + i as u32, k.label(), o.kind == Some(*k), true));
        }
        v.push(item(0, "<", false, true));
        v.push(item(0, ">Size", false, true));
        for (i, s) in SizeFilter::ALL.iter().enumerate() {
            v.push(item(M_SIZE + i as u32, s.label(), o.size == Some(*s), true));
        }
        v.push(item(0, "<", false, true));
        v.push(sep());
        v.push(item(M_SYSTEM, "System files", o.system, true));
        v.push(sep());
        v.push(item(
            M_INDEX,
            "Instant search index (all drives)",
            self.cfg.index_drives,
            true,
        ));
        v
    }

    /// Applies a Search options choice by re-running the search with new options.
    fn search_option_chosen(&mut self, id: u32) {
        use crate::fs::{DateFilter, KindFilter, SizeFilter};
        let Location::Search {
            root,
            query,
            mut opts,
        } = self.tab().loc.clone()
        else {
            return;
        };
        let toggle = |cur: Option<usize>, i: usize| if cur == Some(i) { None } else { Some(i) };
        match id {
            M_SUB_ALL => opts.subfolders = true,
            M_SUB_HERE => opts.subfolders = false,
            i if (M_DATE..M_DATE + 8).contains(&i) => {
                let cur = opts
                    .date
                    .and_then(|d| DateFilter::ALL.iter().position(|x| *x == d));
                opts.date = toggle(cur, (i - M_DATE) as usize).map(|k| DateFilter::ALL[k]);
            }
            i if (M_KIND..M_KIND + 7).contains(&i) => {
                let cur = opts
                    .kind
                    .and_then(|d| KindFilter::ALL.iter().position(|x| *x == d));
                opts.kind = toggle(cur, (i - M_KIND) as usize).map(|k| KindFilter::ALL[k]);
            }
            i if (M_SIZE..M_SIZE + 7).contains(&i) => {
                let cur = opts
                    .size
                    .and_then(|d| SizeFilter::ALL.iter().position(|x| *x == d));
                opts.size = toggle(cur, (i - M_SIZE) as usize).map(|k| SizeFilter::ALL[k]);
            }
            M_SYSTEM => {
                opts.system = !opts.system;
                self.cfg.search_system_files = opts.system;
                self.effects.push(Effect::SaveConfig);
            }
            M_INDEX => {
                self.cfg.index_drives = !self.cfg.index_drives;
                self.effects.push(Effect::SaveConfig);
                if self.cfg.index_drives {
                    crate::index::start();
                }
                return;
            }
            _ => return,
        }
        self.navigate(Location::Search { root, query, opts });
    }

    pub fn close_search(&mut self) {
        self.search.set("");
        if let Location::Search { root, .. } = self.tab().loc.clone() {
            if root.as_os_str().is_empty() {
                self.navigate(Location::ThisPc);
            } else {
                self.navigate(Location::Folder(root));
            }
        }
    }

    pub fn view_items(&self, base: u32) -> Vec<(u32, String, bool, bool)> {
        let cur = self.tab().view.mode;
        let mut v: Vec<_> = ViewMode::ALL
            .iter()
            .enumerate()
            .map(|(i, m)| item(base + M_VIEW + i as u32, m.label(), *m == cur, true))
            .collect();
        v.push(sep());
        v.push(item(
            base + M_COMPACT,
            "Compact view",
            self.cfg.compact,
            true,
        ));
        v.push(item(
            base + M_HIDDEN,
            "Hidden items",
            self.cfg.show_hidden,
            true,
        ));
        v.push(item(
            base + M_EXT,
            "File name extensions",
            self.cfg.show_extensions,
            true,
        ));
        v.push(sep());
        v.push(item(
            base + M_PREVIEW,
            "Preview pane	Alt+P",
            self.cfg.show_preview,
            true,
        ));
        v
    }

    pub fn sort_items(&self, base: u32) -> Vec<(u32, String, bool, bool)> {
        let view = &self.tab().view;
        let in_bin = self.tab().loc == Location::RecycleBin;
        let mut v: Vec<_> = view
            .cols
            .iter()
            .enumerate()
            .map(|(i, (c, _))| {
                item(
                    base + M_SORT + i as u32,
                    c.title_in(in_bin),
                    view.sort == *c,
                    true,
                )
            })
            .collect();
        v.push(sep());
        v.push(item(base + M_ASC, "Ascending", view.asc, true));
        v.push(item(base + M_DESC, "Descending", !view.asc, true));
        v.push(sep());
        v.push(item(
            base + M_FOLDERS_TOP,
            "Folders always at top",
            self.cfg.folders_on_top,
            true,
        ));
        v
    }

    /// A menu choice (ids from our own menus; background/item menus pass ids minus OWN_BASE).
    pub fn menu_chosen(&mut self, kind: Option<MenuKind>, id: u32) {
        if let Some(MenuKind::Crumb(paths)) = &kind {
            if let Some(idx) = id.checked_sub(M_CRUMB) {
                if let Some(p) = paths.get(idx as usize) {
                    let loc = if p.as_os_str() == "::thispc" {
                        Location::ThisPc
                    } else if crate::shell::is_shell_path(p) {
                        Location::Shell(p.to_string_lossy().into_owned())
                    } else {
                        Location::Folder(p.clone())
                    };
                    self.navigate(loc);
                }
            }
            return;
        }
        if let Some(MenuKind::SearchOptions) = kind {
            self.search_option_chosen(id);
            self.invalidate();
            return;
        }
        if let Some(MenuKind::TabMenu(i)) = kind {
            if i >= self.tabs.len() {
                return;
            }
            match id {
                M_TAB_CLOSE => self.close_tab(i),
                M_TAB_OTHERS => {
                    let keep = self.tabs.remove(i);
                    for t in self.tabs.drain(..) {
                        t.close();
                    }
                    self.tabs.push(keep);
                    self.active = 0;
                    self.release_thumbnails();
                    self.sync_title();
                }
                M_TAB_DUP => {
                    let loc = self.tabs[i].loc.clone();
                    self.active = i;
                    self.new_tab(loc);
                }
                _ => {}
            }
            self.invalidate();
            return;
        }
        match id {
            i if (M_VIEW..M_VIEW + 7).contains(&i) => {
                self.set_view_mode(ViewMode::ALL[(i - M_VIEW) as usize])
            }
            M_COMPACT => {
                self.cfg.compact = !self.cfg.compact;
                self.effects.push(Effect::SaveConfig);
                self.clamp_scroll();
            }
            M_HIDDEN => {
                self.cfg.show_hidden = !self.cfg.show_hidden;
                self.effects.push(Effect::SaveConfig);
                self.reapply_filters();
            }
            M_PROTECTED => {
                self.cfg.show_protected = !self.cfg.show_protected;
                self.effects.push(Effect::SaveConfig);
                self.reapply_filters();
            }
            M_PREVIEW => self.toggle_preview(),
            M_EXT => {
                self.cfg.show_extensions = !self.cfg.show_extensions;
                self.effects.push(Effect::SaveConfig);
            }
            M_THUMB_STORE => {
                use crate::config::ThumbLocation;
                self.cfg.thumbs = if self.cfg.thumbs == ThumbLocation::InFolder {
                    ThumbLocation::Central
                } else {
                    ThumbLocation::InFolder
                };
                self.effects.push(Effect::SaveConfig);
            }
            i if (M_THEME..M_THEME + 4).contains(&i) => {
                self.cfg.theme = match i - M_THEME {
                    1 => crate::theme::PREF_LIGHT,
                    2 => crate::theme::PREF_DARK,
                    3 => crate::theme::PREF_OLED,
                    _ => crate::theme::PREF_SYSTEM,
                };
                self.effects.push(Effect::SaveConfig);
                self.effects.push(Effect::ApplyTheme);
            }
            M_FOLDERS_TOP => {
                self.cfg.folders_on_top = !self.cfg.folders_on_top;
                self.effects.push(Effect::SaveConfig);
                self.reapply_filters();
            }
            M_MICA => {
                self.cfg.mica = !self.cfg.mica;
                self.effects.push(Effect::SaveConfig);
                self.effects.push(Effect::ApplyTheme);
            }
            i if (M_SORT..M_SORT + 10).contains(&i) => {
                if let Some(&(c, _)) = self.tab().view.cols.get((i - M_SORT) as usize) {
                    let asc = self.tab().view.asc;
                    self.set_sort(c, Some(asc));
                }
            }
            M_ASC | M_DESC => {
                let col = self.tab().view.sort;
                self.set_sort(col, Some(id == M_ASC));
            }
            M_NEW_FOLDER => self.new_folder(),
            M_NEW_TEXT => self.new_text_document(),
            M_SELECT_ALL => self.tab_mut().select_all(),
            M_SELECT_NONE => self.tab_mut().clear_selection(),
            M_INVERT => self.tab_mut().invert_selection(),
            M_PROPERTIES => self.properties(),
            M_TERMINAL => {
                if let Some(p) = self.tab().loc.folder() {
                    self.effects.push(Effect::OpenTerminal(p.to_path_buf()));
                }
            }
            M_PIN => {
                if let Some(p) = self.tab().loc.folder().map(Path::to_path_buf) {
                    let pin = !self.nav.is_pinned(&p);
                    self.effects.push(Effect::Pin {
                        paths: vec![p],
                        pin,
                    });
                }
            }
            M_ITEM_PIN => {
                let paths: Vec<PathBuf> = self
                    .tab()
                    .selected_paths()
                    .into_iter()
                    .filter(|p| p.is_dir())
                    .collect();
                if !paths.is_empty() {
                    let pin = !paths.iter().all(|p| self.nav.is_pinned(p));
                    self.effects.push(Effect::Pin { paths, pin });
                }
            }
            M_COPY_PATH => {
                if let Some(p) = self.tab().loc.base() {
                    crate::platform::set_clipboard_text(&p.to_string_lossy());
                }
            }
            M_ITEM_COPY_PATH => {
                let paths: Vec<String> = self
                    .tab()
                    .selected_paths()
                    .iter()
                    .map(|p| format!("\"{}\"", p.display()))
                    .collect();
                crate::platform::set_clipboard_text(&paths.join("\r\n"));
            }
            M_NEW_WINDOW => self.effects.push(Effect::NewWindow(
                self.tab().loc.folder().map(Path::to_path_buf),
            )),
            M_SETTINGS => self.toggle_settings(),
            M_OPEN_TAB => {
                for p in self.tab().selected_paths() {
                    self.new_tab(Location::Folder(p));
                }
            }
            M_OPEN_WINDOW => {
                for p in self.tab().selected_paths() {
                    self.effects.push(Effect::NewWindow(Some(p)));
                }
            }
            M_REFRESH => self.refresh(),
            M_PASTE => self.paste(),
            M_RUN_ADMIN => {
                if let Some(p) = self.tab().selected_paths().into_iter().next() {
                    self.effects.push(Effect::RunAsAdmin(p));
                }
            }
            M_EXTRACT_HERE => {
                if let Some(zip) = self.tab().selected_paths().into_iter().next() {
                    if let Some(dest) = zip.parent().map(Path::to_path_buf) {
                        self.effects.push(Effect::ExtractZip { zip, dest });
                    }
                }
            }
            M_EXTRACT_FOLDER => {
                if let Some(zip) = self.tab().selected_paths().into_iter().next() {
                    let stem = zip
                        .file_stem()
                        .map(|s| s.to_string_lossy().into_owned())
                        .unwrap_or_else(|| "Extracted".into());
                    let dest = zip.parent().unwrap_or_else(|| Path::new(".")).join(stem);
                    self.effects.push(Effect::ExtractZip { zip, dest });
                }
            }
            M_TRASH_RESTORE => {
                let paths = self.tab().selected_paths();
                if !paths.is_empty() {
                    self.effects.push(Effect::TrashRestore(paths));
                }
            }
            M_TRASH_DELETE => {
                let paths = self.tab().selected_paths();
                self.ask_delete_permanently(paths);
            }
            M_TRASH_EMPTY => self.ask_empty_trash(),
            _ => {}
        }
        self.invalidate();
    }

    // ---- keyboard -----------------------------------------------------------------------------

    fn on_key(&mut self, vk: u32, mods: Mods) {
        self.tooltip = None;
        // Explorer's "Replace or Skip Files" dialog answers to Enter (its default command is
        // "Replace the file in the destination") and to Escape, which cancels the whole operation
        // rather than just this one file.
        if self.confirm_del.is_some() {
            match vk {
                VK_RETURN => self.run_confirm_delete(),
                VK_ESCAPE => self.confirm_del = None,
                _ => return,
            }
            return;
        }
        // Explorer's "File In Use" question: Enter retries, Escape cancels the whole operation.
        if self.active_locked.is_some() {
            match vk {
                VK_RETURN => self.answer_locked(crate::ops::LockAction::Retry),
                VK_ESCAPE => self.answer_locked(crate::ops::LockAction::Cancel),
                _ => return,
            }
            return;
        }
        // Replace prompt: Enter = Yes, Escape = the item keeps its name and the editor stays open.
        if self.rename_ask.is_some() {
            match vk {
                VK_RETURN => self.answer_rename_ask(true),
                VK_ESCAPE => self.answer_rename_ask(false),
                _ => return,
            }
            return;
        }
        if let Some(conf) = self.active_conflict.clone() {
            if self.conflict_compare {
                // The compare view answers with Continue / Cancel only.
                match vk {
                    VK_RETURN => self.click_conflict_continue(),
                    VK_ESCAPE => self.click_conflict_cancel(conf.id),
                    _ => return,
                }
                return;
            }
            match vk {
                VK_RETURN => {
                    self.answer_conflict(conf.id, crate::ops::ConflictChoice::Replace);
                    return;
                }
                VK_ESCAPE => {
                    self.active_conflict = None;
                    self.conflict_apply_all = false;
                    if let Some(ctrl) = crate::ops::get(conf.id) {
                        ctrl.cancel();
                    }
                    self.invalidate();
                    return;
                }
                _ => {}
            }
        }
        if self.confirm_ext.is_some() {
            match vk {
                VK_RETURN => {
                    if let Some((path, new_name, _)) = self.confirm_ext.take() {
                        self.dispatch_rename(path, new_name, usize::MAX);
                    }
                }
                VK_ESCAPE => self.confirm_ext = None,
                _ => {}
            }
            return;
        }
        if self.ctx_menu.is_some() {
            match vk {
                VK_ESCAPE => {
                    if let Some(cm) = self.ctx_menu.as_mut() {
                        if cm.open_sub.is_some() {
                            cm.open_sub = None;
                            cm.sub_hover = None;
                            return;
                        }
                    }
                    self.ctx_menu = None;
                    return;
                }
                VK_RIGHT => {
                    if let Some(cm) = self.ctx_menu.as_mut() {
                        if let Some(it) = cm.hover.and_then(|hi| cm.items.get(hi)) {
                            if it.enabled && !it.sub.is_empty() {
                                cm.open_sub = cm.hover;
                                cm.sub_hover = it.sub.iter().position(|e| !e.sep && e.enabled);
                            }
                        }
                    }
                    return;
                }
                VK_LEFT => {
                    if let Some(cm) = self.ctx_menu.as_mut() {
                        if cm.open_sub.is_some() {
                            cm.open_sub = None;
                            cm.sub_hover = None;
                        }
                    }
                    return;
                }
                VK_UP | VK_DOWN => {
                    if let Some(cm) = self.ctx_menu.as_mut() {
                        if let Some(oi) = cm.open_sub {
                            if let Some(parent) = cm.items.get(oi) {
                                let valid: Vec<usize> = parent
                                    .sub
                                    .iter()
                                    .enumerate()
                                    .filter(|(_, e)| !e.sep && e.enabled)
                                    .map(|(i, _)| i)
                                    .collect();
                                if !valid.is_empty() {
                                    let cur = cm
                                        .sub_hover
                                        .and_then(|h| valid.iter().position(|&v| v == h));
                                    let next = match (cur, vk == VK_DOWN) {
                                        (Some(idx), true) => valid[(idx + 1) % valid.len()],
                                        (Some(idx), false) => {
                                            valid[(idx + valid.len() - 1) % valid.len()]
                                        }
                                        (None, true) => valid[0],
                                        (None, false) => valid[valid.len() - 1],
                                    };
                                    cm.sub_hover = Some(next);
                                }
                                return;
                            }
                        }
                        let valid: Vec<usize> = cm
                            .items
                            .iter()
                            .enumerate()
                            .filter(|(_, e)| !e.sep && e.enabled)
                            .map(|(i, _)| i)
                            .collect();
                        if !valid.is_empty() {
                            let cur = cm.hover.and_then(|h| valid.iter().position(|&v| v == h));
                            let next = match (cur, vk == VK_DOWN) {
                                (Some(idx), true) => valid[(idx + 1) % valid.len()],
                                (Some(idx), false) => valid[(idx + valid.len() - 1) % valid.len()],
                                (None, true) => valid[0],
                                (None, false) => valid[valid.len() - 1],
                            };
                            cm.hover = Some(next);
                        }
                    }
                    return;
                }
                VK_RETURN => {
                    let chosen = self.ctx_menu.as_ref().and_then(|m| {
                        if let (Some(oi), Some(sj)) = (m.open_sub, m.sub_hover) {
                            return m.items.get(oi)?.sub.get(sj).map(|e| (e.id, false));
                        }
                        m.hover
                            .and_then(|i| m.items.get(i))
                            .map(|e| (e.id, !e.sub.is_empty()))
                    });
                    if let Some((id, has_sub)) = chosen {
                        if has_sub {
                            if let Some(cm) = self.ctx_menu.as_mut() {
                                cm.open_sub = cm.hover;
                                cm.sub_hover = cm
                                    .hover
                                    .and_then(|hi| cm.items.get(hi))
                                    .and_then(|it| it.sub.iter().position(|e| !e.sep && e.enabled));
                            }
                        } else {
                            self.run_ctx_action(id, mods);
                        }
                    }
                    return;
                }
                _ => {}
            }
        }
        // If the Spacebar image lightbox is open, route navigation/close keys straight to it.
        if self.lightbox.open {
            match vk {
                VK_SPACE | VK_ESCAPE => self.close_lightbox(),
                VK_LEFT => self.step_lightbox(-1),
                VK_RIGHT => self.step_lightbox(1),
                _ => {}
            }
            return;
        }
        // Shortcuts that work everywhere.
        match (vk, mods.ctrl, mods.shift, mods.alt) {
            (0xBC, true, false, false) => return self.toggle_settings(), // Ctrl+,
            (VK_ESCAPE, false, false, false) if self.settings_open => {
                self.settings_open = false;
                return;
            }
            (0x54, true, false, false) => return self.new_tab(Location::ThisPc), // Ctrl+T
            (0x57, true, false, false) => return self.close_tab(self.active),    // Ctrl+W
            (VK_TAB, true, shift, false) => {
                let n = self.tabs.len();
                if n > 0 {
                    let i = if shift {
                        (self.active + n - 1) % n
                    } else {
                        (self.active + 1) % n
                    };
                    self.activate_tab(i);
                }
                return;
            }
            (VK_LEFT, false, false, true) => return self.go_back(),
            (VK_RIGHT, false, false, true) => return self.go_forward(),
            (VK_UP, false, false, true) => return self.go_up(),
            (0x50, false, false, true) => return self.toggle_preview(), // Alt+P
            (0x44, false, false, true)
            | (0x4C, true, false, false)
            | (VK_F4, false, false, false) => {
                // Alt+D, Ctrl+L, F4: edit the address.
                let mut f = TextField::new(&self.address_text());
                f.select_all();
                self.address = Some(f);
                self.focus = Focus::Address;
                return self.start_caret();
            }
            (0x46, true, false, false)
            | (0x45, true, false, false)
            | (VK_F3, false, false, false) => {
                // Ctrl+F, Ctrl+E, F3: search.
                self.end_editing();
                self.focus = Focus::Search;
                self.search.select_all();
                return self.start_caret();
            }
            (0x4E, true, false, false) => {
                return self.effects.push(Effect::NewWindow(
                    self.tab().loc.folder().map(Path::to_path_buf),
                ));
            }
            (0x4E, true, true, false) => return self.new_folder(), // Ctrl+Shift+N
            (0x52, true, false, false) | (VK_F5, false, false, false)
                if self.focus != Focus::Rename =>
            {
                self.nav.refresh_drives();
                return self.refresh();
            }
            _ => {}
        }
        match self.focus {
            Focus::Address => return self.address_key(vk, mods),
            Focus::Search => return self.search_key(vk, mods),
            Focus::Rename => return self.rename_key(vk, mods),
            _ => {}
        }
        // Ctrl+Shift+1..7: views (Explorer order: extra large ... tiles).
        if mods.ctrl && mods.shift && (0x31..=0x37).contains(&vk) {
            return self.set_view_mode(ViewMode::ALL[(vk - 0x31) as usize]);
        }
        let g = self.grid();
        let n = self.tab().order.len();
        match vk {
            VK_RETURN if mods.alt => self.properties(),
            VK_RETURN => self.open_selection(mods),
            VK_BACK => self.go_back(),
            VK_DELETE => self.delete_selection(mods.shift),
            VK_F2 => self.begin_rename(),
            VK_APPS => self.selection_menu(mods.shift),
            VK_ESCAPE => {
                self.cut.clear();
            }
            0x41 if mods.ctrl => self.tab_mut().select_all(),
            0x43 if mods.ctrl => self.copy_selection(false),
            0x58 if mods.ctrl => self.copy_selection(true),
            0x56 if mods.ctrl => self.paste(),
            VK_ADD if mods.ctrl => {
                // Ctrl+Numpad+ : size all Name column to fit.
            }
            VK_SPACE if mods.ctrl => {
                if let Some(f) = self.tab().focus {
                    let t = self.tab_mut();
                    let on = !t.is_selected(f);
                    t.set_selected(f, on);
                }
            }
            VK_SPACE if !mods.ctrl && !mods.alt && !mods.shift => {
                self.open_lightbox_for_selection();
            }
            VK_PRIOR..=VK_DOWN if n > 0 => {
                if vk == VK_LEFT
                    && g.mode == ViewMode::Details
                    && self.tab().loc != Location::Gallery
                {
                    return;
                }
                let cur = self.tab().focus;
                let target = if self.tab().loc == Location::Gallery {
                    self.gallery_layout().step(cur.unwrap_or(0), vk)
                } else {
                    match cur {
                        Some(c) => g.step(c, vk, g.page_items()),
                        None => {
                            if vk == 0x23 {
                                n - 1
                            } else {
                                0
                            }
                        }
                    }
                };
                let t = self.tab_mut();
                if mods.shift {
                    let a = t.anchor.unwrap_or(cur.unwrap_or(0));
                    t.anchor = Some(a);
                    t.select_range(a, target, mods.ctrl);
                    t.focus = Some(target);
                } else if mods.ctrl {
                    t.focus = Some(target);
                } else {
                    t.select_only(target);
                }
                self.ensure_visible(target);
            }
            _ => {}
        }
        let _ = (VK_HOME, TIMER_LOADING);
    }

    fn on_char(&mut self, c: char) {
        match self.focus {
            Focus::Address => {
                if let Some(f) = self.address.as_mut() {
                    f.char(c);
                }
            }
            Focus::Search => {
                if self.search.char(c) == FieldAction::Changed {
                    self.schedule_search();
                }
            }
            Focus::Rename => {
                if let Some((_, f)) = self.rename.as_mut() {
                    if r#"\/:*?"<>|"#.contains(c) {
                        self.effects.push(Effect::Beep);
                        self.tooltip = Some((
                            "A file name can't contain any of the following characters: \\ / : * ? \" < > |".into(),
                            self.geo.rename_text.l,
                            self.geo.rename_text.b + 6.0,
                        ));
                    } else {
                        f.char(c);
                    }
                }
            }
            Focus::Items | Focus::Nav => {
                if c.is_control() {
                    return;
                }
                // Type-ahead: jump to the first item starting with what was typed recently.
                let (buf, last) = &mut self.typeahead;
                if last.elapsed().as_millis() > 1000 {
                    buf.clear();
                }
                *last = Instant::now();
                buf.extend(c.to_lowercase());
                let prefix = buf.clone();
                let show_ext = self.cfg.show_extensions;
                let t = self.tab();
                let start = if prefix.chars().count() == 1 {
                    t.focus.map(|f| f + 1).unwrap_or(0)
                } else {
                    t.focus.unwrap_or(0)
                };
                let n = t.order.len();
                let found = (0..n).map(|k| (start + k) % n.max(1)).find(|&p| {
                    t.entry_at(p)
                        .map(|e| e.display_name(show_ext).to_lowercase().starts_with(&prefix))
                        .unwrap_or(false)
                });
                if let Some(p) = found {
                    self.tab_mut().select_only(p);
                    self.ensure_visible(p);
                }
            }
        }
    }

    fn address_text(&self) -> String {
        match &self.tab().loc {
            Location::Gallery => "Gallery".into(),
            Location::RecycleBin => "Recycle Bin".into(),
            Location::Zip { path, prefix } if prefix.is_empty() => {
                path.to_string_lossy().into_owned()
            }
            Location::Zip { path, prefix } => format!("{}\\{prefix}", path.display()),
            Location::ThisPc => "This PC".into(),
            Location::Shell(p) => crate::shell::shell_display_name(p),
            Location::Folder(p) => p.to_string_lossy().into_owned(),
            Location::Search { root, .. } => root.to_string_lossy().into_owned(),
        }
    }

    fn address_key(&mut self, vk: u32, mods: Mods) {
        let Some(f) = self.address.as_mut() else {
            self.focus = Focus::Items;
            return;
        };
        match f.key(vk, mods) {
            FieldAction::Enter => {
                let text = f.text.trim().trim_matches('"').to_string();
                self.address = None;
                self.focus = Focus::Items;
                self.go_to_text(&text);
            }
            FieldAction::Escape | FieldAction::Tab => {
                self.address = None;
                self.focus = Focus::Items;
            }
            _ => {}
        }
        self.caret_on = true;
    }

    /// Address bar input: folders navigate, files open, "This PC" and %VARS% work.
    fn go_to_text(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        if text.eq_ignore_ascii_case("this pc") || text.eq_ignore_ascii_case("computer") {
            return self.navigate(Location::ThisPc);
        }
        if text.starts_with("::") {
            return self.navigate(Location::Shell(text.to_string()));
        }
        let expanded = expand_env(text);
        // Explorer's address box shows a phone as `This PC\Pixel 8\DCIM`, and that is the text a user
        // pastes here; it is a shell path, not a directory (`shell::device_path_from_text`).
        if let Some(parsing) = crate::shell::device_path_from_text(&expanded) {
            return self.navigate(Location::Shell(parsing));
        }
        let mut p = PathBuf::from(&expanded);
        if p.is_relative() {
            if let Some(base) = self.tab().loc.base() {
                p = base.join(&p);
            }
        }
        if expanded.len() == 2 && expanded.ends_with(':') {
            p = PathBuf::from(format!("{expanded}\\"));
        }
        if p.is_dir() {
            let p = std::path::absolute(&p).unwrap_or(p);
            self.navigate(Location::Folder(p));
        } else if p.exists() {
            self.effects.push(Effect::Open(p));
        } else {
            // URLs, shell: folders, apps on PATH... let the shell try.
            self.effects.push(Effect::Open(PathBuf::from(expanded)));
        }
    }

    fn schedule_search(&mut self) {
        self.effects.push(Effect::Timer {
            id: TIMER_SEARCH,
            ms: 150,
        });
    }

    pub fn run_search(&mut self) {
        let q = self.search.text.trim().to_string();
        let root = if self.cfg.search_all_drives {
            PathBuf::new()
        } else {
            match &self.tab().loc {
                Location::Folder(p) => p.clone(),
                Location::Search { root, .. } => root.clone(),
                // From This PC, Gallery, Recycle Bin, or portable device, search every indexed drive.
                Location::ThisPc
                | Location::Gallery
                | Location::RecycleBin
                | Location::Shell(_) => PathBuf::new(),
                Location::Zip { path, .. } => {
                    path.parent().map(Path::to_path_buf).unwrap_or_default()
                }
            }
        };
        if q.is_empty() {
            if matches!(self.tab().loc, Location::Search { .. }) {
                if root.as_os_str().is_empty() {
                    self.navigate(Location::ThisPc);
                } else {
                    self.navigate(Location::Folder(root));
                }
            }
        } else {
            let opts = self.search_opts();
            self.navigate(Location::Search {
                root,
                query: q,
                opts,
            });
        }
    }

    fn search_key(&mut self, vk: u32, mods: Mods) {
        match self.search.key(vk, mods) {
            FieldAction::Enter => {
                self.effects.push(Effect::KillTimer(TIMER_SEARCH));
                self.run_search();
                self.focus = Focus::Items;
            }
            FieldAction::Escape => {
                self.search.set("");
                self.focus = Focus::Items;
                self.run_search();
            }
            FieldAction::Tab => self.focus = Focus::Items,
            FieldAction::Changed => self.schedule_search(),
            _ => {}
        }
        self.caret_on = true;
    }

    fn rename_key(&mut self, vk: u32, mods: Mods) {
        let Some((pos, f)) = self.rename.as_mut() else {
            self.focus = Focus::Items;
            return;
        };
        let cur_pos = *pos;
        match f.key(vk, mods) {
            FieldAction::Enter => self.commit_rename(),
            FieldAction::Tab => {
                // Classic Explorer behavior: Tab commits rename and jumps to next (Shift+Tab: previous) item!
                self.commit_rename();
                let n = self.tab().order.len();
                if n > 0 {
                    let next = if mods.shift {
                        cur_pos.checked_sub(1).unwrap_or(n - 1)
                    } else {
                        (cur_pos + 1) % n
                    };
                    self.tab_mut().select_only(next);
                    self.ensure_visible(next);
                    self.begin_rename();
                }
            }
            FieldAction::Escape => {
                self.rename = None;
                self.focus = Focus::Items;
            }
            _ => {}
        }
        self.tooltip = None;
        self.caret_on = true;
    }

    fn start_caret(&mut self) {
        self.caret_on = true;
        self.effects.push(Effect::Timer {
            id: TIMER_CARET,
            ms: 530,
        });
    }

    pub fn on_timer(&mut self, id: usize) {
        match id {
            TIMER_CARET => {
                if matches!(self.focus, Focus::Address | Focus::Search | Focus::Rename) {
                    self.caret_on = !self.caret_on;
                } else {
                    self.effects.push(Effect::KillTimer(TIMER_CARET));
                }
            }
            TIMER_REFRESH => {
                self.effects.push(Effect::KillTimer(TIMER_REFRESH));
                self.refresh_due_tabs();
            }
            TIMER_LOADING => {
                if !self.tabs.iter().any(|t| t.loading) {
                    self.effects.push(Effect::KillTimer(TIMER_LOADING));
                }
            }
            super::TIMER_PREVIEW => self.load_preview(),
            super::TIMER_RENAME_CLICK => {
                self.effects
                    .push(Effect::KillTimer(super::TIMER_RENAME_CLICK));
                if let Some(pos) = self.rename_pending_pos.take() {
                    if self.tab().order.get(pos).is_some()
                        && self.tab().selection_count() == 1
                        && self.tab().is_selected(pos)
                    {
                        self.begin_rename();
                    }
                }
            }
            TIMER_SEARCH => {
                self.effects.push(Effect::KillTimer(TIMER_SEARCH));
                self.run_search();
            }
            _ => {}
        }
        self.invalidate();
    }

    // ---- actions ------------------------------------------------------------------------------

    pub fn open_selection(&mut self, mods: Mods) {
        // What is in the Recycle Bin is restored or deleted for good, and nothing else: glint lays the
        // same rule out, because opening a bin item runs the deleted program from the `$R…` file
        // Windows keeps it in - an installer would start under a name no one chose. Enter shows the
        // item instead, which here means the image preview when there is a picture to show.
        if self.tab().loc == Location::RecycleBin {
            self.open_lightbox_for_selection();
            return;
        }
        // Browsing inside a ZIP archive.
        if let Location::Zip {
            path: zip_path,
            prefix,
        } = self.tab().loc.clone()
        {
            let first = self.tab().order.iter().find_map(|&i| {
                let idx = i as usize;
                if !self.tab().sel.get(idx).copied().unwrap_or(false) {
                    return None;
                }
                let e = self.tab().entries.get(idx)?;
                Some((e.name.clone(), e.is_dir))
            });
            if let Some((name, is_dir)) = first {
                let inner = if prefix.is_empty() {
                    name
                } else {
                    format!("{}/{name}", prefix.trim_end_matches('/'))
                };
                if is_dir {
                    self.navigate(Location::Zip {
                        path: zip_path,
                        prefix: inner,
                    });
                } else {
                    self.effects.push(Effect::OpenZipFile {
                        zip: zip_path,
                        inner,
                    });
                }
            }
            return;
        }
        let t = self.tab();
        let entries: Vec<(PathBuf, bool, String)> = t
            .order
            .iter()
            .filter_map(|&i| {
                let idx = i as usize;
                if !t.sel.get(idx).copied().unwrap_or(false) {
                    return None;
                }
                let e = t.entries.get(idx)?;
                Some((e.path.clone(), e.is_dir, e.ext.clone()))
            })
            .collect();
        let mut navigated = false;
        for (path, is_dir, ext) in entries {
            // Fast zero-extraction ZIP browsing!
            if !is_dir && ext == ".zip" && !crate::shell::is_shell_path(&path) {
                let loc = Location::Zip {
                    path,
                    prefix: String::new(),
                };
                if !navigated && !mods.ctrl {
                    navigated = true;
                    self.navigate(loc);
                } else {
                    self.new_tab(loc);
                }
                continue;
            }
            if crate::shell::is_shell_path(&path) {
                if is_dir {
                    let loc = Location::Shell(path.to_string_lossy().into_owned());
                    if !navigated && !mods.ctrl {
                        navigated = true;
                        self.navigate(loc);
                    } else {
                        self.new_tab(loc);
                    }
                } else {
                    self.effects.push(Effect::Open(path));
                }
                continue;
            }
            let target = if is_dir {
                Some(path.clone())
            } else if ext == ".lnk" {
                shell::resolve_link(&path).filter(|p| p.is_dir())
            } else {
                None
            };
            match target {
                Some(dir) if !navigated && !mods.ctrl => {
                    navigated = true;
                    self.navigate(Location::Folder(dir));
                }
                Some(dir) => self.new_tab(Location::Folder(dir)),
                None => self.effects.push(Effect::Open(path)),
            }
        }
    }

    // ---- Spacebar Quick Image Viewer (images only) --------------------------------------------

    fn image_positions_in_tab(&self) -> Vec<usize> {
        let t = self.tab();
        t.order
            .iter()
            .enumerate()
            .filter(|(_, &i)| {
                t.entries
                    .get(i as usize)
                    .is_some_and(|e| !e.is_dir && crate::fs::is_image_ext(&e.ext))
            })
            .map(|(pos, _)| pos)
            .collect()
    }

    pub fn open_lightbox_for_selection(&mut self) {
        let t = self.tab();
        let Some(pos) = t.focus.or_else(|| t.selected().first().copied()) else {
            return;
        };
        let Some(e) = t.entry_at(pos) else {
            return;
        };
        // Strictly images only!
        if e.is_dir || !crate::fs::is_image_ext(&e.ext) {
            return;
        }
        let img_positions = self.image_positions_in_tab();
        let idx = img_positions.iter().position(|&p| p == pos).unwrap_or(0);
        self.load_lightbox_item(pos, idx + 1, img_positions.len());
    }

    fn load_lightbox_item(&mut self, pos: usize, pos_in_images: usize, total_images: usize) {
        let Some(e) = self.tab().entry_at(pos).cloned() else {
            return;
        };
        if let Some(old) = self.lightbox.image.take() {
            self.images.remove(&old);
        }
        self.lightbox.gen += 1;
        let gen = self.lightbox.gen;
        self.lightbox.open = true;
        self.lightbox.loading = true;
        self.lightbox.path = Some(e.path.clone());
        self.lightbox.name = e.display_name(self.cfg.show_extensions).to_string();
        self.lightbox.size = e.size;
        self.lightbox.dims = None;
        self.lightbox.pos_in_images = pos_in_images;
        self.lightbox.total_images = total_images;

        let max_w = ((self.size.0 - 112.0) * self.scale).max(512.0) as u32;
        let max_h = ((self.size.1 - 120.0) * self.scale).max(512.0) as u32;
        let notifier = self.notifier.clone();
        let path = e.path;
        std::thread::spawn(move || {
            let hr = unsafe {
                windows::Win32::System::Com::CoInitializeEx(
                    None,
                    windows::Win32::System::Com::COINIT_MULTITHREADED,
                )
            };
            let bmp = crate::thumbs::decode_file(&path, max_w, max_h)
                .or_else(|| crate::thumbs::extract_any(&path, max_w.max(max_h).min(2048)));
            let dims = bmp.as_ref().map(|b| (b.w, b.h));
            if hr.is_ok() {
                unsafe {
                    windows::Win32::System::Com::CoUninitialize();
                }
            }
            notifier.send(crate::msg::Msg::LightboxImage { gen, bmp, dims });
        });
        self.invalidate();
    }

    pub fn step_lightbox(&mut self, delta: isize) {
        let img_positions = self.image_positions_in_tab();
        if img_positions.len() <= 1 {
            return;
        }
        let cur_idx = self.lightbox.pos_in_images.saturating_sub(1) as isize;
        let n = img_positions.len() as isize;
        let next_idx = ((cur_idx + delta) % n + n) % n;
        let next_pos = img_positions[next_idx as usize];
        self.tab_mut().select_only(next_pos);
        self.ensure_visible(next_pos);
        self.load_lightbox_item(next_pos, next_idx as usize + 1, img_positions.len());
    }

    pub fn close_lightbox(&mut self) {
        self.lightbox.open = false;
        self.lightbox.loading = false;
        self.invalidate();
    }

    fn selection_menu(&mut self, extended: bool) {
        let paths = self.tab().selected_paths();
        let pos = self.tab().focus;
        let (x, y) = match pos {
            Some(p) => {
                let r = self.grid().screen(p, self.tab().scroll);
                (r.l + 24.0, r.cy())
            }
            None => (self.geo.items.l + 24.0, self.geo.items.t + 24.0),
        };
        if paths.is_empty() {
            if extended {
                let folder = self.tab().loc.folder().map(Path::to_path_buf);
                self.effects.push(Effect::BackgroundMenu { folder, x, y });
            } else {
                self.open_bg_ctx_menu(x, y);
            }
        } else if extended {
            self.effects.push(Effect::ItemMenu {
                paths,
                x,
                y,
                extended: true,
            });
        } else {
            self.open_item_ctx_menu(paths, x, y);
        }
    }

    // ---- Modern Windows 11 OLED context menu builder & dispatcher -----------------------------

    fn open_item_ctx_menu(&mut self, paths: Vec<PathBuf>, x: f32, y: f32) {
        if paths.iter().any(|p| crate::shell::is_shell_path(p)) {
            self.effects.push(Effect::ItemMenu {
                paths,
                x,
                y,
                extended: false,
            });
            return;
        }
        use super::paint::glyph;
        use super::{ContextMenuState, CtxEntry};
        let row = |id: u32, g: char, label: &str, sc: &'static str, enabled: bool, danger: bool| {
            CtxEntry {
                id,
                glyph: g,
                icon: None,
                label: label.to_string(),
                shortcut: sc,
                enabled,
                danger,
                sep: false,
                sub: Vec::new(),
            }
        };
        let row_icon =
            |id: u32, g: char, icon: Option<crate::scene::ImageKey>, label: &str, enabled: bool| {
                CtxEntry {
                    id,
                    glyph: g,
                    icon,
                    label: label.to_string(),
                    shortcut: "",
                    enabled,
                    danger: false,
                    sep: false,
                    sub: Vec::new(),
                }
            };
        let row_sub_icon = |id: u32,
                            g: char,
                            icon: Option<crate::scene::ImageKey>,
                            label: &str,
                            enabled: bool,
                            sub: Vec<CtxEntry>| {
            CtxEntry {
                id,
                glyph: g,
                icon,
                label: label.to_string(),
                shortcut: "",
                enabled,
                danger: false,
                sep: false,
                sub,
            }
        };
        let srow = || CtxEntry {
            id: 0,
            glyph: ' ',
            icon: None,
            label: String::new(),
            shortcut: "",
            enabled: false,
            danger: false,
            sep: true,
            sub: Vec::new(),
        };
        let one = paths.len() == 1;
        let all_dirs = paths.iter().all(|p| p.is_dir());
        let Some(p_first) = paths.first() else {
            return;
        };
        let first_ext = p_first
            .extension()
            .and_then(|e| e.to_str())
            .map(|s| s.to_ascii_lowercase())
            .unwrap_or_default();
        let stem = if one {
            p_first
                .file_stem()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_else(|| "Archive".into())
        } else {
            p_first
                .parent()
                .and_then(|p| p.file_name())
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_else(|| "Archive".into())
        };
        let is_exe = one
            && matches!(
                first_ext.as_str(),
                "exe" | "bat" | "cmd" | "ps1" | "msi" | "msc"
            );
        let is_archive = one
            && matches!(
                first_ext.as_str(),
                "zip" | "7z" | "rar" | "tar" | "gz" | "tgz" | "xz" | "bz2"
            );
        let is_image = one && crate::fs::is_image_ext(&format!(".{first_ext}"));
        let is_video = one && crate::fs::is_video_ext(&format!(".{first_ext}"));
        let in_virtual = matches!(self.tab().loc, Location::Gallery | Location::Search { .. });
        let can_write = self.tab().loc.base().is_some() || all_dirs || in_virtual;
        let is_pinned = all_dirs && paths.iter().all(|p| self.nav.is_pinned(p));

        let quick_bar = vec![
            (M_CTX_CUT, glyph::CUT, "Cut", can_write),
            (M_CTX_COPY, glyph::COPY, "Copy", true),
            (M_CTX_RENAME, glyph::RENAME, "Rename", one && can_write),
            (M_CTX_COPY_PATH, '\u{E71B}', "Copy path", true),
            (M_CTX_DELETE, glyph::DELETE, "Delete", can_write),
        ];

        let mut items = vec![row(
            M_CTX_OPEN,
            if is_video { glyph::PLAY } else { '\u{E8E5}' },
            if is_video { "Play" } else { "Open" },
            "Enter",
            true,
            false,
        )];
        if in_virtual && one {
            items.push(row(
                M_CTX_OPEN_LOC,
                '\u{E8DA}',
                "Open file location",
                "",
                true,
                false,
            ));
        }
        if all_dirs {
            items.push(row(
                M_CTX_OPEN_TAB,
                '\u{E710}',
                "Open in new tab",
                "",
                true,
                false,
            ));
            items.push(row(
                M_CTX_OPEN_WIN,
                '\u{E8A7}',
                "Open in new window",
                "",
                true,
                false,
            ));
            if one {
                items.push(row(
                    M_CTX_TERMINAL,
                    '\u{E756}',
                    "Open in Terminal",
                    "",
                    true,
                    false,
                ));
            }
            items.push(row(
                M_CTX_PIN,
                glyph::PIN,
                if is_pinned {
                    "Unpin from Quick access"
                } else {
                    "Pin to Favorites"
                },
                "",
                true,
                false,
            ));
        } else if is_exe {
            items.push(row(
                M_CTX_ADMIN,
                '\u{E7EF}',
                "Run as administrator",
                "",
                true,
                false,
            ));
        } else if is_archive {
            items.push(row(
                M_CTX_EXTRACT_HERE,
                '\u{F012}',
                "Extract here",
                "",
                true,
                false,
            ));
            items.push(row(
                M_CTX_EXTRACT_DIR,
                '\u{E8DE}',
                &format!("Extract to \"{stem}\\\""),
                "",
                true,
                false,
            ));
        }
        if !all_dirs && one {
            items.push(row(
                M_CTX_OPEN_WITH,
                '\u{E7AC}',
                "Open with...",
                "",
                true,
                false,
            ));
        }
        items.push(row(
            M_CTX_COMPRESS_ZIP,
            '\u{F012}',
            "Compress to ZIP",
            "",
            can_write,
            false,
        ));
        items.push(row(
            M_CTX_COPY_PATH,
            '\u{E71B}',
            "Copy as path",
            "Ctrl+Shift+C",
            true,
            false,
        ));
        items.push(row(
            M_CTX_PROPS,
            glyph::PROPERTIES,
            "Properties",
            "Alt+Enter",
            true,
            false,
        ));

        // Installed app shortcuts section — varies cleanly by file type and includes real app icons
        // + cascading submenus matching Windows Explorer shell extensions (WinRAR >, 7-Zip >).
        let mut extras = Vec::new();
        if one && !all_dirs && !is_image && !is_video && !is_exe && !is_archive {
            let np_icon = find_notepad().and_then(|p| cached_app_icon(&p));
            extras.push(row_icon(
                M_CTX_NOTEPAD,
                '\u{E70B}',
                np_icon,
                "Edit in Notepad",
                true,
            ));
            if let Some(npp) = find_npp() {
                extras.push(row_icon(
                    M_CTX_NPP,
                    '\u{E70F}',
                    cached_app_icon(&npp),
                    "Edit with Notepad++",
                    true,
                ));
            }
        }
        if one && (all_dirs || (!is_image && !is_video)) {
            if let Some(code) = find_vscode() {
                extras.push(row_icon(
                    M_CTX_VSCODE,
                    '\u{E943}',
                    cached_app_icon(&code),
                    "Open with Code",
                    true,
                ));
            }
        }
        if let Some(wr) = find_winrar() {
            let wr_icon = cached_app_icon(&wr);
            let mut wr_sub = Vec::new();
            if is_archive {
                wr_sub.push(row_icon(
                    M_CTX_WINRAR_OPEN,
                    '\u{F012}',
                    wr_icon,
                    "Open with WinRAR",
                    true,
                ));
                wr_sub.push(row(
                    M_CTX_WINRAR_EXTRACT_FILES,
                    '\u{E8DE}',
                    "Extract files...",
                    "",
                    true,
                    false,
                ));
                wr_sub.push(row(
                    M_CTX_WINRAR_EXTRACT_HERE,
                    '\u{E8DE}',
                    "Extract Here",
                    "",
                    true,
                    false,
                ));
                wr_sub.push(row(
                    M_CTX_WINRAR_EXTRACT_DIR,
                    '\u{E8DE}',
                    &format!("Extract to \"{stem}\\\""),
                    "",
                    true,
                    false,
                ));
                wr_sub.push(srow());
                wr_sub.push(row(
                    M_CTX_WINRAR_TEST,
                    '\u{E73E}',
                    "Test archived files",
                    "",
                    true,
                    false,
                ));
            } else {
                wr_sub.push(row_icon(
                    M_CTX_WINRAR_ADD,
                    '\u{F012}',
                    wr_icon,
                    "Add to archive...",
                    can_write,
                ));
                wr_sub.push(row(
                    M_CTX_WINRAR_ADD_RAR,
                    '\u{F012}',
                    &format!("Add to \"{stem}.rar\""),
                    "",
                    can_write,
                    false,
                ));
                wr_sub.push(row(
                    M_CTX_WINRAR_ADD_ZIP,
                    '\u{F012}',
                    &format!("Add to \"{stem}.zip\""),
                    "",
                    can_write,
                    false,
                ));
            }
            extras.push(row_sub_icon(
                M_CTX_WINRAR,
                '\u{F012}',
                wr_icon,
                "WinRAR",
                true,
                wr_sub,
            ));
        }
        if let Some(z7) = find_7zip() {
            let z7_icon = cached_app_icon(&z7);
            let mut z7_sub = Vec::new();
            if is_archive {
                z7_sub.push(row_icon(
                    M_CTX_7Z_OPEN,
                    '\u{F012}',
                    z7_icon,
                    "Open archive",
                    true,
                ));
                z7_sub.push(row(
                    M_CTX_7Z_EXTRACT_FILES,
                    '\u{E8DE}',
                    "Extract files...",
                    "",
                    true,
                    false,
                ));
                z7_sub.push(row(
                    M_CTX_7Z_EXTRACT_HERE,
                    '\u{E8DE}',
                    "Extract Here",
                    "",
                    true,
                    false,
                ));
                z7_sub.push(row(
                    M_CTX_7Z_EXTRACT_DIR,
                    '\u{E8DE}',
                    &format!("Extract to \"{stem}\\\""),
                    "",
                    true,
                    false,
                ));
                z7_sub.push(srow());
                z7_sub.push(row(
                    M_CTX_7Z_TEST,
                    '\u{E73E}',
                    "Test archive",
                    "",
                    true,
                    false,
                ));
            } else {
                z7_sub.push(row_icon(
                    M_CTX_7Z_ADD,
                    '\u{F012}',
                    z7_icon,
                    "Add to archive...",
                    can_write,
                ));
                z7_sub.push(row(
                    M_CTX_7Z_ADD_7Z,
                    '\u{F012}',
                    &format!("Add to \"{stem}.7z\""),
                    "",
                    can_write,
                    false,
                ));
                z7_sub.push(row(
                    M_CTX_7Z_ADD_ZIP,
                    '\u{F012}',
                    &format!("Add to \"{stem}.zip\""),
                    "",
                    can_write,
                    false,
                ));
            }
            extras.push(row_sub_icon(
                M_CTX_7ZIP, '\u{F012}', z7_icon, "7-Zip", true, z7_sub,
            ));
        }
        if !extras.is_empty() {
            items.push(srow());
            items.extend(extras);
        }
        items.push(srow());
        items.push(row(
            M_CTX_MORE_CLASSIC,
            glyph::MORE,
            "Show more options",
            "Shift+F10",
            true,
            false,
        ));

        self.ctx_menu = Some(ContextMenuState {
            x,
            y,
            items,
            quick_bar,
            paths,
            is_bg: false,
            hover: None,
            rect: crate::scene::Rect::default(),
            open_sub: None,
            sub_hover: None,
            sub_rect: crate::scene::Rect::default(),
        });
    }

    fn open_bg_ctx_menu(&mut self, x: f32, y: f32) {
        use super::paint::glyph;
        use super::{ContextMenuState, CtxEntry};
        let row = |id: u32, g: char, label: &str, sc: &'static str, enabled: bool| CtxEntry {
            id,
            glyph: g,
            icon: None,
            label: label.to_string(),
            shortcut: sc,
            enabled,
            danger: false,
            sep: false,
            sub: Vec::new(),
        };
        let row_sub = |g: char, label: &str, sub: Vec<CtxEntry>| CtxEntry {
            id: 0,
            glyph: g,
            icon: None,
            label: label.to_string(),
            shortcut: "",
            enabled: true,
            danger: false,
            sep: false,
            sub,
        };
        let srow = || CtxEntry {
            id: 0,
            glyph: ' ',
            icon: None,
            label: String::new(),
            shortcut: "",
            enabled: false,
            danger: false,
            sep: true,
            sub: Vec::new(),
        };
        let has_folder = self.tab().loc.folder().is_some();
        let shell_writable = self.tab().shell_writable();
        let can_write = has_folder || shell_writable;
        let can_paste = can_write && crate::shell::clipboard_has_any_items();
        let cur_mode = self.tab().view.mode;
        let cur_sort = self.tab().view.sort;
        let cur_asc = self.tab().view.asc;

        let view_sub: Vec<CtxEntry> = ViewMode::ALL
            .iter()
            .enumerate()
            .map(|(i, &vm)| {
                let g = if vm == cur_mode { '\u{E73E}' } else { ' ' };
                row(M_CTX_VIEW_BASE + i as u32, g, vm.label(), "", true)
            })
            .collect();

        let sort_sub = vec![
            row(
                M_CTX_SORT_NAME,
                if cur_sort == Column::Name {
                    '\u{E73E}'
                } else {
                    ' '
                },
                "Name",
                "",
                true,
            ),
            row(
                M_CTX_SORT_DATE,
                if cur_sort == Column::Modified {
                    '\u{E73E}'
                } else {
                    ' '
                },
                "Date modified",
                "",
                true,
            ),
            row(
                M_CTX_SORT_TYPE,
                if cur_sort == Column::Type {
                    '\u{E73E}'
                } else {
                    ' '
                },
                "Type",
                "",
                true,
            ),
            row(
                M_CTX_SORT_SIZE,
                if cur_sort == Column::Size {
                    '\u{E73E}'
                } else {
                    ' '
                },
                "Size",
                "",
                true,
            ),
            srow(),
            row(
                M_CTX_SORT_ASC,
                if cur_asc { '\u{E73E}' } else { ' ' },
                "Ascending",
                "",
                true,
            ),
            row(
                M_CTX_SORT_DESC,
                if !cur_asc { '\u{E73E}' } else { ' ' },
                "Descending",
                "",
                true,
            ),
        ];

        let mut new_sub = vec![row(
            M_CTX_NEW_FOLDER,
            '\u{E8F4}',
            "Folder",
            "Ctrl+Shift+N",
            can_write,
        )];
        if has_folder {
            new_sub.push(row(M_CTX_NEW_TEXT, '\u{E8A5}', "Text Document", "", true));
        }

        let items = vec![
            row_sub('\u{F0E2}', "View", view_sub),
            row_sub('\u{E8CB}', "Sort by", sort_sub),
            row(M_CTX_REFRESH, glyph::REFRESH, "Refresh", "F5", true),
            srow(),
            row(M_CTX_PASTE, glyph::PASTE, "Paste", "Ctrl+V", can_paste),
            row(M_CTX_SELECT_ALL, '\u{E8B3}', "Select all", "Ctrl+A", true),
            srow(),
            row_sub('\u{E710}', "New", new_sub),
            srow(),
            row(
                M_CTX_TERMINAL,
                '\u{E756}',
                "Open in Terminal",
                "",
                has_folder,
            ),
            row(M_CTX_SETTINGS, glyph::SETTINGS, "Settings", "Ctrl+,", true),
            srow(),
            row(
                M_CTX_PROPS,
                glyph::PROPERTIES,
                "Properties",
                "Alt+Enter",
                can_write,
            ),
            row(
                M_CTX_MORE_CLASSIC,
                glyph::MORE,
                "Show more options",
                "Shift+F10",
                has_folder,
            ),
        ];
        self.ctx_menu = Some(ContextMenuState {
            x,
            y,
            items,
            quick_bar: Vec::new(),
            paths: Vec::new(),
            is_bg: true,
            hover: None,
            rect: crate::scene::Rect::default(),
            open_sub: None,
            sub_hover: None,
            sub_rect: crate::scene::Rect::default(),
        });
    }

    fn open_trash_menu(&mut self, x: f32, y: f32, on_item: bool) {
        use super::paint::glyph;
        use super::{ContextMenuState, CtxEntry};
        let row = |id: u32, g: char, label: &str, enabled: bool, danger: bool| CtxEntry {
            id,
            glyph: g,
            icon: None,
            label: label.to_string(),
            shortcut: "",
            enabled,
            danger,
            sep: false,
            sub: Vec::new(),
        };
        let srow = || CtxEntry {
            id: 0,
            glyph: ' ',
            icon: None,
            label: String::new(),
            shortcut: "",
            enabled: false,
            danger: false,
            sep: true,
            sub: Vec::new(),
        };
        let has_items = !self.tab().entries.is_empty();
        let items = if on_item {
            vec![
                row(M_TRASH_RESTORE, glyph::REFRESH, "Restore", true, false),
                srow(),
                row(
                    M_TRASH_DELETE,
                    glyph::DELETE,
                    "Delete permanently",
                    true,
                    true,
                ),
                srow(),
                row(
                    M_TRASH_EMPTY,
                    glyph::DELETE,
                    "Empty Recycle Bin",
                    has_items,
                    true,
                ),
            ]
        } else {
            vec![
                row(
                    M_TRASH_EMPTY,
                    glyph::DELETE,
                    "Empty Recycle Bin",
                    has_items,
                    true,
                ),
                srow(),
                row(M_CTX_REFRESH, glyph::REFRESH, "Refresh", true, false),
            ]
        };
        self.ctx_menu = Some(ContextMenuState {
            x,
            y,
            items,
            quick_bar: Vec::new(),
            paths: Vec::new(),
            is_bg: !on_item,
            hover: None,
            rect: crate::scene::Rect::default(),
            open_sub: None,
            sub_hover: None,
            sub_rect: crate::scene::Rect::default(),
        });
    }

    fn run_ctx_action(&mut self, id: u32, mods: Mods) {
        let Some(menu) = self.ctx_menu.take() else {
            return;
        };
        let paths = menu.paths;
        let first_stem = paths
            .first()
            .and_then(|p| p.file_stem())
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| "Archive".into());
        let first_parent = paths
            .first()
            .and_then(|p| p.parent())
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("."));
        match id {
            M_CTX_OPEN_LOC => {
                if let Some(p) = paths.into_iter().next() {
                    if let Some(parent) = p.parent().map(Path::to_path_buf) {
                        let name = p.file_name().map(|n| n.to_string_lossy().into_owned());
                        self.navigate(Location::Folder(parent));
                        if let Some(n) = name {
                            self.tab_mut().pending_select = Some((n, false));
                        }
                    }
                }
            }
            M_CTX_OPEN => {
                if paths.len() == 1 && paths[0].is_dir() {
                    self.navigate(Location::Folder(paths[0].clone()));
                } else {
                    self.open_selection(mods);
                }
            }
            M_CTX_OPEN_TAB => {
                for p in paths {
                    self.new_tab(Location::Folder(p));
                }
            }
            M_CTX_OPEN_WIN => {
                for p in paths {
                    self.effects.push(Effect::NewWindow(Some(p)));
                }
            }
            M_CTX_OPEN_WITH => {
                if let Some(p) = paths.into_iter().next() {
                    self.effects.push(Effect::OpenWith(p));
                }
            }
            M_CTX_ADMIN => {
                if let Some(p) = paths.into_iter().next() {
                    self.effects.push(Effect::RunAsAdmin(p));
                }
            }
            M_CTX_EXTRACT_HERE | M_CTX_WINRAR_EXTRACT_HERE | M_CTX_7Z_EXTRACT_HERE => {
                if let Some(zip) = paths.into_iter().next() {
                    if let Some(dest) = zip.parent().map(Path::to_path_buf) {
                        self.effects.push(Effect::ExtractZip { zip, dest });
                    }
                }
            }
            M_CTX_EXTRACT_DIR | M_CTX_WINRAR_EXTRACT_DIR | M_CTX_7Z_EXTRACT_DIR => {
                if let Some(zip) = paths.into_iter().next() {
                    let stem = zip
                        .file_stem()
                        .map(|s| s.to_string_lossy().into_owned())
                        .unwrap_or_else(|| "Extracted".into());
                    let dest = zip.parent().unwrap_or_else(|| Path::new(".")).join(stem);
                    self.effects.push(Effect::ExtractZip { zip, dest });
                }
            }
            M_CTX_COMPRESS_ZIP | M_CTX_WINRAR_ADD_ZIP | M_CTX_7Z_ADD_ZIP => {
                if let Some(first) = paths.first() {
                    let parent = first.parent().unwrap_or_else(|| Path::new("."));
                    let base = if paths.len() == 1 {
                        first
                            .file_stem()
                            .map(|s| s.to_string_lossy().into_owned())
                            .unwrap_or_else(|| "Archive".into())
                    } else {
                        "Archive".into()
                    };
                    let mut dest = parent.join(format!("{base}.zip"));
                    let mut n = 2u32;
                    while dest.exists() {
                        dest = parent.join(format!("{base} ({n}).zip"));
                        n += 1;
                    }
                    self.effects.push(Effect::CompressZip {
                        paths,
                        dest_zip: dest,
                    });
                }
            }
            M_CTX_NOTEPAD => {
                if let Some(target) = paths.into_iter().next() {
                    self.effects.push(Effect::OpenApp {
                        app: PathBuf::from("notepad.exe"),
                        target,
                    });
                }
            }
            M_CTX_NPP => {
                if let (Some(app), Some(target)) = (find_npp(), paths.into_iter().next()) {
                    self.effects.push(Effect::OpenApp { app, target });
                }
            }
            M_CTX_VSCODE => {
                if let (Some(app), Some(target)) = (find_vscode(), paths.into_iter().next()) {
                    self.effects.push(Effect::OpenApp { app, target });
                }
            }
            M_CTX_WINRAR | M_CTX_WINRAR_OPEN => {
                if let (Some(app), Some(target)) = (find_winrar(), paths.into_iter().next()) {
                    self.effects.push(Effect::OpenApp { app, target });
                }
            }
            M_CTX_WINRAR_EXTRACT_FILES => {
                if let (Some(app), Some(target)) = (find_winrar(), paths.into_iter().next()) {
                    let dest = first_parent.join(&first_stem);
                    self.effects.push(Effect::OpenAppArgs {
                        app,
                        args: vec![
                            "x".into(),
                            target.to_string_lossy().into_owned(),
                            format!("{}\\", dest.display()),
                        ],
                    });
                }
            }
            M_CTX_WINRAR_TEST => {
                if let (Some(app), Some(target)) = (find_winrar(), paths.into_iter().next()) {
                    self.effects.push(Effect::OpenAppArgs {
                        app,
                        args: vec!["t".into(), target.to_string_lossy().into_owned()],
                    });
                }
            }
            M_CTX_WINRAR_ADD => {
                if let Some(app) = find_winrar() {
                    let mut args = vec!["a".into(), "-ad".into()];
                    for p in paths {
                        args.push(p.to_string_lossy().into_owned());
                    }
                    self.effects.push(Effect::OpenAppArgs { app, args });
                }
            }
            M_CTX_WINRAR_ADD_RAR => {
                if let Some(app) = find_winrar() {
                    let dest = first_parent.join(format!("{first_stem}.rar"));
                    let mut args = vec![
                        "a".into(),
                        "-ep1".into(),
                        dest.to_string_lossy().into_owned(),
                    ];
                    for p in paths {
                        args.push(p.to_string_lossy().into_owned());
                    }
                    self.effects.push(Effect::OpenAppArgs { app, args });
                }
            }
            M_CTX_7ZIP | M_CTX_7Z_OPEN => {
                if let (Some(app), Some(target)) = (find_7zip(), paths.into_iter().next()) {
                    self.effects.push(Effect::OpenApp { app, target });
                }
            }
            M_CTX_7Z_EXTRACT_FILES => {
                if let (Some(app), Some(target)) = (find_7zip(), paths.into_iter().next()) {
                    let g = app
                        .parent()
                        .map(|d| d.join("7zG.exe"))
                        .filter(|p| p.exists())
                        .unwrap_or(app);
                    self.effects.push(Effect::OpenAppArgs {
                        app: g,
                        args: vec!["x".into(), target.to_string_lossy().into_owned()],
                    });
                }
            }
            M_CTX_7Z_TEST => {
                if let (Some(app), Some(target)) = (find_7zip(), paths.into_iter().next()) {
                    let g = app
                        .parent()
                        .map(|d| d.join("7zG.exe"))
                        .filter(|p| p.exists())
                        .unwrap_or(app);
                    self.effects.push(Effect::OpenAppArgs {
                        app: g,
                        args: vec!["t".into(), target.to_string_lossy().into_owned()],
                    });
                }
            }
            M_CTX_7Z_ADD => {
                if let Some(app) = find_7zip() {
                    let g = app
                        .parent()
                        .map(|d| d.join("7zG.exe"))
                        .filter(|p| p.exists())
                        .unwrap_or(app);
                    let mut args = vec!["a".into(), "-ad".into()];
                    for p in paths {
                        args.push(p.to_string_lossy().into_owned());
                    }
                    self.effects.push(Effect::OpenAppArgs { app: g, args });
                }
            }
            M_CTX_7Z_ADD_7Z => {
                if let Some(app) = find_7zip() {
                    let g = app
                        .parent()
                        .map(|d| d.join("7zG.exe"))
                        .filter(|p| p.exists())
                        .unwrap_or(app);
                    let dest = first_parent.join(format!("{first_stem}.7z"));
                    let mut args = vec!["a".into(), dest.to_string_lossy().into_owned()];
                    for p in paths {
                        args.push(p.to_string_lossy().into_owned());
                    }
                    self.effects.push(Effect::OpenAppArgs { app: g, args });
                }
            }
            i if (M_CTX_VIEW_BASE..M_CTX_VIEW_BASE + 7).contains(&i) => {
                self.set_view_mode(ViewMode::ALL[(i - M_CTX_VIEW_BASE) as usize]);
            }
            M_CTX_SORT_NAME => self.set_sort(Column::Name, None),
            M_CTX_SORT_DATE => self.set_sort(Column::Modified, None),
            M_CTX_SORT_TYPE => self.set_sort(Column::Type, None),
            M_CTX_SORT_SIZE => self.set_sort(Column::Size, None),
            M_CTX_SORT_ASC => {
                let col = self.tab().view.sort;
                self.set_sort(col, Some(true));
            }
            M_CTX_SORT_DESC => {
                let col = self.tab().view.sort;
                self.set_sort(col, Some(false));
            }
            M_CTX_CUT => self.copy_selection(true),
            M_CTX_COPY => self.copy_selection(false),
            M_CTX_PASTE => self.paste(),
            M_CTX_RENAME => self.begin_rename(),
            M_CTX_DELETE => self.delete_paths(paths, mods.shift),
            M_CTX_DELETE_PERM => self.delete_paths(paths, true),
            M_CTX_COPY_PATH => {
                let text = paths
                    .iter()
                    .map(|p| format!("\"{}\"", p.display()))
                    .collect::<Vec<_>>()
                    .join("\r\n");
                crate::platform::set_clipboard_text(&text);
            }
            M_CTX_TERMINAL => {
                let dir = if menu.is_bg {
                    self.tab().loc.folder().map(Path::to_path_buf)
                } else {
                    paths.first().cloned()
                };
                if let Some(d) = dir {
                    self.effects.push(Effect::OpenTerminal(d));
                }
            }
            M_CTX_PIN => {
                let pin = !paths.iter().all(|p| self.nav.is_pinned(p));
                self.effects.push(Effect::Pin { paths, pin });
            }
            M_CTX_PROPS => {
                let target = if menu.is_bg {
                    self.tab()
                        .loc
                        .base()
                        .map(|p| vec![p.to_path_buf()])
                        .unwrap_or_default()
                } else {
                    paths
                };
                if !target.is_empty() {
                    self.effects.push(Effect::Properties(target));
                }
            }
            M_CTX_NEW_FOLDER => self.new_folder(),
            M_CTX_NEW_TEXT => self.new_text_document(),
            M_CTX_REFRESH => self.refresh(),
            M_CTX_SELECT_ALL => self.tab_mut().select_all(),
            M_CTX_SETTINGS => self.toggle_settings(),
            M_CTX_MORE_CLASSIC => {
                if menu.is_bg {
                    let folder = self.tab().loc.folder().map(Path::to_path_buf);
                    self.effects.push(Effect::BackgroundMenu {
                        folder,
                        x: menu.x,
                        y: menu.y,
                    });
                } else {
                    self.effects.push(Effect::ItemMenu {
                        paths,
                        x: menu.x,
                        y: menu.y,
                        extended: false,
                    });
                }
            }
            M_TRASH_RESTORE => {
                let sel = self.tab().selected_paths();
                if !sel.is_empty() {
                    self.effects.push(Effect::TrashRestore(sel));
                }
            }
            M_TRASH_DELETE => {
                let sel = self.tab().selected_paths();
                self.ask_delete_permanently(sel);
            }
            M_TRASH_EMPTY => self.ask_empty_trash(),
            _ => {}
        }
        self.invalidate();
    }

    pub fn begin_rename(&mut self) {
        let t = self.tab();
        let can_rename_loc = t.loc.base().is_some()
            || t.shell_writable()
            || matches!(
                t.loc,
                Location::Gallery | Location::Search { .. } | Location::Zip { .. }
            );
        if !can_rename_loc || t.selection_has_drive() {
            return;
        }
        let sel = t.selected();
        let pos = match (t.focus, sel.as_slice()) {
            (_, [one]) => *one,
            (Some(f), _) if t.is_selected(f) => f,
            _ => return,
        };
        let Some(e) = t.entry_at(pos) else {
            return;
        };
        let name = e.display_name(self.cfg.show_extensions).to_string();
        let mut f = TextField::new(&name);
        // Select the name without its extension, like Explorer.
        let stem = if !e.is_dir && self.cfg.show_extensions {
            name.rfind('.').filter(|&i| i > 0).unwrap_or(name.len())
        } else {
            name.len()
        };
        f.select(0, stem);
        self.rename = Some((pos, f));
        self.focus = Focus::Rename;
        self.ensure_visible(pos);
        self.start_caret();
    }

    pub fn commit_rename(&mut self) {
        let Some((pos, f)) = self.rename.take() else {
            return;
        };
        self.focus = Focus::Items;
        let Some(e) = self.tab().entry_at(pos).cloned() else {
            return;
        };
        let mut new = f.text.trim().trim_end_matches(['.', ' ']).to_string();
        if !self.cfg.show_extensions && !e.is_dir && !e.ext.is_empty() {
            if let Some(ext_start) = e.name.len().checked_sub(e.ext.len()) {
                if e.name.is_char_boundary(ext_start) {
                    new.push_str(&e.name[ext_start..]);
                }
            }
        }
        if new.is_empty() || new == e.name || new.contains(|c: char| r#"\/:*?"<>|"#.contains(c)) {
            return;
        }
        // Explorer-style warning when the user changes a file's extension!
        if !e.is_dir && self.cfg.show_extensions {
            let old_ext = e
                .name
                .rfind('.')
                .filter(|&i| i > 0)
                .map(|i| e.name[i..].to_lowercase())
                .unwrap_or_default();
            let new_ext = new
                .rfind('.')
                .filter(|&i| i > 0)
                .map(|i| new[i..].to_lowercase())
                .unwrap_or_default();
            if old_ext != new_ext {
                self.confirm_ext = Some((e.path.clone(), new, new_ext));
                self.invalidate();
                return;
            }
        }
        self.dispatch_rename(e.path.clone(), new, pos);
    }

    /// Explorer asks "An item named ... already exists in this location. Do you want to replace
    /// it?" before a rename would take over a sibling's name. The sibling list is already in
    /// memory, so the clash costs no extra I/O.
    /// `edit_at` is the row whose inline editor should reopen if the user says No (`usize::MAX`
    /// when this rename did not come from an open editor).
    pub fn dispatch_rename(&mut self, path: PathBuf, new: String, edit_at: usize) {
        let is_dir = self
            .tab()
            .entries
            .iter()
            .find(|x| x.path == path)
            .map(|x| x.is_dir)
            .unwrap_or(false);
        // Two folders with the same name merge instead of colliding, exactly like Explorer's
        // paste; every other pairing is a real collision that needs an answer.
        // Two folders of the same name merge instead of colliding, and a file and a folder can
        // never trade places - Explorer refuses that one outright rather than offering to replace,
        // so only a same-kind sibling turns into the "Do you want to replace it?" prompt.
        let clash = self.tab().entries.iter().any(|x| {
            x.path != path && x.name.eq_ignore_ascii_case(&new) && x.is_dir == is_dir && !is_dir
        });
        if clash && !self.rename_replace {
            self.rename_ask = Some(super::RenameAsk {
                path,
                new_name: new,
                edit_at,
            });
            self.invalidate();
            return;
        }
        let replace = self.rename_replace;
        self.rename_replace = false;
        self.tab_mut().pending_select = Some((new.clone(), false));
        if let Location::Zip { path: zip_path, .. } = self.tab().loc.clone() {
            if let Ok(rel) = path.strip_prefix(&zip_path) {
                let old_inner = rel.to_string_lossy().replace('\\', "/");
                self.effects.push(Effect::ZipRename {
                    zip: zip_path,
                    old_inner,
                    new_name: new,
                    is_dir,
                    replace,
                });
            }
            return;
        }
        if let Location::Shell(parent) = self.tab().loc.clone() {
            self.effects.push(Effect::ShellRename {
                item: path.to_string_lossy().into_owned(),
                parent,
                new_name: new,
            });
            return;
        }
        self.effects
            .push(Effect::FileOp(Op::Rename(path, new, replace)));
    }

    /// Answers Explorer's replace prompt. Yes re-dispatches the rename with replace allowed; No
    /// leaves the item's name alone and puts the inline editor back.
    pub fn answer_rename_ask(&mut self, yes: bool) {
        let Some(ask) = self.rename_ask.take() else {
            return;
        };
        if yes {
            self.rename_replace = true;
            self.dispatch_rename(ask.path, ask.new_name, usize::MAX);
            return;
        }
        if ask.edit_at != usize::MAX
            && self
                .tab()
                .entry_at(ask.edit_at)
                .is_some_and(|e| e.path == ask.path)
        {
            self.focus = Focus::Items;
            self.rename = Some((ask.edit_at, TextField::new(&ask.new_name)));
        }
        self.invalidate();
    }

    /// Explorer never destroys data without asking: route every permanent delete through the
    /// confirmation card first.
    pub fn ask_empty_trash(&mut self) {
        self.confirm_del = Some(super::ConfirmDel::Empty);
        self.invalidate();
    }

    pub fn ask_delete_permanently(&mut self, paths: Vec<PathBuf>) {
        if paths.is_empty() {
            return;
        }
        self.confirm_del = Some(super::ConfirmDel::Items(paths));
        self.invalidate();
    }

    /// Runs the delete the user just confirmed. These are the app's own bin operations, which no
    /// shell dialog would otherwise warn about.
    fn run_confirm_delete(&mut self) {
        match self.confirm_del.take() {
            Some(super::ConfirmDel::Empty) => self.effects.push(Effect::TrashEmpty),
            Some(super::ConfirmDel::Items(paths)) => self.effects.push(Effect::TrashDelete(paths)),
            None => {}
        }
    }

    /// Applies the user's choice to a pending copy/move conflict, honouring the
    /// "Do this for all conflicts" checkbox exactly like Explorer's dialog does.
    /// Answers the "file is open in another program" question. Retry sends the worker back to
    /// CopyFileExW, which asks again if the file is still held; Cancel ends the whole job.
    fn answer_locked(&mut self, action: crate::ops::LockAction) {
        let Some(locked) = self.active_locked.take() else {
            return;
        };
        let all = self.locked_apply_all;
        self.locked_apply_all = false;
        if let Some(ctrl) = crate::ops::get(locked.id) {
            ctrl.resolve_locked(action, all);
        }
        self.promote_question();
        self.invalidate();
    }

    /// Cancels one background job and dismisses anything waiting on it.
    pub fn cancel_job(&mut self, id: u64) {
        if let Some(ctrl) = crate::ops::get(id) {
            ctrl.cancel();
        }
        self.jobs.retain(|j| j.id != id);
        if self.active_conflict.as_ref().is_some_and(|c| c.id == id) {
            self.active_conflict = None;
            self.conflict_compare = false;
        }
        if self.active_locked.as_ref().is_some_and(|l| l.id == id) {
            self.active_locked = None;
            self.locked_apply_all = false;
        }
        self.locked_queue.retain(|l| l.id != id);
        self.conflict_queue.retain(|c| c.id != id);
        self.promote_question();
    }

    fn click_conflict_continue(&mut self) {
        if let Some(conf) = self.active_conflict.clone() {
            let pick = self.conflict_pick;
            self.conflict_compare = false;
            self.answer_conflict(conf.id, pick);
        }
    }

    fn click_conflict_cancel(&mut self, id: u64) {
        self.conflict_compare = false;
        self.cancel_job(id);
    }

    fn answer_conflict(&mut self, id: u64, choice: crate::ops::ConflictChoice) {
        let apply_all = self.conflict_apply_all;
        self.active_conflict = None;
        self.conflict_apply_all = false;
        if let Some(ctrl) = crate::ops::get(id) {
            ctrl.resolve_conflict(choice, apply_all);
        }
        // The next question this or another job asked goes up now.
        self.promote_question();
        self.invalidate();
    }

    pub fn delete_selection(&mut self, permanent: bool) {
        if let Location::Zip { path: zip_path, .. } = self.tab().loc.clone() {
            let targets: Vec<String> = self
                .tab()
                .selected()
                .into_iter()
                .filter_map(|pos| {
                    let e = self.tab().entry_at(pos)?;
                    let rel = e.path.strip_prefix(&zip_path).ok()?;
                    Some(rel.to_string_lossy().replace('\\', "/"))
                })
                .collect();
            if !targets.is_empty() {
                self.effects.push(Effect::ZipDelete {
                    zip: zip_path,
                    targets,
                });
            }
            return;
        }
        let paths = self.tab().selected_paths();
        if paths.is_empty() {
            return;
        }
        if self.tab().loc == Location::RecycleBin {
            // Permanently removing items from the bin is unrecoverable, so Explorer asks.
            self.ask_delete_permanently(paths);
            return;
        }
        if let Location::Shell(parent) = self.tab().loc.clone() {
            if self.tab().shell_writable() && !self.tab().selection_has_drive() {
                self.effects.push(Effect::ShellDelete { paths, parent });
            }
            return;
        }
        let can_del = self.tab().loc.base().is_some()
            || matches!(self.tab().loc, Location::Gallery | Location::Search { .. });
        if !can_del {
            return;
        }
        self.delete_paths(paths, permanent);
    }

    pub fn delete_paths(&mut self, paths: Vec<PathBuf>, permanent: bool) {
        if paths.is_empty() {
            return;
        }
        if permanent {
            // Shift+Delete: leave the prompt to IFileOperation's own nuke warning, so the user sees
            // Windows' real dialog rather than this app asking on top of it.
            self.effects.push(Effect::FileOp(Op::Delete(paths, true)));
        } else {
            // Optimistically remove deleted photos from Gallery immediately (0 ms) instead of
            // waiting for the filesystem watcher or manual F5 refresh.
            if self.tab().loc == Location::Gallery {
                self.remove_paths_from_views(&paths);
            }
            // Normal Delete: the system Recycle Bin, the same folder Explorer shows.
            self.effects.push(Effect::TrashMove(paths));
        }
    }

    pub fn copy_selection(&mut self, cut: bool) {
        if let Location::Zip { path: zip_path, .. } = self.tab().loc.clone() {
            let inners: Vec<String> = self
                .tab()
                .selected()
                .into_iter()
                .filter_map(|pos| {
                    let e = self.tab().entry_at(pos)?;
                    let rel = e.path.strip_prefix(&zip_path).ok()?;
                    Some(rel.to_string_lossy().replace('\\', "/"))
                })
                .collect();
            if inners.is_empty() {
                return;
            }
            let file_inners: Vec<String> = self
                .tab()
                .selected()
                .into_iter()
                .filter_map(|pos| {
                    let e = self.tab().entry_at(pos)?;
                    if e.is_dir {
                        return None;
                    }
                    let rel = e.path.strip_prefix(&zip_path).ok()?;
                    Some(rel.to_string_lossy().replace('\\', "/"))
                })
                .collect();
            if cut {
                self.cut_zip_pending = Some((zip_path.clone(), inners));
                self.cut = self.tab().selected_paths().into_iter().collect();
            } else {
                self.cut_zip_pending = None;
                self.cut.clear();
            }
            if !file_inners.is_empty() {
                self.effects.push(Effect::CopyZipItems {
                    zip: zip_path,
                    inners: file_inners,
                });
            }
            return;
        }
        self.cut_zip_pending = None;
        let paths = self.tab().selected_paths();
        let is_shell = matches!(self.tab().loc, Location::Shell(_));
        if is_shell {
            if paths.is_empty()
                || self.tab().selection_has_drive()
                || (cut && !self.tab().shell_writable())
            {
                return;
            }
            self.cut_shell_pending = cut;
            self.cut = if cut {
                paths.iter().cloned().collect()
            } else {
                Default::default()
            };
            self.effects.push(Effect::SetClipboard { paths, cut });
            return;
        }
        self.cut_shell_pending = false;
        let can_cut = self.tab().loc.base().is_some()
            || matches!(self.tab().loc, Location::Gallery | Location::Search { .. });
        if paths.is_empty() || (cut && !can_cut) {
            return;
        }
        self.cut = if cut {
            paths.iter().cloned().collect()
        } else {
            Default::default()
        };
        self.effects.push(Effect::SetClipboard { paths, cut });
    }

    pub fn paste(&mut self) {
        if let Location::Zip {
            path: zip_path,
            prefix,
        } = self.tab().loc.clone()
        {
            self.effects.push(Effect::ZipAddPaths {
                zip: zip_path,
                prefix,
                srcs: Vec::new(), // populated from live clipboard in window.rs
            });
            return;
        }
        if let Location::Shell(parsing) = self.tab().loc.clone() {
            if self.tab().shell_writable() {
                self.effects.push(Effect::ShellPaste(parsing));
            }
            return;
        }
        if let Some(dir) = self.tab().loc.base().map(Path::to_path_buf) {
            self.effects.push(Effect::Paste(dir));
        }
    }

    /// The host performed a paste of cut files: they're no longer "cut".
    pub fn pasted(&mut self) {
        self.cut.clear();
        self.cut_shell_pending = false;
        if let Some((zip, targets)) = self.cut_zip_pending.take() {
            self.effects.push(Effect::ZipDelete { zip, targets });
        }
    }

    pub fn properties(&mut self) {
        let mut paths = self.tab().selected_paths();
        if paths.is_empty() {
            match &self.tab().loc {
                Location::Shell(p) => paths.push(PathBuf::from(p)),
                loc => {
                    if let Some(p) = loc.base() {
                        paths.push(p.to_path_buf());
                    }
                }
            }
        }
        if !paths.is_empty() {
            self.effects.push(Effect::Properties(paths));
        }
    }

    pub fn new_folder(&mut self) {
        if let Location::Zip {
            path: zip_path,
            prefix,
        } = self.tab().loc.clone()
        {
            self.effects.push(Effect::ZipNewItem {
                zip: zip_path,
                prefix,
                is_dir: true,
            });
            return;
        }
        if let Location::Shell(parsing) = self.tab().loc.clone() {
            if self.tab().shell_writable() {
                self.effects.push(Effect::ShellNewFolder(parsing));
            }
            return;
        }
        let Some(dir) = self.tab().loc.folder().map(Path::to_path_buf) else {
            return;
        };
        match shell::new_folder(&dir) {
            Ok(name) => {
                self.tab_mut().pending_select = Some((name, true));
                self.refresh();
            }
            Err(_) => self.effects.push(Effect::Beep),
        }
    }

    fn new_text_document(&mut self) {
        if let Location::Zip {
            path: zip_path,
            prefix,
        } = self.tab().loc.clone()
        {
            self.effects.push(Effect::ZipNewItem {
                zip: zip_path,
                prefix,
                is_dir: false,
            });
            return;
        }
        let Some(dir) = self.tab().loc.folder().map(Path::to_path_buf) else {
            return;
        };
        let mut name = "New Text Document.txt".to_string();
        let mut n = 2;
        while dir.join(&name).exists() {
            name = format!("New Text Document ({n}).txt");
            n += 1;
        }
        if std::fs::write(dir.join(&name), b"").is_ok() {
            self.tab_mut().pending_select = Some((name, true));
            self.refresh();
        } else {
            self.effects.push(Effect::Beep);
        }
    }

    fn autofit_column(&mut self, i: usize, m: &dyn Measure) {
        let t = self.tab();
        let Some(&(col, _)) = t.view.cols.get(i) else {
            return;
        };
        let show_ext = self.cfg.show_extensions;
        let in_bin = t.loc == Location::RecycleBin;
        let mut w: f32 = m.text_width(col.title_in(in_bin), Font::Ui) + 30.0;
        for &idx in t.order.iter().take(5000) {
            let Some(e) = t.entries.get(idx as usize) else {
                continue;
            };
            let text = if col == Column::Name {
                e.display_name(show_ext).to_string()
            } else {
                super::paint::column_text(e, col)
            };
            let extra = if col == Column::Name { 48.0 } else { 24.0 };
            w = w.max(m.text_width(&text, Font::Ui) + extra);
        }
        if let Some(slot) = self.tab_mut().view.cols.get_mut(i) {
            slot.1 = w.min(1200.0);
            self.tab_mut().save_view();
        }
    }

    /// The window's drop target asks which folder (or file) is under a client point.
    pub fn drop_target_at(&self, x: f32, y: f32) -> Option<PathBuf> {
        match self.hit_test(x, y) {
            Hit::Item(pos) => {
                let e = self.tab().entry_at(pos)?;
                // Folders, drives, executables and archives accept drops; other files mean "here".
                if e.is_dir || matches!(e.ext.as_str(), ".exe" | ".zip" | ".lnk" | ".bat" | ".cmd")
                {
                    Some(e.path.clone())
                } else {
                    self.tab().loc.base().map(Path::to_path_buf)
                }
            }
            Hit::Items | Hit::Header(_) | Hit::HeaderArea | Hit::ScrollTrack | Hit::ScrollThumb => {
                self.tab().loc.base().map(Path::to_path_buf)
            }
            Hit::Nav(i) => self.nav.rows.get(i)?.loc.folder().map(Path::to_path_buf),
            Hit::Crumb(i) => self.geo.crumbs.get(i)?.folder().map(Path::to_path_buf),
            Hit::Tab(i) => self.tabs.get(i)?.loc.folder().map(Path::to_path_buf),
            _ => None,
        }
    }
}

/// Expands %VARIABLES% in typed paths.
fn expand_env(s: &str) -> String {
    let mut out = String::new();
    let mut rest = s;
    while let Some(i) = rest.find('%') {
        out.push_str(&rest[..i]);
        let after = &rest[i + 1..];
        match after.find('%') {
            Some(j) => {
                let name = &after[..j];
                match std::env::var(name) {
                    Ok(v) if !name.is_empty() => out.push_str(&v),
                    _ => {
                        out.push('%');
                        out.push_str(name);
                        out.push('%');
                    }
                }
                rest = &after[j + 1..];
            }
            None => {
                out.push('%');
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out
}

/// Subfolders of a breadcrumb segment (drives for This PC), sorted by name. Runs on a worker
/// thread, so it initialises COM itself for shell folders.
fn crumb_subfolders(loc: &Location, show_hidden: bool) -> Vec<(PathBuf, String)> {
    use std::sync::atomic::AtomicBool;
    match loc {
        Location::ThisPc => crate::fs::list_this_pc()
            .into_iter()
            .map(|e| (e.path, e.name))
            .collect(),
        Location::Shell(parsing) => {
            let _com = ComThread::init();
            let cancel = AtomicBool::new(false);
            let mut v: Vec<_> = crate::shell::list_shell_folder(parsing, &cancel)
                .unwrap_or_default()
                .into_iter()
                .filter(|e| e.is_dir && (!e.hidden() || show_hidden))
                .map(|e| (e.path, e.name))
                .collect();
            v.sort_by(|a, b| crate::fs::cmp_names(&a.1, &b.1));
            v.truncate(300);
            v
        }
        Location::Folder(p) => {
            let cancel = AtomicBool::new(false);
            let mut v: Vec<_> = crate::fs::list_dir(p, &cancel)
                .unwrap_or_default()
                .into_iter()
                .filter(|e| e.is_dir && (!e.hidden() || show_hidden))
                .map(|e| (e.path, e.name))
                .collect();
            v.sort_by(|a, b| crate::fs::cmp_names(&a.1, &b.1));
            v.truncate(300);
            v
        }
        _ => Vec::new(),
    }
}

/// Balances `CoInitializeEx` on the thread that created it (only when the call succeeded).
struct ComThread(bool);

impl ComThread {
    fn init() -> ComThread {
        use windows::Win32::System::Com::{CoInitializeEx, COINIT_APARTMENTTHREADED};
        ComThread(unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) }.is_ok())
    }
}

impl Drop for ComThread {
    fn drop(&mut self) {
        if self.0 {
            unsafe { windows::Win32::System::Com::CoUninitialize() };
        }
    }
}
