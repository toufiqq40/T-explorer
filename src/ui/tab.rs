//! A tab: its location and history, the listing, selection, view settings, and the background work
//! that fills it (listing, per-file icons, search, watching, thumbnails).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use windows::Win32::System::Com::{CoInitializeEx, COINIT_APARTMENTTHREADED};

use crate::fs::{self, Column, Entry, Thumb};
use crate::icons;
use crate::msg::Msg;
use crate::store::{self, ThumbDb};
use crate::thumbs;
use crate::watch::{self, Watcher};

use super::layout::{GalleryGroup, GalleryLayout, Grid};
use super::{App, Effect, Focus, ViewMode, TIMER_LOADING, TIMER_REFRESH};

#[derive(Clone, Debug, PartialEq)]
pub enum Location {
    Gallery,
    ThisPc,
    RecycleBin,
    Folder(PathBuf),
    /// Virtual shell namespace item (portable devices / MTP phones / storage volumes).
    Shell(String),
    Zip {
        path: PathBuf,
        prefix: String,
    },
    Search {
        root: PathBuf,
        query: String,
        opts: fs::SearchOpts,
    },
}

impl Location {
    pub fn folder(&self) -> Option<&Path> {
        match self {
            Location::Folder(p) => Some(p),
            _ => None,
        }
    }

    /// Folder for new items / paste (the search root for searches).
    pub fn base(&self) -> Option<&Path> {
        match self {
            Location::Folder(p) => Some(p),
            Location::Search { root, .. } if !root.as_os_str().is_empty() => Some(root),
            _ => None,
        }
    }

    pub fn parent(&self) -> Option<Location> {
        match self {
            Location::Gallery | Location::ThisPc | Location::RecycleBin => None,
            Location::Zip { path, prefix } => {
                let p = prefix.trim_end_matches('/');
                if p.is_empty() {
                    path.parent()
                        .map(|d| Location::Folder(d.to_path_buf()))
                        .or(Some(Location::ThisPc))
                } else {
                    let up = p.rfind('/').map(|i| p[..i].to_string()).unwrap_or_default();
                    Some(Location::Zip {
                        path: path.clone(),
                        prefix: up,
                    })
                }
            }
            Location::Search { root, .. } if root.as_os_str().is_empty() => Some(Location::ThisPc),
            Location::Search { root, .. } => Some(Location::Folder(root.clone())),
            Location::Shell(p) => Some(
                crate::shell::shell_parent(p)
                    .map(Location::Shell)
                    .unwrap_or(Location::ThisPc),
            ),
            Location::Folder(p) => Some(match p.parent() {
                Some(par) if !par.as_os_str().is_empty() => Location::Folder(par.to_path_buf()),
                _ => Location::ThisPc,
            }),
        }
    }

    pub fn name(&self) -> String {
        match self {
            Location::Gallery => "Gallery".into(),
            Location::ThisPc => "This PC".into(),
            Location::RecycleBin => "Recycle Bin".into(),
            Location::Zip { path, prefix } => {
                let p = prefix.trim_end_matches('/');
                if p.is_empty() {
                    folder_name(path)
                } else {
                    p.rsplit('/').next().unwrap_or(p).to_string()
                }
            }
            Location::Search { root, query, .. } => {
                format!("{} - Search Results in {}", query, folder_name(root))
            }
            Location::Shell(p) => crate::shell::shell_display_name(p),
            Location::Folder(p) => folder_name(p),
        }
    }
}

pub fn folder_name(p: &Path) -> String {
    if p.as_os_str().is_empty() {
        return "This PC".into();
    }
    match p.file_name() {
        Some(n) => n.to_string_lossy().into_owned(),
        None => {
            let s = p.to_string_lossy().into_owned();
            if s.len() <= 3 && s.ends_with('\\') {
                icons::drive_info(&s).0
            } else {
                s
            }
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct FolderView {
    pub mode: ViewMode,
    pub sort: Column,
    pub asc: bool,
    pub cols: Vec<(Column, f32)>,
}

impl FolderView {
    pub fn for_location(loc: &Location) -> FolderView {
        let cols: Vec<Column> = match loc {
            Location::Gallery => vec![Column::Name, Column::Modified, Column::Type, Column::Size],
            Location::RecycleBin => {
                vec![Column::Name, Column::Folder, Column::Modified, Column::Size]
            }
            Location::Zip { .. } => {
                vec![Column::Name, Column::Modified, Column::Type, Column::Size]
            }
            Location::ThisPc => vec![Column::Name, Column::Type, Column::Total, Column::Free],
            Location::Search { .. } => vec![
                Column::Name,
                Column::Modified,
                Column::Type,
                Column::Size,
                Column::Folder,
            ],
            Location::Folder(_) | Location::Shell(_) => {
                vec![Column::Name, Column::Modified, Column::Type, Column::Size]
            }
        };
        let (mode, sort, asc) = match loc {
            Location::ThisPc => (ViewMode::Tiles, Column::Name, true),
            Location::Gallery => (ViewMode::Large, Column::Modified, false),
            Location::RecycleBin => (ViewMode::Details, Column::Modified, false),
            _ => (ViewMode::Details, Column::Size, false), // Biggest size on top by default!
        };
        FolderView {
            mode,
            sort,
            asc,
            cols: cols.into_iter().map(|c| (c, c.default_width())).collect(),
        }
    }

    pub fn to_kv(&self) -> String {
        let cols: Vec<String> = self
            .cols
            .iter()
            .map(|(c, w)| format!("{}:{}", c.id(), w.round()))
            .collect();
        format!(
            "view={}\nsort={}\nascending={}\ncolumns={}\n",
            self.mode.id(),
            self.sort.id(),
            self.asc,
            cols.join(",")
        )
    }

    pub fn apply_kv(&mut self, s: &str) {
        let m = store::parse_kv(s);
        if let Some(v) = m.get("view").and_then(|v| ViewMode::from_id(v)) {
            self.mode = v;
        }
        if let Some(c) = m.get("sort").and_then(|v| Column::from_id(v)) {
            if self.cols.iter().any(|(k, _)| *k == c) {
                self.sort = c;
            }
        }
        if let Some(a) = m.get("ascending") {
            self.asc = a != "false";
        }
        if let Some(cols) = m.get("columns") {
            for part in cols.split(',') {
                if let Some((id, w)) = part.split_once(':') {
                    if let (Some(c), Ok(w)) = (Column::from_id(id), w.parse::<f32>()) {
                        if let Some(slot) = self.cols.iter_mut().find(|(k, _)| *k == c) {
                            slot.1 = w.clamp(40.0, 2000.0);
                        }
                    }
                }
            }
        }
    }

    pub fn details_width(&self) -> f32 {
        self.cols.iter().map(|(_, w)| w).sum::<f32>() + 16.0
    }
}

pub struct Tab {
    pub id: u64,
    pub loc: Location,
    /// Shell icon of the location (tab and address bar), -1 for searches.
    pub icon: i32,
    pub back: Vec<Location>,
    pub fwd: Vec<Location>,
    pub entries: Vec<Entry>,
    /// Visible entries (indices into `entries`) in display order.
    pub order: Vec<u32>,
    pub sel: Vec<bool>,
    /// Focused item and shift-selection anchor (positions in `order`).
    pub focus: Option<usize>,
    pub anchor: Option<usize>,
    pub scroll: f32,
    pub scroll_target: f32,
    /// Folder open/back/up transition progress (0.0 -> 1.0).
    pub transition: f32,
    /// Direction of the transition (+1.0 open/forward, -1.0 back/up).
    pub transition_dir: f32,
    pub gallery_groups: Vec<GalleryGroup>,
    /// Original parent folder paths for items in T-explorer's Recycle Bin.
    pub trash_orig: HashMap<PathBuf, String>,
    pub view: FolderView,
    pub gen: u64,
    pub loading: bool,
    pub load_started: Instant,
    pub error: Option<String>,
    pub db: Option<Arc<Mutex<ThumbDb>>>,
    cancel: Arc<AtomicBool>,
    watcher: Option<Watcher>,
    extra_watchers: Vec<Watcher>,
    /// Waiting for a debounced refresh after a change on disk.
    pub refresh_due: bool,
    /// Select (and maybe rename) this name when it shows up after a refresh.
    pub pending_select: Option<(String, bool)>,
    /// Scroll position to restore when going back/forward.
    scroll_memory: HashMap<String, f32>,
    /// Per-folder view/sort order remembered immediately across navigations.
    view_memory: HashMap<String, FolderView>,
    /// Folder settings loaded from thumbs26.db (no heuristics then).
    has_saved_view: bool,
}

impl Tab {
    pub fn new(id: u64) -> Tab {
        Tab {
            id,
            loc: Location::ThisPc,
            icon: -1,
            back: Vec::new(),
            fwd: Vec::new(),
            entries: Vec::new(),
            order: Vec::new(),
            sel: Vec::new(),
            focus: None,
            anchor: None,
            scroll: 0.0,
            scroll_target: 0.0,
            transition: 1.0,
            transition_dir: 1.0,
            gallery_groups: Vec::new(),
            trash_orig: HashMap::new(),
            view: FolderView::for_location(&Location::ThisPc),
            gen: 0,
            loading: false,
            load_started: Instant::now(),
            error: None,
            db: None,
            cancel: Arc::new(AtomicBool::new(false)),
            watcher: None,
            extra_watchers: Vec::new(),
            refresh_due: false,
            pending_select: None,
            scroll_memory: HashMap::new(),
            view_memory: HashMap::new(),
            has_saved_view: false,
        }
    }

    pub fn title(&self) -> String {
        self.loc.name()
    }

    pub fn close(self) {
        self.cancel.store(true, Ordering::Relaxed);
        if let Some(db) = self.db {
            maintain_db(db, &self.entries);
        }
    }

    pub fn selected(&self) -> Vec<usize> {
        self.order
            .iter()
            .enumerate()
            .filter(|(_, &i)| self.sel[i as usize])
            .map(|(p, _)| p)
            .collect()
    }

    pub fn selected_paths(&self) -> Vec<PathBuf> {
        self.order
            .iter()
            .filter(|&&i| self.sel[i as usize])
            .map(|&i| self.entries[i as usize].path.clone())
            .collect()
    }

    pub fn selection_count(&self) -> usize {
        self.order.iter().filter(|&&i| self.sel[i as usize]).count()
    }

    /// True when browsing inside a portable device storage volume or subfolder (not the bare
    /// device root that lists storage capacities).
    pub fn shell_writable(&self) -> bool {
        match &self.loc {
            Location::Shell(p) => {
                crate::shell::shell_parent(p).is_some()
                    && !self.entries.iter().any(|e| e.drive.is_some())
            }
            _ => false,
        }
    }

    /// True when any selected item is a drive or device storage volume.
    pub fn selection_has_drive(&self) -> bool {
        self.order
            .iter()
            .any(|&i| self.sel[i as usize] && self.entries[i as usize].drive.is_some())
    }

    pub fn entry_at(&self, pos: usize) -> Option<&Entry> {
        self.order.get(pos).map(|&i| &self.entries[i as usize])
    }

    pub fn is_selected(&self, pos: usize) -> bool {
        self.order
            .get(pos)
            .map(|&i| self.sel[i as usize])
            .unwrap_or(false)
    }

    pub fn set_selected(&mut self, pos: usize, on: bool) {
        if let Some(&i) = self.order.get(pos) {
            self.sel[i as usize] = on;
        }
    }

    pub fn clear_selection(&mut self) {
        self.sel.iter_mut().for_each(|s| *s = false);
    }

    pub fn select_only(&mut self, pos: usize) {
        self.clear_selection();
        self.set_selected(pos, true);
        self.focus = Some(pos);
        self.anchor = Some(pos);
    }

    pub fn select_range(&mut self, a: usize, b: usize, add: bool) {
        if !add {
            self.clear_selection();
        }
        for p in a.min(b)..=a.max(b) {
            self.set_selected(p, true);
        }
    }

    pub fn select_all(&mut self) {
        for &i in &self.order {
            self.sel[i as usize] = true;
        }
    }

    pub fn invert_selection(&mut self) {
        for &i in &self.order {
            self.sel[i as usize] = !self.sel[i as usize];
        }
    }

    pub fn position_of_name(&self, name: &str) -> Option<usize> {
        self.order
            .iter()
            .position(|&i| self.entries[i as usize].name.eq_ignore_ascii_case(name))
    }

    /// Rebuilds the visible order (filtering + sorting), keeping the focused item.
    pub fn rebuild_order(&mut self, show_hidden: bool, show_protected: bool, folders_on_top: bool) {
        let focused = self.focus.and_then(|p| self.order.get(p).copied());
        let anchor = self.anchor.and_then(|p| self.order.get(p).copied());
        self.order = (0..self.entries.len() as u32)
            .filter(|&i| {
                let e = &self.entries[i as usize];
                if e.name.eq_ignore_ascii_case(store::FILE_NAME)
                    || e.name.eq_ignore_ascii_case("thumbs26.db.tmp")
                {
                    return false;
                }
                if e.protected() {
                    return show_protected;
                }
                !e.hidden() || show_hidden
            })
            .collect();
        if self.loc == Location::Gallery {
            self.order.sort_by(|&ia, &ib| {
                let (a, b) = (&self.entries[ia as usize], &self.entries[ib as usize]);
                b.modified.cmp(&a.modified)
            });
            self.gallery_groups.clear();
            let mut cur_label = String::new();
            let mut cur_year = 0u16;
            let mut cur_start = 0usize;
            for (pos, &idx) in self.order.iter().enumerate() {
                let ft = self.entries[idx as usize].modified;
                let label = fs::date_group_label(ft);
                let year = fs::year_of(ft);
                if pos == 0 {
                    cur_label = label;
                    cur_year = year;
                    cur_start = 0;
                } else if label != cur_label {
                    self.gallery_groups.push(GalleryGroup {
                        label: std::mem::replace(&mut cur_label, label),
                        year: std::mem::replace(&mut cur_year, year),
                        start: cur_start,
                        count: pos - cur_start,
                    });
                    cur_start = pos;
                }
            }
            if !self.order.is_empty() {
                self.gallery_groups.push(GalleryGroup {
                    label: cur_label,
                    year: cur_year,
                    start: cur_start,
                    count: self.order.len() - cur_start,
                });
            }
        } else {
            self.gallery_groups.clear();
            fs::sort(
                &self.entries,
                &mut self.order,
                self.view.sort,
                self.view.asc,
                folders_on_top,
            );
        }
        self.focus = focused.and_then(|i| self.order.iter().position(|&o| o == i));
        self.anchor = anchor.and_then(|i| self.order.iter().position(|&o| o == i));
    }

    pub fn save_view(&mut self) {
        if !matches!(
            self.loc,
            Location::Folder(_) | Location::ThisPc | Location::RecycleBin
        ) {
            return;
        }
        self.has_saved_view = true;
        let key = Tab::scroll_key(&self.loc);
        self.view_memory.insert(key, self.view.clone());
        if let Some(db) = &self.db {
            if let Ok(mut g) = db.lock() {
                let _ = g.set_settings(&self.view.to_kv());
            }
        }
    }

    fn scroll_key(loc: &Location) -> String {
        match loc {
            Location::Gallery => "::gallery".into(),
            Location::RecycleBin => "::trash".into(),
            Location::Zip { path, prefix } => format!("zip:{}#{prefix}", path.display()),
            Location::Shell(p) => format!("shell:{p}"),
            Location::Folder(p) => crate::platform::folder_key(p),
            Location::ThisPc => "::thispc".into(),
            Location::Search { root, query, opts } => {
                format!("{}?{}?{:?}", root.display(), query, opts)
            }
        }
    }
}

/// Prunes thumbnails of deleted files and compacts the db, off the UI thread.
fn maintain_db(db: Arc<Mutex<ThumbDb>>, entries: &[Entry]) {
    if entries.is_empty() {
        return;
    }
    let names: std::collections::HashSet<String> =
        entries.iter().map(|e| e.name.to_lowercase()).collect();
    std::thread::spawn(move || {
        let mut db = db.lock().unwrap_or_else(|e| e.into_inner());
        db.prune(&|n| names.contains(n));
        let _ = db.compact_if_needed();
    });
}

fn this_pc_key() -> PathBuf {
    PathBuf::from("::ThisPC")
}

/// Bounded in-memory folder-size cache (key = lowercase folder path, value = (mtime, bytes, exact_disk_at)).
/// `exact_disk_at` records when a size came straight from our own Copy/Move/Extract engine or a
/// manual disk scan so stale Everything USN lag can never overwrite the real size.
type FolderSizeEntry = (u64, u64, Option<Instant>);

fn folder_size_cache() -> &'static Mutex<HashMap<String, FolderSizeEntry>> {
    static C: std::sync::OnceLock<Mutex<HashMap<String, FolderSizeEntry>>> =
        std::sync::OnceLock::new();
    C.get_or_init(Default::default)
}

fn file_mtime_u64(path: &Path) -> u64 {
    use std::os::windows::fs::MetadataExt;
    std::fs::metadata(path)
        .map(|m| m.last_write_time())
        .unwrap_or(0)
}

fn cached_folder_size(path: &Path, mtime: u64) -> Option<u64> {
    let key = crate::platform::folder_key(path);
    let g = folder_size_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    g.get(&key).and_then(|&(mt, sz, verified)| {
        // Fresh post-copy/extract exact disk measurements stay trusted even if NTFS didn't bump
        // parent mtime for nested subdirectory writes.
        if verified.is_some_and(|t| t.elapsed().as_secs() < 60) {
            return Some(sz);
        }
        (mt == mtime).then_some(sz)
    })
}

fn store_folder_size(path: &Path, mtime: u64, size: u64) {
    // Never poison the cache with 0 bytes while a copy/move/extract job is still writing files!
    if size == 0 && crate::ops::has_active_jobs() {
        return;
    }
    let key = crate::platform::folder_key(path);
    let mut g = folder_size_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if g.len() > 4096 {
        g.clear();
    }
    // Don't overwrite a very fresh verified disk measurement with a stale Everything query.
    if let Some(&(_, _, Some(t))) = g.get(&key) {
        if t.elapsed().as_secs() < 15 && size == 0 {
            return;
        }
    }
    g.insert(key, (mtime, size, None));
}

fn store_verified_folder_size(path: &Path, size: u64) {
    let mtime = file_mtime_u64(path);
    let key = crate::platform::folder_key(path);
    let mut g = folder_size_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if g.len() > 4096 {
        g.clear();
    }
    g.insert(key, (mtime, size, Some(Instant::now())));
}

/// Invalidates cached folder sizes for `folders`, their parents, and any cached children
/// so newly copied/moved/extracted folders always compute their real byte counts immediately.
fn invalidate_folder_sizes(folders: &[PathBuf]) {
    if folders.is_empty() {
        return;
    }
    let prefixes: Vec<String> = folders
        .iter()
        .map(|f| crate::platform::folder_key(f))
        .collect();
    let parents: Vec<String> = folders
        .iter()
        .filter_map(|f| f.parent().map(crate::platform::folder_key))
        .collect();
    let mut g = folder_size_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    g.retain(|k, _| {
        !parents.iter().any(|p| k == p)
            && !prefixes
                .iter()
                .any(|p| k == p || k.starts_with(&format!("{p}\\")))
    });
}

/// Invalidates cached sizes of direct children inside `dir` (used on manual Refresh / F5).
fn invalidate_children_of(dir: &Path) {
    let prefix = format!("{}\\", crate::platform::folder_key(dir));
    let mut g = folder_size_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    g.retain(|k, _| !k.starts_with(&prefix));
}

/// Effective "folders on top" rule: defaults ON everywhere EXCEPT the user's Downloads folder,
/// where the Settings toggle deliberately has no effect so mixed downloads stay sorted cleanly.
pub fn effective_folders_on_top(loc: &Location, cfg_val: bool) -> bool {
    if let Location::Folder(p) = loc {
        if let Some(dl) =
            crate::platform::known_folder(&windows::Win32::UI::Shell::FOLDERID_Downloads)
        {
            if crate::platform::folder_key(p) == crate::platform::folder_key(&dl) {
                return false;
            }
        }
    }
    cfg_val
}

impl App {
    /// Optimistically removes deleted paths from any open Gallery/Folder/Search tab so deleted
    /// photos disappear instantaneously (0 ms) without waiting for a manual refresh.
    pub fn remove_paths_from_views(&mut self, paths: &[PathBuf]) {
        if paths.is_empty() {
            return;
        }
        let keys: std::collections::HashSet<String> = paths
            .iter()
            .map(|p| crate::platform::folder_key(p))
            .collect();
        let (sh, sp, cfg_ft) = (
            self.cfg.show_hidden,
            self.cfg.show_protected,
            self.cfg.folders_on_top,
        );
        for t in &mut self.tabs {
            let mut removed = false;
            let mut new_entries = Vec::with_capacity(t.entries.len());
            let mut new_sel = Vec::with_capacity(t.sel.len());
            for (i, e) in t.entries.drain(..).enumerate() {
                if keys.contains(&crate::platform::folder_key(&e.path)) {
                    removed = true;
                } else {
                    new_entries.push(e);
                    new_sel.push(t.sel.get(i).copied().unwrap_or(false));
                }
            }
            t.entries = new_entries;
            t.sel = new_sel;
            if removed {
                let ft = effective_folders_on_top(&t.loc, cfg_ft);
                t.focus = None;
                t.anchor = None;
                t.rebuild_order(sh, sp, ft);
            }
        }
        self.clamp_scroll();
        self.request_thumbnails();
        self.invalidate();
    }

    /// Starts showing `loc` in tab `ti`. `refresh` keeps selection/scroll and merges results.
    pub fn load(&mut self, ti: usize, loc: Location, refresh: bool) {
        let notifier = self.notifier.clone();
        let thumbs_loc = self.cfg.thumbs;
        let tab = &mut self.tabs[ti];
        tab.cancel.store(true, Ordering::Relaxed);
        tab.cancel = Arc::new(AtomicBool::new(false));
        tab.gen += 1;
        tab.refresh_due = false;
        if !refresh {
            // Save the settled target scroll (not a mid-glide position!) so Back/Up never drift.
            let key = Tab::scroll_key(&tab.loc);
            tab.scroll_memory.insert(key, tab.scroll_target);
            if let Some(db) = tab.db.take() {
                maintain_db(db, &tab.entries);
            }
            tab.watcher = None;
            tab.extra_watchers.clear();
            tab.entries.clear();
            tab.order.clear();
            tab.sel.clear();
            tab.focus = None;
            tab.anchor = None;
            tab.scroll = 0.0;
            tab.scroll_target = 0.0;
            tab.gallery_groups.clear();
            tab.trash_orig.clear();
            tab.error = None;
            tab.has_saved_view = false;
            let keep_mode = matches!(loc, Location::Search { .. })
                .then(|| tab.view.mode)
                .filter(|_| tab.loc.base().is_some());
            let new_key = Tab::scroll_key(&loc);
            if let Some(saved) = tab.view_memory.get(&new_key).cloned() {
                tab.view = saved;
                tab.has_saved_view = true;
            } else {
                tab.view = FolderView::for_location(&loc);
            }
            if let Some(m) = keep_mode {
                tab.view.mode = m;
            }
        }
        if !refresh {
            tab.icon = match &loc {
                Location::Gallery | Location::RecycleBin => -1,
                Location::Zip { path, .. } => icons::any_icon(path),
                Location::ThisPc => super::nav::this_pc_icon(),
                Location::Shell(p) => crate::shell::shell_icon(p),
                Location::Folder(p) if p.to_string_lossy().starts_with(r"\\") => {
                    icons::folder_icon()
                }
                Location::Folder(p) => icons::any_icon(p),
                Location::Search { .. } => -1,
            };
        }
        tab.loc = loc.clone();
        tab.loading = true;
        tab.load_started = Instant::now();
        let (id, gen, cancel) = (tab.id, tab.gen, tab.cancel.clone());
        let open_db = !refresh || tab.db.is_none();
        match loc {
            Location::RecycleBin => {
                std::thread::spawn(move || {
                    // `list_recycle_bin` initializes COM for this thread itself; the apartment must
                    // not be assumed, or the shell folder resolves to nothing and the bin looks
                    // empty even though Windows' bin is full.
                    let (entries, error) = match crate::trash::list_trash_entries() {
                        Ok(e) => (e, None),
                        Err(err) => (Vec::new(), Some(err)),
                    };
                    if cancel.load(Ordering::Relaxed) {
                        return;
                    }
                    notifier.send(Msg::Listed {
                        tab: id,
                        gen,
                        entries,
                        error,
                        db: None,
                    });
                });
            }
            Location::Shell(parsing) => {
                std::thread::spawn(move || {
                    unsafe {
                        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
                    }
                    let (entries, error) = match crate::shell::list_shell_folder(&parsing, &cancel)
                    {
                        Ok(e) => (e, None),
                        Err(e) => (Vec::new(), Some(e)),
                    };
                    if cancel.load(Ordering::Relaxed) {
                        return;
                    }
                    notifier.send(Msg::Listed {
                        tab: id,
                        gen,
                        entries,
                        error,
                        db: None,
                    });
                });
            }
            Location::Zip { path, prefix } => {
                std::thread::spawn(move || {
                    let (entries, error) = match crate::zip_fast::list_zip_dir(&path, &prefix) {
                        Ok(e) => (e, None),
                        Err(e) => (Vec::new(), Some(e)),
                    };
                    if cancel.load(Ordering::Relaxed) {
                        return;
                    }
                    notifier.send(Msg::Listed {
                        tab: id,
                        gen,
                        entries,
                        error,
                        db: None,
                    });
                });
            }
            Location::Gallery => {
                // Watch Pictures, Screenshots, and Videos live so new screenshots pop in instantly!
                if !refresh || tab.extra_watchers.is_empty() {
                    tab.extra_watchers.clear();
                    for id_guid in [
                        &windows::Win32::UI::Shell::FOLDERID_Pictures,
                        &windows::Win32::UI::Shell::FOLDERID_Videos,
                    ] {
                        if let Some(dir) = crate::platform::known_folder(id_guid) {
                            if let Some(w) = watch::watch(&dir, id, gen, notifier.clone()) {
                                tab.extra_watchers.push(w);
                            }
                            let shots = dir.join("Screenshots");
                            if shots.is_dir() {
                                if let Some(w) = watch::watch(&shots, id, gen, notifier.clone()) {
                                    tab.extra_watchers.push(w);
                                }
                            }
                        }
                    }
                }
                std::thread::spawn(move || {
                    unsafe {
                        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
                    }
                    let entries = crate::everything_ipc::query_gallery_media(50_000)
                        .unwrap_or_else(|| fs::scan_gallery_folders(&cancel));
                    if cancel.load(Ordering::Relaxed) {
                        return;
                    }
                    notifier.send(Msg::Listed {
                        tab: id,
                        gen,
                        entries,
                        error: None,
                        db: None,
                    });
                });
            }
            Location::Search { root, query, opts } => {
                std::thread::spawn(move || {
                    unsafe {
                        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
                    }
                    let filter = opts.compile(&root);
                    let mut emit = |mut entries: Vec<Entry>| {
                        entries.retain(|e| filter.accepts(e));
                        if entries.is_empty() {
                            return;
                        }
                        notifier.send(Msg::Found {
                            tab: id,
                            gen,
                            entries,
                            done: false,
                        })
                    };
                    // 1. Try direct Everything IPC first for instant MFT-speed search results.
                    let root_opt = (!root.as_os_str().is_empty()).then_some(root.as_path());
                    let used_everything = if let Some(found) = crate::everything_ipc::query_search(
                        root_opt,
                        &query,
                        opts.subfolders,
                        50_000,
                    ) {
                        emit(found);
                        true
                    } else {
                        false
                    };
                    // 2. Fall back to built-in drive index or recursive filesystem walk.
                    if !used_everything {
                        let indexed = opts.subfolders
                            && crate::index::search(&root, &query, &cancel, &mut emit);
                        if !indexed {
                            fs::search(&root, &query, opts.subfolders, &cancel, &mut emit);
                        }
                    }
                    notifier.send(Msg::Found {
                        tab: id,
                        gen,
                        entries: Vec::new(),
                        done: true,
                    });
                });
            }
            other => {
                if !refresh {
                    if let Location::Folder(p) = &other {
                        tab.watcher = watch::watch(p, id, gen, notifier.clone());
                    }
                }
                std::thread::spawn(move || {
                    unsafe {
                        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
                    }
                    let (mut result, db_path) = match &other {
                        Location::ThisPc => (Ok(fs::list_this_pc()), this_pc_key()),
                        Location::Folder(p) => (fs::list_dir(p, &cancel), p.clone()),
                        // Gallery / RecycleBin / Shell / Zip / Search are listed by the arms above,
                        // so this only catches a variant added in the future. Listing This PC keeps
                        // the tab alive: a panic here would abort the whole process (`panic =
                        // "abort"` in the release profile) and the `Listed` message would never
                        // arrive, leaving the tab spinning forever.
                        _ => (Ok(fs::list_this_pc()), this_pc_key()),
                    };
                    // Fast path: populate known folder sizes BEFORE Listed from:
                    // 1) our bounded in-memory folder-size cache (0 ms, keyed by path + mtime)
                    // 2) Everything IPC if running (only counts as used if folders actually had sizes!)
                    let mut used_everything_sizes = false;
                    if let (Location::Folder(p), Ok(ref mut entries)) = (&other, &mut result) {
                        for e in entries.iter_mut() {
                            if e.is_dir && e.drive.is_none() {
                                if let Some(sz) = cached_folder_size(&e.path, e.modified) {
                                    e.size = sz;
                                    e.size_known = true;
                                }
                            }
                        }
                        let missing_dirs = entries.iter().any(|e| {
                            e.is_dir
                                && !e.size_known
                                && e.drive.is_none()
                                && (e.attrs & 0x0400 == 0)
                        });
                        if missing_dirs && crate::everything_ipc::is_running() {
                            if let Some(sizes) = crate::everything_ipc::query_folder_sizes(p) {
                                let mut got_any_dir = false;
                                for e in entries.iter_mut() {
                                    if e.is_dir && !e.size_known {
                                        if let Some(&sz) = sizes.get(&e.name.to_lowercase()) {
                                            e.size = sz;
                                            e.size_known = true;
                                            store_folder_size(&e.path, e.modified, sz);
                                            got_any_dir = true;
                                        }
                                    }
                                }
                                used_everything_sizes = got_any_dir;
                            }
                        }
                    }
                    let db = open_db.then(|| thumbs::open_db(&db_path, thumbs_loc));
                    let (entries, error) = match result {
                        Ok(e) => (e, None),
                        Err(e) => (Vec::new(), Some(e)),
                    };
                    let own: Vec<(u32, PathBuf, bool)> = entries
                        .iter()
                        .enumerate()
                        .filter(|(_, e)| icons::needs_own_icon(&e.ext, e.is_dir, e.attrs))
                        .map(|(i, e)| (i as u32, e.path.clone(), e.is_dir))
                        .collect();
                    let exes_for_admin: Vec<(u32, PathBuf)> = entries
                        .iter()
                        .enumerate()
                        .filter(|(_, e)| !e.is_dir && e.ext == ".exe")
                        .map(|(i, e)| (i as u32, e.path.clone()))
                        .collect();
                    let dirs_for_fallback: Vec<(u32, PathBuf, u64)> =
                        if !used_everything_sizes && matches!(other, Location::Folder(_)) {
                            entries
                                .iter()
                                .enumerate()
                                .filter(|(_, e)| {
                                    e.is_dir
                                        && !e.size_known
                                        && e.drive.is_none()
                                        && (e.attrs & 0x0400 == 0)
                                })
                                .map(|(i, e)| (i as u32, e.path.clone(), e.modified))
                                .collect()
                        } else {
                            Vec::new()
                        };
                    if cancel.load(Ordering::Relaxed) {
                        return;
                    }
                    notifier.send(Msg::Listed {
                        tab: id,
                        gen,
                        entries,
                        error,
                        db,
                    });
                    // Per-file icons in small batches so the first ones appear quickly.
                    for chunk in own.chunks(64) {
                        if cancel.load(Ordering::Relaxed) {
                            return;
                        }
                        let icons: Vec<(u32, i32)> = chunk
                            .iter()
                            .map(|(i, p, d)| (*i, icons::path_icon(p, *d)))
                            .filter(|(_, ic)| *ic >= 0)
                            .collect();
                        notifier.send(Msg::Icons {
                            tab: id,
                            gen,
                            icons,
                        });
                    }
                    // Resolve UAC elevation manifest badges for .exe files off the UI thread.
                    if !exes_for_admin.is_empty() {
                        let mut flags = Vec::new();
                        for (idx, path) in exes_for_admin {
                            if cancel.load(Ordering::Relaxed) {
                                return;
                            }
                            if icons::exe_requires_admin(&path) {
                                flags.push(idx);
                            }
                        }
                        if !flags.is_empty() {
                            notifier.send(Msg::AdminFlags {
                                tab: id,
                                gen,
                                flags,
                            });
                        }
                    }
                    // Graceful parallel fallback: calculate folder sizes across CPU cores and emit ONCE
                    // (no repeated mid-browse jumps/re-sorts!).
                    if !dirs_for_fallback.is_empty() {
                        let workers = std::thread::available_parallelism()
                            .map(|n| n.get().clamp(2, 6))
                            .unwrap_or(4)
                            .min(dirs_for_fallback.len());
                        let queue = Arc::new(Mutex::new(dirs_for_fallback));
                        let results = Arc::new(Mutex::new(Vec::new()));
                        std::thread::scope(|scope| {
                            for _ in 0..workers {
                                let q = queue.clone();
                                let res = results.clone();
                                let cancel = &cancel;
                                scope.spawn(move || loop {
                                    if cancel.load(Ordering::Relaxed) {
                                        return;
                                    }
                                    let job = q.lock().unwrap_or_else(|e| e.into_inner()).pop();
                                    let Some((idx, path, mtime)) = job else { break };
                                    let sz = fs::calc_folder_size(&path, cancel);
                                    if cancel.load(Ordering::Relaxed) {
                                        return;
                                    }
                                    store_folder_size(&path, mtime, sz);
                                    res.lock()
                                        .unwrap_or_else(|e| e.into_inner())
                                        .push((idx, sz));
                                });
                            }
                        });
                        let sizes =
                            std::mem::take(&mut *results.lock().unwrap_or_else(|e| e.into_inner()));
                        if !sizes.is_empty() && !cancel.load(Ordering::Relaxed) {
                            notifier.send(Msg::FolderSizes {
                                tab: id,
                                gen,
                                sizes,
                            });
                        }
                    }
                });
            }
        }
        self.effects.push(Effect::Timer {
            id: TIMER_LOADING,
            ms: 250,
        });
        if ti == self.active {
            self.sync_title();
        }
        self.invalidate();
    }

    pub fn navigate(&mut self, loc: Location) {
        let cur = self.tab().loc.clone();
        if cur == loc {
            self.refresh();
            return;
        }
        self.end_editing();
        let t = self.tab_mut();
        // Typing a search refines the current search instead of stacking history entries.
        let replace = matches!(
            (&cur, &loc),
            (Location::Search { .. }, Location::Search { .. })
        );
        if !replace {
            t.back.push(cur);
            t.transition = 0.0;
            t.transition_dir = 1.0;
        }
        t.fwd.clear();
        let ti = self.active;
        self.load(ti, loc, false);
        if self.focus == Focus::Address {
            self.focus = Focus::Items;
        }
    }

    pub fn go_back(&mut self) {
        let ti = self.active;
        let t = &mut self.tabs[ti];
        if let Some(loc) = t.back.pop() {
            let cur = t.loc.clone();
            t.fwd.push(cur);
            t.transition = 0.0;
            t.transition_dir = -1.0;
            self.end_editing();
            self.load(ti, loc, false);
            self.restore_scroll(ti);
        }
    }

    pub fn go_forward(&mut self) {
        let ti = self.active;
        let t = &mut self.tabs[ti];
        if let Some(loc) = t.fwd.pop() {
            let cur = t.loc.clone();
            t.back.push(cur);
            t.transition = 0.0;
            t.transition_dir = 1.0;
            self.end_editing();
            self.load(ti, loc, false);
            self.restore_scroll(ti);
        }
    }

    fn restore_scroll(&mut self, ti: usize) {
        let t = &mut self.tabs[ti];
        let key = Tab::scroll_key(&t.loc);
        if let Some(s) = t.scroll_memory.get(&key) {
            t.scroll = *s;
            t.scroll_target = *s;
        }
    }

    pub fn go_up(&mut self) {
        let cur = self.tab().loc.clone();
        if let Some(parent) = cur.parent() {
            let pkey = Tab::scroll_key(&parent);
            let had_saved = self.tab().scroll_memory.contains_key(&pkey);
            self.navigate(parent);
            self.tab_mut().transition = 0.0;
            self.tab_mut().transition_dir = -1.0;
            // Select the folder/device we came from, like Explorer — without clobbering a saved scroll offset.
            if !had_saved {
                match &cur {
                    Location::Folder(p) => {
                        if let Some(n) = p.file_name() {
                            self.tab_mut().pending_select =
                                Some((n.to_string_lossy().into_owned(), false));
                        }
                    }
                    Location::Shell(p) => {
                        let n = crate::shell::shell_display_name(p);
                        if !n.is_empty() {
                            self.tab_mut().pending_select = Some((n, false));
                        }
                    }
                    _ => {}
                }
            }
        }
    }

    pub fn refresh(&mut self) {
        let ti = self.active;
        let loc = self.tabs[ti].loc.clone();
        if let Location::Folder(ref p) = loc {
            invalidate_children_of(p);
            for e in &mut self.tabs[ti].entries {
                if e.is_dir {
                    e.size = 0;
                    e.size_known = false;
                }
            }
        }
        self.load(ti, loc, true);
    }

    /// Handles everything workers sent. Returns true if anything changed.
    pub fn drain(&mut self) -> bool {
        self.notifier.begin_drain();
        let mut changed = false;
        let mut thumbs_done = false;
        while let Ok(m) = self.rx.try_recv() {
            changed = true;
            match m {
                Msg::Listed {
                    tab,
                    gen,
                    entries,
                    error,
                    db,
                } => self.on_listed(tab, gen, entries, error, db),
                Msg::Found {
                    tab,
                    gen,
                    entries,
                    done,
                } => self.on_found(tab, gen, entries, done),
                Msg::Icons { tab, gen, icons } => {
                    if let Some(t) = self.tabs.iter_mut().find(|t| t.id == tab && t.gen == gen) {
                        for (i, ic) in icons {
                            if let Some(e) = t.entries.get_mut(i as usize) {
                                e.icon = ic;
                            }
                        }
                    }
                }
                Msg::AdminFlags { tab, gen, flags } => {
                    if let Some(t) = self.tabs.iter_mut().find(|t| t.id == tab && t.gen == gen) {
                        for i in flags {
                            if let Some(e) = t.entries.get_mut(i as usize) {
                                e.is_admin = true;
                            }
                        }
                    }
                }
                Msg::LightboxImage { gen, bmp, dims } => {
                    if self.lightbox.gen == gen {
                        self.lightbox.loading = false;
                        self.lightbox.dims = dims;
                        if let Some(b) = bmp {
                            let key = crate::scene::ImageKey::Lightbox(thumbs::next_image_id());
                            self.images.put(key, b);
                            self.lightbox.image = Some(key);
                        }
                    }
                }
                Msg::FolderSizes { tab, gen, sizes } => {
                    if let Some(t) = self.tabs.iter_mut().find(|t| t.id == tab && t.gen == gen) {
                        for (i, sz) in sizes {
                            if let Some(e) = t.entries.get_mut(i as usize) {
                                e.size = sz;
                                e.size_known = true;
                            }
                        }
                        // NEVER auto-reposition/re-sort rows while the user is viewing a folder!
                        // Cached sizes apply instantly on the next open or when clicking a sort header.
                    }
                }
                Msg::Thumb {
                    tab,
                    gen,
                    idx,
                    key,
                    px,
                } => {
                    thumbs_done = true;
                    let aspect = key
                        .and_then(|k| self.images.get(&k))
                        .map(|b| (b.w as f32 / b.h.max(1) as f32).clamp(0.55, 3.0));
                    let mut stale = None;
                    if let Some(t) = self.tabs.iter_mut().find(|t| t.id == tab && t.gen == gen) {
                        if let Some(e) = t.entries.get_mut(idx as usize) {
                            if let Thumb::Ready(old, _) = e.thumb {
                                stale = Some(old);
                            }
                            if let Some(ar) = aspect {
                                e.aspect = ar;
                            }
                            e.thumb = match key {
                                Some(crate::scene::ImageKey::Thumb(id)) => Thumb::Ready(id, px),
                                _ => Thumb::None,
                            };
                        }
                    } else if let Some(crate::scene::ImageKey::Thumb(id)) = key {
                        stale = Some(id);
                    }
                    if let Some(old) = stale {
                        self.images.remove(&crate::scene::ImageKey::Thumb(old));
                    }
                }
                Msg::Changed { tab, gen } => {
                    if let Some(t) = self.tabs.iter_mut().find(|t| t.id == tab && t.gen == gen) {
                        if !t.refresh_due {
                            t.refresh_due = true;
                            self.effects.push(Effect::Timer {
                                id: TIMER_REFRESH,
                                ms: 200,
                            });
                        }
                    }
                }
                Msg::Preview { gen, content } => self.on_preview(gen, content),
                Msg::QuickAccess(items) => {
                    self.nav.set_quick_access(items);
                }
                Msg::CrumbMenu { dirs, cur, x, y } => self.on_crumb_menu(dirs, cur, x, y),
                Msg::TrashChanged => {
                    for ti in 0..self.tabs.len() {
                        if matches!(self.tabs[ti].loc, Location::RecycleBin | Location::Gallery) {
                            let loc = self.tabs[ti].loc.clone();
                            self.load(ti, loc, true);
                        }
                    }
                }
                Msg::ClipboardScreenshot(p) => {
                    self.pending_clip_shots.push(p);
                }
                Msg::ZipItemCreated { zip, name } => {
                    let zk = crate::platform::folder_key(&zip);
                    for ti in 0..self.tabs.len() {
                        let matches = match &self.tabs[ti].loc {
                            Location::Zip { path, .. } => crate::platform::folder_key(path) == zk,
                            _ => false,
                        };
                        if matches {
                            self.tabs[ti].pending_select = Some((name.clone(), true));
                            let loc = self.tabs[ti].loc.clone();
                            self.load(ti, loc, true);
                        }
                    }
                }
                Msg::ZipChanged(zip_path) => {
                    let zk = crate::platform::folder_key(&zip_path);
                    for ti in 0..self.tabs.len() {
                        let matches = match &self.tabs[ti].loc {
                            Location::Zip { path, .. } => crate::platform::folder_key(path) == zk,
                            _ => false,
                        };
                        if matches {
                            let loc = self.tabs[ti].loc.clone();
                            self.load(ti, loc, true);
                        }
                    }
                }
                Msg::ZipError { zip, error } => {
                    // The archive was not modified, so no reload is needed; keep the current
                    // listing and surface why the operation had no effect.
                    let zk = crate::platform::folder_key(&zip);
                    for ti in 0..self.tabs.len() {
                        let matches = match &self.tabs[ti].loc {
                            Location::Zip { path, .. } => crate::platform::folder_key(path) == zk,
                            _ => false,
                        };
                        if matches {
                            self.tabs[ti].error = Some(error.clone());
                        }
                    }
                }
                Msg::ShellChanged(parsing) => {
                    self.nav.refresh_drives();
                    for ti in 0..self.tabs.len() {
                        let matches = match &self.tabs[ti].loc {
                            Location::Shell(p) => p == &parsing,
                            Location::ThisPc => true,
                            _ => false,
                        };
                        if matches {
                            let loc = self.tabs[ti].loc.clone();
                            self.load(ti, loc, true);
                        }
                    }
                }
                Msg::JobProgress(p) => {
                    if let Some(slot) = self.jobs.iter_mut().find(|j| j.id == p.id) {
                        *slot = p;
                    } else {
                        self.jobs.push(p);
                    }
                }
                Msg::JobLocked(l) => {
                    if self.active_locked.is_some()
                        || self.active_conflict.is_some()
                        || !self.locked_queue.is_empty()
                        || !self.conflict_queue.is_empty()
                    {
                        // Keep the order the workers asked in; each unanswered question is a
                        // thread waiting on it.
                        self.locked_queue.push_back(l);
                    } else {
                        self.active_locked = Some(l);
                    }
                }
                Msg::JobConflict(c) => {
                    // A conflict for the next file keeps the compare view open; a different job
                    // starts from the plain Replace-or-Skip card again.
                    if self.active_conflict.is_some()
                        || self.active_locked.is_some()
                        || !self.conflict_queue.is_empty()
                    {
                        self.conflict_queue.push_back(c);
                    } else {
                        if !self.active_conflict.as_ref().is_some_and(|p| p.id == c.id) {
                            self.conflict_compare = false;
                            self.conflict_pick = crate::ops::ConflictChoice::Replace;
                        }
                        self.active_conflict = Some(c);
                        self.conflict_apply_all = false;
                    }
                }
                Msg::JobDone {
                    id,
                    folders,
                    computed_sizes,
                } => {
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
                    invalidate_folder_sizes(&folders);
                    for (p, sz) in &computed_sizes {
                        store_verified_folder_size(p, *sz);
                    }
                    let keys: Vec<String> = folders
                        .iter()
                        .map(|f| crate::platform::folder_key(f))
                        .collect();
                    let verified_map: HashMap<String, u64> = computed_sizes
                        .iter()
                        .map(|(p, sz)| (crate::platform::folder_key(p), *sz))
                        .collect();
                    for t in &mut self.tabs {
                        if let Location::Folder(p) = &t.loc {
                            if keys.contains(&crate::platform::folder_key(p)) {
                                for e in &mut t.entries {
                                    if e.is_dir {
                                        if let Some(&sz) =
                                            verified_map.get(&crate::platform::folder_key(&e.path))
                                        {
                                            e.size = sz;
                                            e.size_known = true;
                                        } else {
                                            e.size = 0;
                                            e.size_known = false;
                                        }
                                    }
                                }
                                if !t.refresh_due {
                                    t.refresh_due = true;
                                    self.effects.push(Effect::Timer {
                                        id: TIMER_REFRESH,
                                        ms: 25,
                                    });
                                }
                            }
                        }
                    }
                }
                Msg::OpError { folders, error } => {
                    // Nothing changed on disk, so only the folders involved get an explanation.
                    let keys: Vec<String> = folders
                        .iter()
                        .map(|f| crate::platform::folder_key(f))
                        .collect();
                    for t in &mut self.tabs {
                        if matches!(&t.loc, Location::Folder(p)
                            if keys.contains(&crate::platform::folder_key(p)))
                        {
                            t.error = Some(error.clone());
                        }
                    }
                }
                Msg::OpDone { folders } => {
                    invalidate_folder_sizes(&folders);
                    let keys: Vec<String> = folders
                        .iter()
                        .map(|f| crate::platform::folder_key(f))
                        .collect();
                    for t in &mut self.tabs {
                        let should_refresh = match &t.loc {
                            Location::Folder(p) => keys.contains(&crate::platform::folder_key(p)),
                            Location::Gallery | Location::Search { .. } => true,
                            _ => false,
                        };
                        if should_refresh && !t.refresh_due {
                            t.refresh_due = true;
                            self.effects.push(Effect::Timer {
                                id: TIMER_REFRESH,
                                ms: 50,
                            });
                        }
                    }
                }
            }
        }
        if thumbs_done && self.pool.pending() == 0 {
            // Next batch beyond the visible range.
            self.request_thumbnails();
        }
        if changed {
            self.invalidate();
        }
        changed
    }

    /// Debounced refresh timer: reload tabs whose folders changed.
    pub fn refresh_due_tabs(&mut self) {
        for ti in 0..self.tabs.len() {
            if self.tabs[ti].refresh_due {
                let loc = self.tabs[ti].loc.clone();
                self.load(ti, loc, true);
            }
        }
    }

    fn on_listed(
        &mut self,
        tab: u64,
        gen: u64,
        mut entries: Vec<Entry>,
        error: Option<String>,
        db: Option<ThumbDb>,
    ) {
        let (show_hidden, show_protected, cfg_ft) = (
            self.cfg.show_hidden,
            self.cfg.show_protected,
            self.cfg.folders_on_top,
        );
        let Some(ti) = self.tabs.iter().position(|t| t.id == tab && t.gen == gen) else {
            return;
        };
        let folders_on_top = effective_folders_on_top(&self.tabs[ti].loc, cfg_ft);
        let t = &mut self.tabs[ti];
        t.loading = false;
        t.error = error;
        let refresh = !t.entries.is_empty() || (t.db.is_some() && db.is_none());
        if let Some(db) = db {
            let db = Arc::new(Mutex::new(db));
            if !t.has_saved_view {
                let saved = db
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .settings()
                    .map(str::to_string);
                if let Some(s) = saved {
                    t.view.apply_kv(&s);
                    t.has_saved_view = true;
                } else if matches!(t.loc, Location::Folder(_)) {
                    // Explorer-like folder templates: mostly pictures/videos -> Large icons.
                    let files: Vec<&Entry> = entries.iter().filter(|e| !e.is_dir).collect();
                    let media = files.iter().filter(|e| e.is_media()).count();
                    if files.len() >= 4 && media * 3 >= files.len() * 2 {
                        t.view.mode = ViewMode::Large;
                    }
                }
            }
            t.db = Some(db);
        }
        if t.loc == Location::RecycleBin {
            t.trash_orig = crate::trash::original_folder_map();
        }
        // When opening a portable device root (e.g. "Redmi Note 14"), show its storage volumes
        // ("Internal shared storage") in Tiles view with the free-space bar, matching Explorer.
        if matches!(t.loc, Location::Shell(_))
            && !t.has_saved_view
            && entries.iter().any(|e| e.drive.is_some())
        {
            t.view.mode = ViewMode::Tiles;
            t.view.sort = Column::Name;
            t.view.asc = true;
            t.view.cols = vec![Column::Name, Column::Type, Column::Total, Column::Free]
                .into_iter()
                .map(|c| (c, c.default_width()))
                .collect();
        }
        if refresh {
            // Keep selection, thumbnails, aspect ratios and resolved icons for unchanged items.
            let old: HashMap<String, (bool, Thumb, i32, u64, u64, f32)> = t
                .entries
                .iter()
                .enumerate()
                .map(|(i, e)| {
                    (
                        e.name.to_lowercase(),
                        (t.sel[i], e.thumb, e.icon, e.size, e.modified, e.aspect),
                    )
                })
                .collect();
            let focused = t
                .focus
                .and_then(|p| t.order.get(p))
                .and_then(|&i| t.entries.get(i as usize))
                .map(|e| e.name.to_lowercase());
            let mut sel = vec![false; entries.len()];
            for (i, e) in entries.iter_mut().enumerate() {
                if let Some(&(s, th, ic, size, mtime, aspect)) = old.get(&e.name.to_lowercase()) {
                    sel[i] = s;
                    e.aspect = aspect;
                    // Preserve already-computed NON-ZERO folder sizes across auto-refresh so sizes never flicker,
                    // while letting 0-byte or freshly-modified folders pick up their real size!
                    if e.is_dir && !e.size_known && size > 0 && mtime == e.modified {
                        e.size = size;
                        e.size_known = true;
                    }
                    if size == e.size && mtime == e.modified {
                        e.thumb = match th {
                            Thumb::Pending(_) => Thumb::Unknown,
                            other => other,
                        };
                        if icons::needs_own_icon(&e.ext, e.is_dir, e.attrs) {
                            e.icon = ic;
                        }
                    }
                }
            }
            t.entries = entries;
            t.sel = sel;
            t.focus = None;
            t.anchor = None;
            t.rebuild_order(show_hidden, show_protected, folders_on_top);
            if let Some(name) = focused {
                t.focus = t.position_of_name(&name);
                t.anchor = t.focus;
            }
        } else {
            t.sel = vec![false; entries.len()];
            t.entries = entries;
            t.rebuild_order(show_hidden, show_protected, folders_on_top);
            let key = Tab::scroll_key(&t.loc);
            if let Some(s) = t.scroll_memory.get(&key) {
                t.scroll = *s;
                t.scroll_target = *s;
            }
        }
        if let Some((name, rename)) = t.pending_select.take() {
            if let Some(pos) = t.position_of_name(&name) {
                t.select_only(pos);
                // Snap straight into view (no disorienting mid-list glide on folder load / Up).
                let g = Grid::new(
                    t.view.mode,
                    self.geo.items,
                    t.order.len(),
                    self.cfg.compact,
                    t.view.details_width(),
                );
                let snapped = g.scroll_to(pos, t.scroll);
                t.scroll = snapped;
                t.scroll_target = snapped;
                if rename && ti == self.active {
                    self.begin_rename();
                }
            } else if t.loading {
                t.pending_select = Some((name, rename));
            }
        }
        self.release_thumbnails();
        self.request_thumbnails();
        self.invalidate();
    }

    fn on_found(&mut self, tab: u64, gen: u64, entries: Vec<Entry>, done: bool) {
        let (show_hidden, show_protected, folders_on_top) = (
            self.cfg.show_hidden,
            self.cfg.show_protected,
            self.cfg.folders_on_top,
        );
        let Some(t) = self.tabs.iter_mut().find(|t| t.id == tab && t.gen == gen) else {
            return;
        };
        if done {
            t.loading = false;
        }
        if !entries.is_empty() {
            t.sel.extend(std::iter::repeat_n(false, entries.len()));
            t.entries.extend(entries);
            t.rebuild_order(show_hidden, show_protected, folders_on_top);
            self.request_thumbnails();
        }
        self.invalidate();
    }

    /// Current grid for the active tab (as last laid out).
    pub fn grid(&self) -> Grid {
        let t = self.tab();
        Grid::new(
            t.view.mode,
            self.geo.items,
            t.order.len(),
            self.cfg.compact,
            t.view.details_width(),
        )
    }

    pub fn gallery_layout(&self) -> GalleryLayout {
        let t = self.tab();
        GalleryLayout::new_justified(
            self.geo.items,
            self.cfg.gallery_thumb_size,
            &t.gallery_groups,
            |pos| {
                t.order
                    .get(pos)
                    .map(|&idx| t.entries[idx as usize].aspect)
                    .unwrap_or(1.55)
            },
        )
    }

    pub fn max_scroll(&self) -> f32 {
        if self.tab().loc == Location::Gallery {
            self.gallery_layout().max_scroll()
        } else {
            self.grid().max_scroll()
        }
    }

    pub fn clamp_scroll(&mut self) {
        let max = self.max_scroll();
        let t = self.tab_mut();
        t.scroll = t.scroll.clamp(0.0, max);
        t.scroll_target = t.scroll_target.clamp(0.0, max);
    }

    pub fn ensure_visible(&mut self, pos: usize) {
        let is_gallery = self.tab().loc == Location::Gallery;
        let next = if is_gallery {
            let gl = self.gallery_layout();
            gl.scroll_to(pos, self.tab().scroll_target)
        } else {
            let g = self.grid();
            g.scroll_to(pos, self.tab().scroll_target)
        };
        let t = self.tab_mut();
        t.scroll_target = next;
        self.request_thumbnails();
    }

    /// Queues thumbnails: visible items first, then the next screenful.
    pub fn request_thumbnails(&mut self) {
        let is_gallery = self.tabs[self.active].loc == Location::Gallery;
        let gallery_positions = if is_gallery {
            Some(
                self.gallery_layout()
                    .visible_items(self.tabs[self.active].scroll, 480.0),
            )
        } else {
            None
        };
        let g = self.grid();
        let scale = self.scale;
        let thumb_dip = if is_gallery {
            self.cfg.gallery_thumb_size
        } else {
            self.tabs[self.active].view.mode.icon()
        };
        let t = &mut self.tabs[self.active];
        if !is_gallery
            && (!t.view.mode.shows_thumbnails() || t.db.is_none() && t.loc.folder().is_some())
        {
            self.pool.set(Vec::new());
            return;
        }
        let px = if is_gallery {
            // Request extra resolution so cover-cropped 16:9/9:16 photos stay razor-sharp in square tiles.
            ((thumb_dip * scale * 1.6).ceil() as u32).clamp(256, thumbs::STORE_DIM)
        } else {
            ((thumb_dip * scale).ceil() as u32).min(thumbs::STORE_DIM)
        };
        for e in &mut t.entries {
            if let Thumb::Pending(_) = e.thumb {
                e.thumb = Thumb::Unknown;
            }
        }
        let positions: Vec<usize> = if let Some(gp) = gallery_positions {
            gp
        } else {
            let vis = g.visible(t.scroll);
            let ahead = vis.end..(vis.end + vis.len() * 2).min(t.order.len());
            let behind = vis.start.saturating_sub(vis.len())..vis.start;
            vis.chain(ahead).chain(behind.rev()).collect()
        };
        let mut jobs = Vec::new();
        let central_db = t.db.clone();
        for pos in positions {
            let idx = t.order[pos];
            let e = &mut t.entries[idx as usize];
            if e.is_dir {
                continue;
            }
            let need = match e.thumb {
                Thumb::Unknown => true,
                Thumb::Ready(id, have) => {
                    have < px || !self.images.contains(&crate::scene::ImageKey::Thumb(id))
                }
                _ => false,
            };
            if !need {
                continue;
            }
            // Search and Gallery results come from many folders: let the worker open each file's db off the UI thread.
            let db = match (&t.loc, &central_db) {
                (Location::Search { .. } | Location::Gallery, _) | (_, None) => None,
                (_, Some(db)) => Some(db.clone()),
            };
            e.thumb = Thumb::Pending(px);
            jobs.push(thumbs::Req {
                tab: t.id,
                gen: t.gen,
                idx,
                path: e.path.clone(),
                name: e.name.clone(),
                size: e.size,
                mtime: e.modified,
                px,
                db,
                thumb_loc: self.cfg.thumbs,
            });
            if jobs.len() >= 400 {
                break;
            }
        }
        self.pool.set(jobs);
    }

    pub fn set_view_mode(&mut self, mode: ViewMode) {
        let focus = self.tab().focus;
        let t = self.tab_mut();
        if t.view.mode == mode {
            return;
        }
        t.view.mode = mode;
        t.save_view();
        // Keep the focused item in view across layouts.
        t.scroll = 0.0;
        t.scroll_target = 0.0;
        if let Some(f) = focus {
            self.ensure_visible(f);
        }
        self.request_thumbnails();
        self.invalidate();
    }

    pub fn set_sort(&mut self, col: fs::Column, asc: Option<bool>) {
        let (sh, sp, cfg_ft) = (
            self.cfg.show_hidden,
            self.cfg.show_protected,
            self.cfg.folders_on_top,
        );
        let t = self.tab_mut();
        let ft = effective_folders_on_top(&t.loc, cfg_ft);
        let asc = asc.unwrap_or(if t.view.sort == col {
            !t.view.asc
        } else {
            true
        });
        t.view.sort = col;
        t.view.asc = asc;
        t.rebuild_order(sh, sp, ft);
        t.save_view();
        self.request_thumbnails();
        self.invalidate();
    }

    pub fn reapply_filters(&mut self) {
        let (sh, sp, cfg_ft) = (
            self.cfg.show_hidden,
            self.cfg.show_protected,
            self.cfg.folders_on_top,
        );
        for t in &mut self.tabs {
            let ft = effective_folders_on_top(&t.loc, cfg_ft);
            t.rebuild_order(sh, sp, ft);
        }
        self.clamp_scroll();
        self.request_thumbnails();
        self.invalidate();
    }
}
