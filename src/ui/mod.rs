//! Platform-neutral UI core.
//!
//! `App` receives abstract input ([`Input`]), paints into a [`Scene`](crate::scene::Scene), and asks
//! the host for anything that needs the OS ([`Effect`]: menus, shell operations, timers...). The
//! Win32 host lives in `window.rs`; a remote (web) host would feed the same inputs and stream the
//! same scenes (docs/ARCHITECTURE.md).

mod input;
pub mod layout;
pub mod nav;
mod paint;
mod preview_pane;
pub mod tab;
pub mod textfield;

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::mpsc::Receiver;
use std::sync::Arc;
use std::time::Instant;

use crate::config::Config;
use crate::msg::{Msg, Notifier};
use crate::scene::{ImageKey, ImageStore, Rect};
use crate::shell::Op;
use crate::theme::Theme;
use crate::thumbs;

pub use self::nav::Nav;
pub use self::tab::{Location, Tab};
use self::textfield::TextField;

#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub struct Mods {
    pub ctrl: bool,
    pub shift: bool,
    pub alt: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Button {
    Left,
    Right,
    Middle,
    Back,
    Forward,
}

/// Input in DIPs relative to the client area.
#[derive(Clone, Copy, Debug)]
pub enum Input {
    Move {
        x: f32,
        y: f32,
    },
    Down {
        x: f32,
        y: f32,
        button: Button,
        double: bool,
        mods: Mods,
    },
    Up {
        x: f32,
        y: f32,
        button: Button,
        mods: Mods,
    },
    Wheel {
        x: f32,
        y: f32,
        delta: f32,
        horizontal: bool,
        mods: Mods,
    },
    Leave,
    Key {
        vk: u32,
        mods: Mods,
    },
    Char(char),
    /// The window lost focus or a modal loop took the mouse.
    CaptureLost,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ViewMode {
    ExtraLarge,
    Large,
    Medium,
    Small,
    List,
    Details,
    Tiles,
}

impl ViewMode {
    pub const ALL: [ViewMode; 7] = [
        ViewMode::ExtraLarge,
        ViewMode::Large,
        ViewMode::Medium,
        ViewMode::Small,
        ViewMode::List,
        ViewMode::Details,
        ViewMode::Tiles,
    ];
    pub fn label(self) -> &'static str {
        match self {
            ViewMode::ExtraLarge => "Extra large icons",
            ViewMode::Large => "Large icons",
            ViewMode::Medium => "Medium icons",
            ViewMode::Small => "Small icons",
            ViewMode::List => "List",
            ViewMode::Details => "Details",
            ViewMode::Tiles => "Tiles",
        }
    }
    pub fn id(self) -> &'static str {
        match self {
            ViewMode::ExtraLarge => "xl",
            ViewMode::Large => "large",
            ViewMode::Medium => "medium",
            ViewMode::Small => "small",
            ViewMode::List => "list",
            ViewMode::Details => "details",
            ViewMode::Tiles => "tiles",
        }
    }
    pub fn from_id(s: &str) -> Option<ViewMode> {
        ViewMode::ALL.into_iter().find(|m| m.id() == s)
    }
    /// Icon edge in DIPs.
    pub fn icon(self) -> f32 {
        match self {
            ViewMode::ExtraLarge => 256.0,
            ViewMode::Large => 96.0,
            ViewMode::Medium => 48.0,
            ViewMode::Tiles => 48.0,
            _ => 16.0,
        }
    }
    pub fn shows_thumbnails(self) -> bool {
        matches!(
            self,
            ViewMode::ExtraLarge | ViewMode::Large | ViewMode::Medium | ViewMode::Tiles
        )
    }
}

/// Command bar buttons and other named actions.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Cmd {
    New,
    Cut,
    Copy,
    Paste,
    Rename,
    Delete,
    Restore,
    EmptyTrash,
    ExtractAll,
    Sort,
    View,
    More,
    #[allow(dead_code)]
    Properties,
    Preview,
    Settings,
    SearchOptions,
    CloseSearch,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Hit {
    None,
    Tab(usize),
    TabClose(usize),
    NewTab,
    /// Window caption buttons (HTMINBUTTON / HTMAXBUTTON / HTCLOSE); handled as non-client.
    Caption(u32),
    Back,
    Forward,
    Up,
    Refresh,
    Crumb(usize),
    CrumbChevron(usize),
    CrumbOverflow,
    Address,
    Search,
    SearchClear,
    SearchScope,
    GallerySlider,
    SettingsBackdrop,
    SettingsClose,
    SettingsDefaultToggle,
    SettingsAutostartToggle,
    SettingsFoldersTopToggle,
    SettingsDblScrollToggle,
    SettingsScaleDown,
    SettingsScaleUp,
    SettingsClipboardRebootToggle,
    SettingsHotkeyClipboardToggle,
    SettingsHotkeyEmojiToggle,
    SettingsTheme(u32),
    SettingsMica,
    SettingsHidden,
    SettingsExt,
    SettingsCompact,
    LightboxBackdrop,
    LightboxClose,
    LightboxPrev,
    LightboxNext,
    #[allow(dead_code)]
    CtxBackdrop,
    GalleryYear(f32),
    CtxItem(usize),
    CtxSubItem(usize),
    CtxQuick(u32),
    ExtWarnYes,
    ExtWarnNo,
    DelWarnYes,
    DelWarnNo,
    RenameAskYes,
    RenameAskNo,
    JobPause(u64),
    JobCancel(u64),
    JobsMinimize,
    JobsRestore,
    JobsCancelAll,
    LockedRetry,
    LockedSkip,
    LockedCancel,
    LockedApplyAll,
    ConflictChoice(u64, crate::ops::ConflictChoice),
    ConflictApplyAll,
    /// "Compare info for both files" opens Explorer's second window.
    ConflictCompare(u64),
    /// Which side to keep inside the compare view.
    ConflictPick(crate::ops::ConflictChoice),
    ConflictSkipSame,
    ConflictContinue,
    ConflictCompareCancel,
    Command(Cmd),
    Nav(usize),
    NavExpand(usize),
    NavArea,
    NavSplitter,
    Header(usize),
    HeaderEdge(usize),
    HeaderArea,
    Item(usize),
    Items,
    ScrollThumb,
    ScrollTrack,
    NavScrollThumb,
    StatusDetails,
    StatusTiles,
    PreviewSplitter,
    Preview,
    Rename,
}

impl Hit {
    pub fn is_button(self) -> bool {
        matches!(
            self,
            Hit::Tab(_)
                | Hit::TabClose(_)
                | Hit::NewTab
                | Hit::Back
                | Hit::Forward
                | Hit::Up
                | Hit::Refresh
                | Hit::Crumb(_)
                | Hit::CrumbChevron(_)
                | Hit::CrumbOverflow
                | Hit::SearchClear
                | Hit::SearchScope
                | Hit::SettingsClose
                | Hit::SettingsDefaultToggle
                | Hit::SettingsAutostartToggle
                | Hit::SettingsFoldersTopToggle
                | Hit::SettingsDblScrollToggle
                | Hit::SettingsScaleDown
                | Hit::SettingsScaleUp
                | Hit::SettingsClipboardRebootToggle
                | Hit::SettingsHotkeyClipboardToggle
                | Hit::SettingsHotkeyEmojiToggle
                | Hit::SettingsTheme(_)
                | Hit::SettingsMica
                | Hit::SettingsHidden
                | Hit::SettingsExt
                | Hit::SettingsCompact
                | Hit::LightboxClose
                | Hit::LightboxPrev
                | Hit::LightboxNext
                | Hit::GalleryYear(_)
                | Hit::CtxItem(_)
                | Hit::CtxSubItem(_)
                | Hit::CtxQuick(_)
                | Hit::ExtWarnYes
                | Hit::ExtWarnNo
                | Hit::DelWarnYes
                | Hit::DelWarnNo
                | Hit::RenameAskYes
                | Hit::RenameAskNo
                | Hit::JobPause(_)
                | Hit::JobCancel(_)
                | Hit::JobsMinimize
                | Hit::JobsRestore
                | Hit::JobsCancelAll
                | Hit::LockedRetry
                | Hit::LockedSkip
                | Hit::LockedCancel
                | Hit::LockedApplyAll
                | Hit::ConflictChoice(_, _)
                | Hit::ConflictApplyAll
                | Hit::ConflictCompare(_)
                | Hit::ConflictPick(_)
                | Hit::ConflictSkipSame
                | Hit::ConflictContinue
                | Hit::ConflictCompareCancel
                | Hit::Command(_)
                | Hit::Nav(_)
                | Hit::NavExpand(_)
                | Hit::Header(_)
                | Hit::StatusDetails
                | Hit::StatusTiles
        )
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Focus {
    Items,
    Address,
    Search,
    Rename,
    Nav,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Cursor {
    Arrow,
    SizeWE,
    IBeam,
}

/// Menus the UI asks the host to show; the choice comes back through `App::menu_chosen`.
#[derive(Clone, Debug)]
pub enum MenuKind {
    New,
    Sort,
    View,
    More,
    /// Subfolders of breadcrumb segment `n` (paths listed in `items`).
    Crumb(Vec<PathBuf>),
    TabMenu(usize),
    SearchOptions,
}

pub enum Effect {
    Capture(bool),
    /// Popup at a client point (DIPs) with (id, label, checked, enabled) items.
    Menu {
        kind: MenuKind,
        x: f32,
        y: f32,
        items: Vec<(u32, String, bool, bool)>,
    },
    ItemMenu {
        paths: Vec<PathBuf>,
        x: f32,
        y: f32,
        extended: bool,
    },
    BackgroundMenu {
        folder: Option<PathBuf>,
        x: f32,
        y: f32,
    },
    Open(PathBuf),
    OpenWith(PathBuf),
    RunAsAdmin(PathBuf),
    OpenApp {
        app: PathBuf,
        target: PathBuf,
    },
    OpenAppArgs {
        app: PathBuf,
        args: Vec<String>,
    },
    CompressZip {
        paths: Vec<PathBuf>,
        dest_zip: PathBuf,
    },
    CopyZipItems {
        zip: PathBuf,
        inners: Vec<String>,
    },
    ZipAddPaths {
        zip: PathBuf,
        prefix: String,
        srcs: Vec<PathBuf>,
    },
    ZipDelete {
        zip: PathBuf,
        targets: Vec<String>,
    },
    ZipRename {
        zip: PathBuf,
        old_inner: String,
        new_name: String,
        is_dir: bool,
        /// Only set after the user confirmed Explorer's replace prompt.
        replace: bool,
    },
    ZipNewItem {
        zip: PathBuf,
        prefix: String,
        is_dir: bool,
    },
    ExtractZip {
        zip: PathBuf,
        dest: PathBuf,
    },
    OpenZipFile {
        zip: PathBuf,
        inner: String,
    },
    Properties(Vec<PathBuf>),
    FileOp(Op),
    TrashMove(Vec<PathBuf>),
    TrashRestore(Vec<PathBuf>),
    TrashDelete(Vec<PathBuf>),
    TrashEmpty,
    SetClipboard {
        paths: Vec<PathBuf>,
        cut: bool,
    },
    Paste(PathBuf),
    ShellNewFolder(String),
    ShellRename {
        item: String,
        parent: String,
        new_name: String,
    },
    ShellDelete {
        paths: Vec<PathBuf>,
        parent: String,
    },
    ShellPaste(String),
    Drag(Vec<PathBuf>),
    Timer {
        id: usize,
        ms: u32,
    },
    KillTimer(usize),
    Title(String),
    /// Show, move or remove the native preview handler (path, handler CLSID, rect in DIPs).
    NativePreview(Option<(PathBuf, windows::core::GUID, Rect)>),
    /// Window/taskbar icon: a system image list index, or -1 for the app icon.
    WindowIcon(i32),
    SaveConfig,
    ApplyTheme,
    ApplyScale,
    SetClipboardClearOnReboot(bool),
    OpenTerminal(PathBuf),
    /// Pin or unpin folders in Windows' Quick access (shared with File Explorer).
    Pin {
        paths: Vec<PathBuf>,
        pin: bool,
    },
    NewWindow(Option<PathBuf>),
    CloseWindow,
    Beep,
}

pub const TIMER_CARET: usize = 1;
pub const TIMER_REFRESH: usize = 2;
pub const TIMER_LOADING: usize = 3;
pub const TIMER_SEARCH: usize = 4;
pub const TIMER_PREVIEW: usize = 6;
pub const TIMER_RENAME_CLICK: usize = 7;

pub enum Drag {
    None,
    /// Mouse is down on an item; becomes a shell drag once it moves far enough.
    Pending {
        x: f32,
        y: f32,
        pos: usize,
        select_on_up: bool,
    },
    Band {
        x0: f32,
        y0: f32,
        base: Vec<bool>,
        x1: f32,
        y1: f32,
    },
    Column {
        col: usize,
        x: f32,
        w: f32,
    },
    Splitter {
        x: f32,
        w: f32,
    },
    PreviewSplitter {
        x: f32,
        w: f32,
    },
    GallerySlider,
    Thumb {
        y: f32,
        scroll: f32,
        nav: bool,
    },
    Button(Hit),
    Text {
        field: Focus,
    },
}

/// A rename that collides with a sibling name, waiting on Explorer's replace prompt.
#[derive(Clone, Debug)]
pub struct RenameAsk {
    pub path: PathBuf,
    pub new_name: String,
    /// Row whose inline editor to reopen when the user says No, or `usize::MAX` if that rename did
    /// not come from an open editor.
    pub edit_at: usize,
}

/// A permanent delete waiting for the user's answer, worded like Explorer's prompts.
#[derive(Clone, Debug)]
pub enum ConfirmDel {
    /// Empty the whole Recycle Bin.
    Empty,
    /// Permanently delete these items (from the bin, or with Shift+Delete).
    Items(Vec<PathBuf>),
}

pub struct App {
    pub cfg: Config,
    pub theme: Theme,
    pub tabs: Vec<Tab>,
    pub active: usize,
    pub nav: Nav,
    /// DIP size of the client area and pixels per DIP.
    pub size: (f32, f32),
    pub scale: f32,
    pub hits: Vec<(Rect, Hit)>,
    /// While set, only hits inside this rect are registered: a surface that is scrolling must not
    /// leave clickable rows under its own header.
    pub hit_band: Option<Rect>,
    pub hover: Hit,
    pub mouse: (f32, f32),
    pub drag: Drag,
    pub focus: Focus,
    pub address: Option<TextField>,
    pub search: TextField,
    pub rename: Option<(usize, TextField)>,
    pub caret_on: bool,
    pub window_active: bool,
    pub maximized: bool,
    pub caption_hover: u32,
    pub caption_pressed: u32,
    pub effects: Vec<Effect>,
    pub notifier: Notifier,
    pub rx: Receiver<Msg>,
    pub images: Arc<ImageStore>,
    pub pool: thumbs::Pool,
    pub cut: HashSet<PathBuf>,
    /// Tracks files Cut from inside a ZIP so they are safely removed only after Paste completes.
    pub cut_zip_pending: Option<(PathBuf, Vec<String>)>,
    /// Tracks whether the last Cut came from a virtual shell device (fallback when MTP ignores DropEffect).
    pub cut_shell_pending: bool,
    pub drop_target: Option<PathBuf>,
    pub typeahead: (String, Instant),
    pub dirty: bool,
    next_tab_id: u64,
    /// Rects of things laid out during paint that input needs (DIPs).
    pub geo: paint::Geometry,
    pub tooltip: Option<(String, f32, f32)>,
    pub preview: PreviewState,
    pub settings_open: bool,
    pub settings_alpha: f32,
    /// Vertical offset of the Settings card's scrolling column, in pixels.
    pub settings_scroll: f32,
    /// The Settings column as the last paint measured it, and how far it can be scrolled. The panel
    /// is not a fixed height once the display scale is fractional, so the limit is laid out rather
    /// than written down — see `paint_settings`.
    pub settings_content_h: f32,
    pub settings_max_scroll: f32,
    pub settings_error: Option<String>,
    pub default_explorer: bool,
    pub autostart: bool,
    pub everything_connected: bool,
    pub lightbox: LightboxState,
    pub ctx_menu: Option<ContextMenuState>,
    /// Explorer-style extension rename confirmation modal: `(old_path, new_name, new_ext)`.
    pub confirm_ext: Option<(PathBuf, String, String)>,
    /// Explorer always asks before data is destroyed for good, so permanent deletes wait here
    /// until the user answers.
    pub confirm_del: Option<ConfirmDel>,
    /// Rename onto an existing sibling name, awaiting the replace answer.
    pub rename_ask: Option<RenameAsk>,
    /// Set only after the user confirmed the replace, so the dispatch does not prompt twice.
    pub rename_replace: bool,
    /// Active background Copy / Move / Extract / Compress popups.
    pub jobs: Vec<crate::ops::JobProgress>,
    pub jobs_minimized: bool,
    pub active_conflict: Option<crate::ops::JobConflict>,
    /// True while the wider "Which files do you want to keep?" compare view is shown instead of
    /// the Replace-or-Skip card.
    /// Explorer's "file is open in another program" question, answered Try again / Skip / Cancel.
    pub active_locked: Option<crate::ops::JobLocked>,
    /// Questions that arrived while another card was already up. Each one has a worker thread
    /// blocked on its answer, so they are queued rather than dropped - replacing a card would
    /// strand the job that asked for it.
    pub conflict_queue: std::collections::VecDeque<crate::ops::JobConflict>,
    pub locked_queue: std::collections::VecDeque<crate::ops::JobLocked>,
    /// Explorer's "Do this for all current items" tick on the File In Use dialog.
    pub locked_apply_all: bool,
    pub conflict_compare: bool,
    /// The side selected in the compare view; Continue applies it.
    pub conflict_pick: crate::ops::ConflictChoice,
    pub conflict_apply_all: bool,
    /// Pending slow-click inline rename (item position).
    pub rename_pending_pos: Option<usize>,
    /// Smooth window open/restore entrance fade (0.0 -> 1.0).
    pub open_anim: f32,
    /// Newly saved Win+PrtSc screenshots waiting for `ClipboardManager` ingestion.
    pub pending_clip_shots: Vec<PathBuf>,
    last_thumb_scroll: f32,
}

impl App {
    pub fn new(
        cfg: Config,
        theme: Theme,
        notifier: Notifier,
        rx: Receiver<Msg>,
        images: Arc<ImageStore>,
        start: Location,
    ) -> App {
        let pool = thumbs::Pool::new(4, notifier.clone(), images.clone());
        let nav = Nav::new();
        let mut app = App {
            cfg,
            theme,
            tabs: Vec::new(),
            active: 0,
            nav,
            size: (800.0, 600.0),
            scale: 1.0,
            hits: Vec::new(),
            hover: Hit::None,
            mouse: (-1.0, -1.0),
            drag: Drag::None,
            focus: Focus::Items,
            address: None,
            search: TextField::default(),
            rename: None,
            caret_on: true,
            window_active: true,
            maximized: false,
            caption_hover: 0,
            caption_pressed: 0,
            effects: Vec::new(),
            notifier,
            rx,
            images,
            pool,
            cut: HashSet::new(),
            cut_zip_pending: None,
            cut_shell_pending: false,
            drop_target: None,
            typeahead: (String::new(), Instant::now()),
            dirty: true,
            next_tab_id: 1,
            geo: Default::default(),
            tooltip: None,
            preview: PreviewState::default(),
            settings_open: false,
            settings_alpha: 0.0,
            settings_scroll: 0.0,
            settings_content_h: 0.0,
            settings_max_scroll: 0.0,
            hit_band: None,
            settings_error: None,
            default_explorer: crate::default_handler::is_default_explorer(),
            autostart: crate::default_handler::is_autostart_enabled(),
            everything_connected: crate::everything_ipc::is_running(),
            lightbox: LightboxState::default(),
            ctx_menu: None,
            confirm_ext: None,
            confirm_del: None,
            rename_ask: None,
            rename_replace: false,
            jobs: Vec::new(),
            jobs_minimized: false,
            active_conflict: None,
            active_locked: None,
            locked_apply_all: false,
            conflict_queue: Default::default(),
            locked_queue: Default::default(),
            conflict_compare: false,
            conflict_pick: crate::ops::ConflictChoice::Replace,
            conflict_apply_all: false,
            rename_pending_pos: None,
            open_anim: 0.0,
            pending_clip_shots: Vec::new(),
            last_thumb_scroll: -1.0,
        };
        app.new_tab(start);
        app
    }

    pub fn toggle_settings(&mut self) {
        self.settings_open = !self.settings_open;
        if self.settings_open {
            self.settings_scroll = 0.0;
            // Re-measured from the fallback on the first paint: the window may have been resized, or
            // moved to a display with another scale, since the panel was last open.
            self.settings_content_h = 0.0;
            self.default_explorer = crate::default_handler::is_default_explorer();
            self.autostart = crate::default_handler::is_autostart_enabled();
            self.everything_connected = crate::everything_ipc::is_running();
            self.settings_error = None;
        }
        self.invalidate();
    }

    pub fn is_animating(&self) -> bool {
        let tab = self.tab();
        let target_lb = if self.lightbox.open { 1.0 } else { 0.0 };
        let target_st = if self.settings_open { 1.0 } else { 0.0 };
        (tab.scroll_target - tab.scroll).abs() > 0.05
            || (self.nav.scroll_target - self.nav.scroll).abs() > 0.05
            || (self.preview.scroll_target - self.preview.scroll).abs() > 0.05
            || (1.0 - tab.transition).abs() > 0.005
            || (1.0 - self.open_anim).abs() > 0.005
            || (target_lb - self.lightbox.alpha).abs() > 0.006
            || (target_st - self.settings_alpha).abs() > 0.006
    }

    /// Advances smooth-scroll, folder open/back slide-fade, window entrance, and overlay
    /// transitions at 144Hz+ using responsive, spring-feel frame-rate-independent decay.
    pub fn tick_animation(&mut self, dt: f32) -> bool {
        let dt = dt.clamp(1.0 / 240.0, 1.0 / 24.0);
        // Snappy kick + silky exponential settle across 144Hz+ displays.
        let k_scroll = 1.0 - (-15.0 * dt).exp();
        let k_trans = 1.0 - (-13.0 * dt).exp();
        let k_open = 1.0 - (-14.0 * dt).exp();
        let k_fade = 1.0 - (-18.0 * dt).exp();
        let mut active = false;
        let mut tab_moved = false;

        if (1.0 - self.open_anim).abs() > 0.005 {
            self.open_anim += (1.0 - self.open_anim) * k_open;
            active = true;
        } else {
            self.open_anim = 1.0;
        }

        {
            let t = &mut self.tabs[self.active];
            let diff = t.scroll_target - t.scroll;
            if diff.abs() > 0.05 {
                t.scroll += diff * k_scroll;
                tab_moved = true;
                active = true;
            } else if diff != 0.0 {
                t.scroll = t.scroll_target;
                tab_moved = true;
            }
            let tdiff = 1.0 - t.transition;
            if tdiff.abs() > 0.006 {
                t.transition += tdiff * k_trans;
                active = true;
            } else {
                t.transition = 1.0;
            }
        }
        {
            let diff = self.nav.scroll_target - self.nav.scroll;
            if diff.abs() > 0.05 {
                self.nav.scroll += diff * k_scroll;
                active = true;
            } else if diff != 0.0 {
                self.nav.scroll = self.nav.scroll_target;
            }
        }
        {
            let diff = self.preview.scroll_target - self.preview.scroll;
            if diff.abs() > 0.05 {
                self.preview.scroll += diff * k_scroll;
                active = true;
            } else if diff != 0.0 {
                self.preview.scroll = self.preview.scroll_target;
            }
        }
        {
            let target = if self.lightbox.open { 1.0 } else { 0.0 };
            let diff = target - self.lightbox.alpha;
            if diff.abs() > 0.008 {
                self.lightbox.alpha += diff * k_fade;
                active = true;
            } else {
                self.lightbox.alpha = target;
            }
        }
        {
            let target = if self.settings_open { 1.0 } else { 0.0 };
            let diff = target - self.settings_alpha;
            if diff.abs() > 0.008 {
                self.settings_alpha += diff * k_fade;
                active = true;
            } else {
                self.settings_alpha = target;
            }
        }
        if tab_moved {
            let cur_scroll = self.tab().scroll;
            if !active || (cur_scroll - self.last_thumb_scroll).abs() >= 110.0 {
                self.last_thumb_scroll = cur_scroll;
                self.request_thumbnails();
            }
        }
        self.dirty = true;
        active
    }

    pub fn tab(&self) -> &Tab {
        &self.tabs[self.active]
    }

    pub fn tab_mut(&mut self) -> &mut Tab {
        &mut self.tabs[self.active]
    }

    pub fn invalidate(&mut self) {
        self.dirty = true;
    }

    pub fn new_tab(&mut self, loc: Location) {
        let id = self.next_tab_id;
        self.next_tab_id = self.next_tab_id.wrapping_add(1).max(1);
        let tab = Tab::new(id);
        let at = if self.tabs.is_empty() {
            0
        } else {
            self.active + 1
        };
        self.tabs.insert(at, tab);
        self.active = at;
        self.end_editing();
        if self.rename_pending_pos.take().is_some() {
            self.effects.push(Effect::KillTimer(TIMER_RENAME_CLICK));
        }
        self.load(at, loc, false);
        self.sync_title();
    }

    pub fn close_tab(&mut self, i: usize) {
        if i >= self.tabs.len() {
            return;
        }
        if self.tabs.len() == 1 {
            self.effects.push(Effect::CloseWindow);
            return;
        }
        let closing_active = i == self.active;
        let tab = self.tabs.remove(i);
        tab.close();
        if self.active > i || self.active >= self.tabs.len() {
            self.active = self.active.saturating_sub(1);
        }
        self.end_editing();
        if closing_active {
            if self.rename_pending_pos.take().is_some() {
                self.effects.push(Effect::KillTimer(TIMER_RENAME_CLICK));
            }
            if self.lightbox.open {
                self.lightbox.open = false;
                self.lightbox.gen += 1;
                self.lightbox.loading = false;
                self.lightbox.path = None;
                self.lightbox.image = None;
            }
            self.ctx_menu = None;
            self.confirm_ext = None;
            self.confirm_del = None;
            self.rename_ask = None;
            self.active_locked = None;
            self.locked_apply_all = false;
            self.conflict_queue.clear();
            self.locked_queue.clear();
        }
        self.release_thumbnails();
        self.sync_title();
        self.request_thumbnails();
        self.invalidate();
    }

    pub fn activate_tab(&mut self, i: usize) {
        if i < self.tabs.len() && i != self.active {
            self.end_editing();
            if self.rename_pending_pos.take().is_some() {
                self.effects.push(Effect::KillTimer(TIMER_RENAME_CLICK));
            }
            self.ctx_menu = None;
            self.confirm_ext = None;
            self.confirm_del = None;
            self.rename_ask = None;
            self.active_locked = None;
            self.locked_apply_all = false;
            self.conflict_queue.clear();
            self.locked_queue.clear();
            self.active = i;
            self.sync_title();
            self.request_thumbnails();
            self.invalidate();
        }
    }

    pub fn sync_title(&mut self) {
        let t = self.tab().title();
        self.effects.push(Effect::Title(t));
        // Always keep the app icon on the taskbar / Alt+Tab (never swap to folder icon).
        self.effects.push(Effect::WindowIcon(-1));
        let s = match &self.tab().loc {
            Location::Search { query, .. } => query.clone(),
            _ => String::new(),
        };
        if self.focus != Focus::Search {
            self.search.set(&s);
        }
    }

    /// Shows the next queued question, if a card is not already up. Every queued question has a
    /// worker thread parked on its answer, so nothing may be left behind.
    pub fn promote_question(&mut self) {
        if self.active_conflict.is_some() || self.active_locked.is_some() {
            return;
        }
        if let Some(l) = self.locked_queue.pop_front() {
            self.active_locked = Some(l);
            self.locked_apply_all = false;
            self.invalidate();
            return;
        }
        if let Some(c) = self.conflict_queue.pop_front() {
            self.active_conflict = Some(c);
            self.conflict_apply_all = false;
            self.conflict_compare = false;
            self.conflict_pick = crate::ops::ConflictChoice::Replace;
            self.invalidate();
        }
    }

    pub fn end_editing(&mut self) {
        self.address = None;
        self.rename = None;
        if matches!(self.focus, Focus::Address | Focus::Rename) {
            self.focus = Focus::Items;
        }
    }

    /// Drops decoded thumbnails no tab (or preview) references any more.
    pub fn release_thumbnails(&mut self) {
        let mut keep = HashSet::new();
        for t in &self.tabs {
            for e in &t.entries {
                if let crate::fs::Thumb::Ready(id, _) = e.thumb {
                    keep.insert(id);
                }
            }
        }
        if let Some(ImageKey::Thumb(id)) = self.preview.image {
            keep.insert(id);
        }
        self.images.retain_thumbs(|id| keep.contains(&id));
        if !self.lightbox.open && self.lightbox.alpha <= 0.008 {
            if let Some(k) = self.lightbox.image.take() {
                self.images.remove(&k);
            }
        }
    }

    pub fn icon_key(&self, index: i32, dip: f32) -> ImageKey {
        ImageKey::SysIcon {
            index,
            list: crate::icons::list_for_px(dip * self.scale),
        }
    }

    pub fn take_effects(&mut self) -> Vec<Effect> {
        std::mem::take(&mut self.effects)
    }
}

/// Menu ids the host needs for the items it adds to shell context menus.
pub mod input_ids {
    pub use super::input::{
        M_EXTRACT_FOLDER, M_EXTRACT_HERE, M_OPEN_TAB, M_OPEN_WINDOW, M_REFRESH,
    };
}

impl App {
    /// Re-reads Windows' Quick access pins off the UI thread (they can change in File Explorer).
    pub fn refresh_quick_access(&self) {
        let notifier = self.notifier.clone();
        std::thread::spawn(move || {
            unsafe {
                let _ = windows::Win32::System::Com::CoInitializeEx(
                    None,
                    windows::Win32::System::Com::COINIT_APARTMENTTHREADED,
                );
            }
            notifier.send(Msg::QuickAccess(nav::load_quick_access()));
        });
    }
}

#[derive(Clone)]
pub struct CtxEntry {
    pub id: u32,
    pub glyph: char,
    /// Optional real shell/app icon (e.g., Notepad, Notepad++, VS Code, WinRAR, 7-Zip).
    pub icon: Option<ImageKey>,
    pub label: String,
    pub shortcut: &'static str,
    pub enabled: bool,
    pub danger: bool,
    /// Separator row.
    pub sep: bool,
    /// Optional cascading submenu rows (draws a right chevron `>` just like Explorer).
    pub sub: Vec<CtxEntry>,
}

#[derive(Clone)]
pub struct ContextMenuState {
    pub x: f32,
    pub y: f32,
    pub items: Vec<CtxEntry>,
    /// Optional Windows 11-style quick action icon bar across the top (Cut/Copy/Rename/Delete).
    pub quick_bar: Vec<(u32, char, &'static str, bool)>,
    pub paths: Vec<PathBuf>,
    pub is_bg: bool,
    pub hover: Option<usize>,
    pub rect: Rect,
    /// Index of the row whose cascading submenu is currently open.
    pub open_sub: Option<usize>,
    pub sub_hover: Option<usize>,
    pub sub_rect: Rect,
}

/// Spacebar Quick Image Viewer overlay (images only).
#[derive(Default)]
pub struct LightboxState {
    pub open: bool,
    pub alpha: f32,
    pub gen: u64,
    pub path: Option<PathBuf>,
    pub name: String,
    pub size: u64,
    pub dims: Option<(u32, u32)>,
    pub image: Option<ImageKey>,
    pub loading: bool,
    /// Current position among image entries in the active tab (1-based display).
    pub pos_in_images: usize,
    pub total_images: usize,
}

/// What the preview pane shows.
pub enum PreviewView {
    Message(&'static str),
    Loading,
    Image,
    Text(Vec<String>),
    Native(windows::core::GUID),
    Info,
}

pub struct PreviewState {
    /// File being previewed: path, extension, is folder.
    pub target: Option<(PathBuf, String, bool)>,
    pub gen: u64,
    pub view: PreviewView,
    pub image: Option<ImageKey>,
    pub scroll: f32,
    pub scroll_target: f32,
    /// What the host currently shows natively (to send changes only).
    pub native_shown: Option<(PathBuf, windows::core::GUID, Rect)>,
}

impl Default for PreviewState {
    fn default() -> Self {
        PreviewState {
            target: None,
            gen: 0,
            view: PreviewView::Message("Select a file to preview."),
            image: None,
            scroll: 0.0,
            scroll_target: 0.0,
            native_shown: None,
        }
    }
}
