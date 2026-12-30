//! Lightweight global `Win+.` Emoji & Symbol Picker overlay (replaces `TextInputHost.exe`).
//!
//! * Instant search filtering across Smileys, Gestures, Symbols, and Kaomoji + Recent history.
//! * Native full-color Direct2D emoji rendering (`D2D1_DRAW_TEXT_OPTIONS_ENABLE_COLOR_FONT`).
//! * Clicking or pressing `Enter` hides the popup, restores focus to the previous window, and
//!   types the Unicode characters directly via `SendInput` (`KEYEVENTF_UNICODE`).

use std::sync::OnceLock;

use windows::core::w;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Direct2D::Common::*;
use windows::Win32::Graphics::Direct2D::*;
use windows::Win32::Graphics::DirectWrite::*;
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::clipboard::smart_popup_origin;
use crate::scene::{rgba, Color};
use crate::theme::Theme;

const POPUP_W: i32 = 368;
const POPUP_H: i32 = 408;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Category {
    Recent,
    Smileys,
    Gestures,
    Symbols,
    Kaomoji,
}

struct EmojiDef {
    cat: Category,
    text: &'static str,
    keywords: &'static str,
}

const EMOJIS: &[EmojiDef] = &[
    // Smileys
    EmojiDef {
        cat: Category::Smileys,
        text: "😀",
        keywords: "smile happy grin",
    },
    EmojiDef {
        cat: Category::Smileys,
        text: "😁",
        keywords: "grin beam happy",
    },
    EmojiDef {
        cat: Category::Smileys,
        text: "😂",
        keywords: "laugh joy cry lol",
    },
    EmojiDef {
        cat: Category::Smileys,
        text: "🤣",
        keywords: "rofl laugh lol",
    },
    EmojiDef {
        cat: Category::Smileys,
        text: "😊",
        keywords: "blush warm smile",
    },
    EmojiDef {
        cat: Category::Smileys,
        text: "😍",
        keywords: "love heart eyes",
    },
    EmojiDef {
        cat: Category::Smileys,
        text: "🥰",
        keywords: "love hearts cute",
    },
    EmojiDef {
        cat: Category::Smileys,
        text: "😎",
        keywords: "cool sunglasses",
    },
    EmojiDef {
        cat: Category::Smileys,
        text: "🤔",
        keywords: "think hmm",
    },
    EmojiDef {
        cat: Category::Smileys,
        text: "😅",
        keywords: "sweat nervous smile",
    },
    EmojiDef {
        cat: Category::Smileys,
        text: "😢",
        keywords: "sad cry tear",
    },
    EmojiDef {
        cat: Category::Smileys,
        text: "😭",
        keywords: "sob cry loud",
    },
    EmojiDef {
        cat: Category::Smileys,
        text: "😡",
        keywords: "angry mad",
    },
    EmojiDef {
        cat: Category::Smileys,
        text: "🤯",
        keywords: "mind blown shock",
    },
    EmojiDef {
        cat: Category::Smileys,
        text: "🥺",
        keywords: "plead cute",
    },
    EmojiDef {
        cat: Category::Smileys,
        text: "😴",
        keywords: "sleep zzz tired",
    },
    EmojiDef {
        cat: Category::Smileys,
        text: "🤗",
        keywords: "hug warm",
    },
    EmojiDef {
        cat: Category::Smileys,
        text: "😏",
        keywords: "smirk",
    },
    EmojiDef {
        cat: Category::Smileys,
        text: "🙄",
        keywords: "eyeroll",
    },
    EmojiDef {
        cat: Category::Smileys,
        text: "😇",
        keywords: "angel halo innocent",
    },
    EmojiDef {
        cat: Category::Smileys,
        text: "🤩",
        keywords: "star struck wow",
    },
    EmojiDef {
        cat: Category::Smileys,
        text: "🥳",
        keywords: "party celebrate",
    },
    EmojiDef {
        cat: Category::Smileys,
        text: "😌",
        keywords: "relieved calm",
    },
    EmojiDef {
        cat: Category::Smileys,
        text: "😬",
        keywords: "grimace awkward",
    },
    EmojiDef {
        cat: Category::Smileys,
        text: "💀",
        keywords: "skull dead lol",
    },
    EmojiDef {
        cat: Category::Smileys,
        text: "🤡",
        keywords: "clown",
    },
    EmojiDef {
        cat: Category::Smileys,
        text: "👀",
        keywords: "eyes look watch",
    },
    EmojiDef {
        cat: Category::Smileys,
        text: "🤝",
        keywords: "handshake deal",
    },
    // Gestures
    EmojiDef {
        cat: Category::Gestures,
        text: "👍",
        keywords: "thumbs up ok good yes",
    },
    EmojiDef {
        cat: Category::Gestures,
        text: "👎",
        keywords: "thumbs down bad no",
    },
    EmojiDef {
        cat: Category::Gestures,
        text: "👋",
        keywords: "wave hello bye",
    },
    EmojiDef {
        cat: Category::Gestures,
        text: "🙌",
        keywords: "hands celebrate hooray",
    },
    EmojiDef {
        cat: Category::Gestures,
        text: "👏",
        keywords: "clap bravo",
    },
    EmojiDef {
        cat: Category::Gestures,
        text: "🙏",
        keywords: "pray thanks please",
    },
    EmojiDef {
        cat: Category::Gestures,
        text: "💪",
        keywords: "strong muscle flex",
    },
    EmojiDef {
        cat: Category::Gestures,
        text: "✌️",
        keywords: "peace victory",
    },
    EmojiDef {
        cat: Category::Gestures,
        text: "🤞",
        keywords: "crossed fingers luck",
    },
    EmojiDef {
        cat: Category::Gestures,
        text: "👌",
        keywords: "ok nice perfect",
    },
    EmojiDef {
        cat: Category::Gestures,
        text: "🤙",
        keywords: "call shaka",
    },
    EmojiDef {
        cat: Category::Gestures,
        text: "🫶",
        keywords: "heart hands love",
    },
    EmojiDef {
        cat: Category::Gestures,
        text: "☝️",
        keywords: "point up one",
    },
    EmojiDef {
        cat: Category::Gestures,
        text: "👉",
        keywords: "point right",
    },
    EmojiDef {
        cat: Category::Gestures,
        text: "👈",
        keywords: "point left",
    },
    EmojiDef {
        cat: Category::Gestures,
        text: "🫡",
        keywords: "salute yes sir",
    },
    // Symbols
    EmojiDef {
        cat: Category::Symbols,
        text: "❤️",
        keywords: "heart red love",
    },
    EmojiDef {
        cat: Category::Symbols,
        text: "🔥",
        keywords: "fire hot lit",
    },
    EmojiDef {
        cat: Category::Symbols,
        text: "⭐",
        keywords: "star favorite",
    },
    EmojiDef {
        cat: Category::Symbols,
        text: "✨",
        keywords: "sparkle shine magic",
    },
    EmojiDef {
        cat: Category::Symbols,
        text: "✅",
        keywords: "check done yes ok",
    },
    EmojiDef {
        cat: Category::Symbols,
        text: "❌",
        keywords: "cross no error",
    },
    EmojiDef {
        cat: Category::Symbols,
        text: "⚠️",
        keywords: "warning alert",
    },
    EmojiDef {
        cat: Category::Symbols,
        text: "⚡",
        keywords: "lightning fast bolt",
    },
    EmojiDef {
        cat: Category::Symbols,
        text: "💯",
        keywords: "100 perfect",
    },
    EmojiDef {
        cat: Category::Symbols,
        text: "🚀",
        keywords: "rocket launch fast",
    },
    EmojiDef {
        cat: Category::Symbols,
        text: "🎉",
        keywords: "party confetti",
    },
    EmojiDef {
        cat: Category::Symbols,
        text: "💡",
        keywords: "idea bulb tip",
    },
    EmojiDef {
        cat: Category::Symbols,
        text: "📌",
        keywords: "pin",
    },
    EmojiDef {
        cat: Category::Symbols,
        text: "→",
        keywords: "arrow right",
    },
    EmojiDef {
        cat: Category::Symbols,
        text: "←",
        keywords: "arrow left",
    },
    EmojiDef {
        cat: Category::Symbols,
        text: "↑",
        keywords: "arrow up",
    },
    EmojiDef {
        cat: Category::Symbols,
        text: "↓",
        keywords: "arrow down",
    },
    EmojiDef {
        cat: Category::Symbols,
        text: "©",
        keywords: "copyright",
    },
    EmojiDef {
        cat: Category::Symbols,
        text: "™",
        keywords: "trademark",
    },
    EmojiDef {
        cat: Category::Symbols,
        text: "€",
        keywords: "euro money",
    },
    EmojiDef {
        cat: Category::Symbols,
        text: "£",
        keywords: "pound money",
    },
    EmojiDef {
        cat: Category::Symbols,
        text: "°",
        keywords: "degree temp",
    },
    EmojiDef {
        cat: Category::Symbols,
        text: "×",
        keywords: "multiply times",
    },
    EmojiDef {
        cat: Category::Symbols,
        text: "÷",
        keywords: "divide",
    },
    EmojiDef {
        cat: Category::Symbols,
        text: "±",
        keywords: "plus minus",
    },
    EmojiDef {
        cat: Category::Symbols,
        text: "•",
        keywords: "bullet dot",
    },
    EmojiDef {
        cat: Category::Symbols,
        text: "—",
        keywords: "em dash",
    },
    EmojiDef {
        cat: Category::Symbols,
        text: "✓",
        keywords: "check tick",
    },
    // Kaomoji
    EmojiDef {
        cat: Category::Kaomoji,
        text: "¯\\_(ツ)_/¯",
        keywords: "shrug idk",
    },
    EmojiDef {
        cat: Category::Kaomoji,
        text: "(╯°□°)╯︵ ┻━┻",
        keywords: "flip table rage",
    },
    EmojiDef {
        cat: Category::Kaomoji,
        text: "┬─┬ノ( º _ ºノ)",
        keywords: "put table back",
    },
    EmojiDef {
        cat: Category::Kaomoji,
        text: "(づ￣ ³￣)づ",
        keywords: "hug kiss",
    },
    EmojiDef {
        cat: Category::Kaomoji,
        text: "( •_•)>⌐■-■",
        keywords: "cool shades",
    },
    EmojiDef {
        cat: Category::Kaomoji,
        text: "( ͡° ͜ʖ ͡°)",
        keywords: "lenny smirk",
    },
    EmojiDef {
        cat: Category::Kaomoji,
        text: "(ಥ﹏ಥ)",
        keywords: "cry sad",
    },
    EmojiDef {
        cat: Category::Kaomoji,
        text: "٩(◕‿◕｡)۶",
        keywords: "happy yay",
    },
    EmojiDef {
        cat: Category::Kaomoji,
        text: "(¬‿¬)",
        keywords: "sly grin",
    },
    EmojiDef {
        cat: Category::Kaomoji,
        text: "ಠ_ಠ",
        keywords: "disapprove glare",
    },
];

pub struct EmojiPicker {
    cat: Category,
    search: String,
    pending_surrogate: Option<u16>,
    recent: Vec<String>,
    selected: usize,
    hover: Option<usize>,
    scroll: i32,
    max_scroll: i32,
    popup_hwnd: HWND,
    prev_hwnd: HWND,
    theme: Theme,
    d2d: Option<ID2D1Factory>,
    dwrite: Option<IDWriteFactory>,
    rt: Option<ID2D1HwndRenderTarget>,
    tab_rects: [(RECT, Category); 5],
    item_rects: Vec<(RECT, String)>,
}

static REGISTER_CLASS: OnceLock<()> = OnceLock::new();

fn popup_ptr(hwnd: HWND) -> Option<&'static mut EmojiPicker> {
    unsafe { (GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut EmojiPicker).as_mut() }
}

fn d2c(c: Color) -> D2D1_COLOR_F {
    D2D1_COLOR_F {
        r: c.r,
        g: c.g,
        b: c.b,
        a: c.a,
    }
}

fn send_unicode_text(text: &str) {
    let units: Vec<u16> = text.encode_utf16().collect();
    let mut inputs = Vec::with_capacity(units.len() * 2);
    for u in units {
        inputs.push(INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: VIRTUAL_KEY(0),
                    wScan: u,
                    dwFlags: KEYEVENTF_UNICODE,
                    ..Default::default()
                },
            },
        });
        inputs.push(INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: VIRTUAL_KEY(0),
                    wScan: u,
                    dwFlags: KEYEVENTF_UNICODE | KEYEVENTF_KEYUP,
                    ..Default::default()
                },
            },
        });
    }
    if !inputs.is_empty() {
        unsafe {
            let _ = SendInput(&inputs, std::mem::size_of::<INPUT>() as i32);
        }
    }
}

impl EmojiPicker {
    pub fn new(theme: Theme) -> Box<Self> {
        let d2d = unsafe {
            D2D1CreateFactory::<ID2D1Factory>(D2D1_FACTORY_TYPE_SINGLE_THREADED, None).ok()
        };
        let dwrite =
            unsafe { DWriteCreateFactory::<IDWriteFactory>(DWRITE_FACTORY_TYPE_SHARED).ok() };
        Box::new(EmojiPicker {
            cat: Category::Smileys,
            search: String::new(),
            pending_surrogate: None,
            recent: vec![
                "👍".into(),
                "😂".into(),
                "❤️".into(),
                "🔥".into(),
                "✨".into(),
            ],
            selected: 0,
            hover: None,
            scroll: 0,
            max_scroll: 0,
            popup_hwnd: HWND::default(),
            prev_hwnd: HWND::default(),
            theme,
            d2d,
            dwrite,
            rt: None,
            tab_rects: [(RECT::default(), Category::Recent); 5],
            item_rects: Vec::new(),
        })
    }

    pub fn set_theme(&mut self, theme: Theme) {
        self.theme = theme;
        if !self.popup_hwnd.0.is_null() {
            unsafe {
                let _ = InvalidateRect(Some(self.popup_hwnd), None, false);
            }
        }
    }

    pub fn shutdown(&mut self) {
        self.rt = None;
        if !self.popup_hwnd.0.is_null() {
            unsafe {
                SetWindowLongPtrW(self.popup_hwnd, GWLP_USERDATA, 0);
                let _ = DestroyWindow(self.popup_hwnd);
                self.popup_hwnd = HWND::default();
            }
        }
    }

    pub fn toggle_popup(&mut self, _owner_hwnd: HWND) {
        if !self.popup_hwnd.0.is_null() && unsafe { IsWindowVisible(self.popup_hwnd).as_bool() } {
            self.hide();
            return;
        }
        let fg = unsafe { GetForegroundWindow() };
        if fg != self.popup_hwnd {
            self.prev_hwnd = fg;
        }
        self.ensure_popup_window();
        if self.popup_hwnd.0.is_null() {
            return;
        }
        self.search.clear();
        self.pending_surrogate = None;
        self.selected = 0;
        self.hover = None;
        self.scroll = 0;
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

    fn ensure_popup_window(&mut self) {
        if !self.popup_hwnd.0.is_null() {
            return;
        }
        let class = w!("TExplorerEmojiPopup");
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
                w!("Emoji Picker"),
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

    fn visible_items(&self) -> Vec<String> {
        let q = self.search.trim().to_lowercase();
        if !q.is_empty() {
            return EMOJIS
                .iter()
                .filter(|e| e.keywords.contains(&q) || e.text.contains(&q))
                .map(|e| e.text.to_string())
                .collect();
        }
        if self.cat == Category::Recent {
            return self.recent.clone();
        }
        EMOJIS
            .iter()
            .filter(|e| e.cat == self.cat)
            .map(|e| e.text.to_string())
            .collect()
    }

    fn insert_emoji(&mut self, text: String) {
        self.recent.retain(|r| r != &text);
        self.recent.insert(0, text.clone());
        self.recent.truncate(24);
        let target = self.prev_hwnd;
        self.hide();
        unsafe {
            if !target.0.is_null() && IsWindow(Some(target)).as_bool() {
                let _ = SetForegroundWindow(target);
                std::thread::sleep(std::time::Duration::from_millis(30));
                if GetForegroundWindow() == target {
                    // Wait briefly if Win is still held down after Win+.
                    for _ in 0..6 {
                        if GetAsyncKeyState(VK_LWIN.0 as i32) >= 0
                            && GetAsyncKeyState(VK_RWIN.0 as i32) >= 0
                        {
                            break;
                        }
                        std::thread::sleep(std::time::Duration::from_millis(15));
                    }
                    send_unicode_text(&text);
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
        let chip_bg = if th.dark {
            rgba(255, 255, 255, 0.06)
        } else {
            rgba(0, 0, 0, 0.04)
        };
        let chip_hot = if th.dark {
            rgba(255, 255, 255, 0.16)
        } else {
            rgba(0, 0, 0, 0.10)
        };

        let make_fmt = |family: windows::core::PCWSTR, sz: f32, align: DWRITE_TEXT_ALIGNMENT| unsafe {
            let f = dwrite
                .CreateTextFormat(
                    family,
                    None,
                    DWRITE_FONT_WEIGHT_NORMAL,
                    DWRITE_FONT_STYLE_NORMAL,
                    DWRITE_FONT_STRETCH_NORMAL,
                    sz * s,
                    w!(""),
                )
                .ok();
            if let Some(ref f) = f {
                let _ = f.SetTextAlignment(align);
                let _ = f.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER);
                let _ = f.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP);
            }
            f
        };

        let fmt_ui = make_fmt(w!("Segoe UI"), 12.0, DWRITE_TEXT_ALIGNMENT_LEADING);
        let fmt_tab = make_fmt(w!("Segoe UI"), 11.0, DWRITE_TEXT_ALIGNMENT_CENTER);
        let fmt_emoji = make_fmt(w!("Segoe UI Emoji"), 22.0, DWRITE_TEXT_ALIGNMENT_CENTER);
        let fmt_kao = make_fmt(w!("Segoe UI"), 12.5, DWRITE_TEXT_ALIGNMENT_CENTER);

        unsafe {
            let Ok(brush) = rt.CreateSolidColorBrush(&d2c(th.text), None) else {
                return;
            };
            rt.BeginDraw();
            rt.Clear(Some(&d2c(bg)));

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

            // Search box
            let pad = 12.0 * s;
            let sr = D2D_RECT_F {
                left: pad,
                top: 12.0 * s,
                right: wf - pad,
                bottom: 42.0 * s,
            };
            brush.SetColor(&d2c(chip_bg));
            rt.FillRoundedRectangle(
                &D2D1_ROUNDED_RECT {
                    rect: sr,
                    radiusX: 6.0 * s,
                    radiusY: 6.0 * s,
                },
                &brush,
            );
            brush.SetColor(&d2c(th.accent.with_alpha(0.6)));
            rt.DrawRoundedRectangle(
                &D2D1_ROUNDED_RECT {
                    rect: sr,
                    radiusX: 6.0 * s,
                    radiusY: 6.0 * s,
                },
                &brush,
                1.0 * s,
                None,
            );
            if let Some(ref f) = fmt_ui {
                let txt = if self.search.is_empty() {
                    "Type to search emojis..."
                } else {
                    &self.search
                };
                brush.SetColor(&d2c(if self.search.is_empty() {
                    th.text_dim
                } else {
                    th.text
                }));
                rt.DrawText(
                    &txt.encode_utf16().collect::<Vec<_>>(),
                    f,
                    &D2D_RECT_F {
                        left: sr.left + 10.0 * s,
                        top: sr.top,
                        right: sr.right - 10.0 * s,
                        bottom: sr.bottom,
                    },
                    &brush,
                    D2D1_DRAW_TEXT_OPTIONS_CLIP,
                    DWRITE_MEASURING_MODE_NATURAL,
                );
            }

            // Category tabs
            let cats = [
                (Category::Recent, "Recent"),
                (Category::Smileys, "Smileys"),
                (Category::Gestures, "Hands"),
                (Category::Symbols, "Symbols"),
                (Category::Kaomoji, "Kaomoji"),
            ];
            let tw = (wf - pad * 2.0 - 4.0 * 4.0 * s) / 5.0;
            let mut tx = pad;
            let ty = 50.0 * s;
            for (i, (c, lbl)) in cats.into_iter().enumerate() {
                let tr = D2D_RECT_F {
                    left: tx,
                    top: ty,
                    right: tx + tw,
                    bottom: ty + 26.0 * s,
                };
                self.tab_rects[i] = (
                    RECT {
                        left: tr.left as i32,
                        top: tr.top as i32,
                        right: tr.right as i32,
                        bottom: tr.bottom as i32,
                    },
                    c,
                );
                let active = self.search.is_empty() && self.cat == c;
                brush.SetColor(&d2c(if active { th.accent } else { chip_bg }));
                rt.FillRoundedRectangle(
                    &D2D1_ROUNDED_RECT {
                        rect: tr,
                        radiusX: 4.0 * s,
                        radiusY: 4.0 * s,
                    },
                    &brush,
                );
                if let Some(ref f) = fmt_tab {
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
                tx += tw + 4.0 * s;
            }

            // Emoji grid
            let grid_top = 86.0 * s;
            let grid_bottom = hf - 10.0 * s;
            rt.PushAxisAlignedClip(
                &D2D_RECT_F {
                    left: 0.0,
                    top: grid_top,
                    right: wf,
                    bottom: grid_bottom,
                },
                D2D1_ANTIALIAS_MODE_ALIASED,
            );

            self.item_rects.clear();
            let items = self.visible_items();
            let is_kao = self.search.is_empty() && self.cat == Category::Kaomoji;
            let cols = if is_kao { 2usize } else { 7usize };
            let gap = 4.0 * s;
            let cell_w = (wf - pad * 2.0 - gap * (cols as f32 - 1.0)) / cols as f32;
            let cell_h = if is_kao { 40.0 * s } else { 44.0 * s };
            let rows = items.len().div_ceil(cols);
            let total_h = rows as f32 * (cell_h + gap);
            let view_h = (grid_bottom - grid_top).max(1.0);
            self.max_scroll = ((total_h - view_h).max(0.0) / s).ceil() as i32;
            self.scroll = self.scroll.clamp(0, self.max_scroll);

            for (i, text) in items.into_iter().enumerate() {
                let row = i / cols;
                let col = i % cols;
                let x = pad + col as f32 * (cell_w + gap);
                let y = grid_top + row as f32 * (cell_h + gap) - self.scroll as f32 * s;
                let cell = D2D_RECT_F {
                    left: x,
                    top: y,
                    right: x + cell_w,
                    bottom: y + cell_h,
                };
                if cell.bottom < grid_top || cell.top > grid_bottom {
                    continue;
                }
                let hot = self.hover == Some(i) || self.selected == i;
                if hot {
                    brush.SetColor(&d2c(chip_hot));
                    rt.FillRoundedRectangle(
                        &D2D1_ROUNDED_RECT {
                            rect: cell,
                            radiusX: 6.0 * s,
                            radiusY: 6.0 * s,
                        },
                        &brush,
                    );
                }
                let fmt = if is_kao { &fmt_kao } else { &fmt_emoji };
                if let Some(ref f) = fmt {
                    brush.SetColor(&d2c(th.text));
                    rt.DrawText(
                        &text.encode_utf16().collect::<Vec<_>>(),
                        f,
                        &cell,
                        &brush,
                        D2D1_DRAW_TEXT_OPTIONS_CLIP | D2D1_DRAW_TEXT_OPTIONS_ENABLE_COLOR_FONT,
                        DWRITE_MEASURING_MODE_NATURAL,
                    );
                }
                self.item_rects.push((
                    RECT {
                        left: cell.left as i32,
                        top: cell.top as i32,
                        right: cell.right as i32,
                        bottom: cell.bottom as i32,
                    },
                    text,
                ));
            }

            rt.PopAxisAlignedClip();
            if rt.EndDraw(None, None).is_err() {
                self.rt = None;
            }
        }
    }
}

impl Drop for EmojiPicker {
    fn drop(&mut self) {
        self.shutdown();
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
    let Some(ep) = popup_ptr(hwnd) else {
        return DefWindowProcW(hwnd, msg, wparam, lparam);
    };
    match msg {
        WM_PAINT => {
            let _ = ValidateRect(Some(hwnd), None);
            ep.paint(hwnd);
            LRESULT(0)
        }
        WM_ERASEBKGND => LRESULT(1),
        WM_ACTIVATE => {
            if (wparam.0 & 0xffff) as u32 == WA_INACTIVE {
                ep.hide();
            }
            LRESULT(0)
        }
        WM_MOUSEWHEEL => {
            let d = ((wparam.0 >> 16) & 0xffff) as i16;
            ep.scroll = (ep.scroll - (d as i32 / 120) * 44).clamp(0, ep.max_scroll);
            let _ = InvalidateRect(Some(hwnd), None, false);
            LRESULT(0)
        }
        WM_MOUSEMOVE => {
            let x = (lparam.0 & 0xffff) as i16 as i32;
            let y = ((lparam.0 >> 16) & 0xffff) as i16 as i32;
            let next = ep.item_rects.iter().position(|(r, _)| pt_in(r, x, y));
            if next != ep.hover {
                ep.hover = next;
                let _ = InvalidateRect(Some(hwnd), None, false);
            }
            LRESULT(0)
        }
        WM_LBUTTONDOWN => {
            let x = (lparam.0 & 0xffff) as i16 as i32;
            let y = ((lparam.0 >> 16) & 0xffff) as i16 as i32;
            for &(ref r, c) in &ep.tab_rects {
                if pt_in(r, x, y) {
                    ep.cat = c;
                    ep.search.clear();
                    ep.pending_surrogate = None;
                    ep.selected = 0;
                    ep.scroll = 0;
                    let _ = InvalidateRect(Some(hwnd), None, false);
                    return LRESULT(0);
                }
            }
            for (r, txt) in ep.item_rects.clone() {
                if pt_in(&r, x, y) {
                    ep.insert_emoji(txt);
                    return LRESULT(0);
                }
            }
            LRESULT(0)
        }
        WM_CHAR => {
            let u = wparam.0 as u16;
            if (0xD800..=0xDBFF).contains(&u) {
                ep.pending_surrogate = Some(u);
                return LRESULT(0);
            }
            if (0xDC00..=0xDFFF).contains(&u) {
                if let Some(hi) = ep.pending_surrogate.take() {
                    if let Some(Ok(ch)) = char::decode_utf16([hi, u]).next() {
                        if !ch.is_control() && ep.search.len() < 128 {
                            ep.search.push(ch);
                            ep.selected = 0;
                            ep.scroll = 0;
                            let _ = InvalidateRect(Some(hwnd), None, false);
                        }
                    }
                }
                return LRESULT(0);
            }
            ep.pending_surrogate = None;
            if u == 8 {
                ep.search.pop();
                ep.selected = 0;
                ep.scroll = 0;
                let _ = InvalidateRect(Some(hwnd), None, false);
            } else if let Some(ch) = char::from_u32(u as u32) {
                if !ch.is_control() && ep.search.len() < 128 {
                    ep.search.push(ch);
                    ep.selected = 0;
                    ep.scroll = 0;
                    let _ = InvalidateRect(Some(hwnd), None, false);
                }
            }
            LRESULT(0)
        }
        WM_KEYDOWN => {
            let vk = wparam.0 as u32;
            let items = ep.visible_items();
            let cols = if ep.search.is_empty() && ep.cat == Category::Kaomoji {
                2
            } else {
                7
            };
            match vk {
                0x1B => ep.hide(),
                0x25 => {
                    ep.selected = ep.selected.saturating_sub(1);
                    let _ = InvalidateRect(Some(hwnd), None, false);
                }
                0x27 => {
                    if !items.is_empty() {
                        ep.selected = (ep.selected + 1).min(items.len() - 1);
                        let _ = InvalidateRect(Some(hwnd), None, false);
                    }
                }
                0x26 => {
                    ep.selected = ep.selected.saturating_sub(cols);
                    let _ = InvalidateRect(Some(hwnd), None, false);
                }
                0x28 => {
                    if !items.is_empty() {
                        ep.selected = (ep.selected + cols).min(items.len() - 1);
                        let _ = InvalidateRect(Some(hwnd), None, false);
                    }
                }
                0x0D => {
                    if let Some(txt) = items.get(ep.selected).cloned() {
                        ep.insert_emoji(txt);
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
