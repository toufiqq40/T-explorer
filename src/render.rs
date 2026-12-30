//! Direct2D / DirectWrite backend for [`Scene`]. The render target runs at 96 DPI so one unit is one
//! physical pixel; the scene (in DIPs) is drawn under a scale transform.

use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::Arc;

use windows::core::{w, Interface, Result, BOOL, PCWSTR};
use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::Graphics::Direct2D::Common::*;
use windows::Win32::Graphics::Direct2D::*;
use windows::Win32::Graphics::DirectWrite::*;
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::Win32::UI::WindowsAndMessaging::GetClientRect;
use windows_numerics::Matrix3x2;

use crate::scene::{Align, Bitmap, Cmd, Color, Font, ImageKey, Measure, Rect, Scene};

struct Target {
    rt: ID2D1HwndRenderTarget,
    dc: Option<ID2D1DeviceContext>,
    brush: ID2D1SolidColorBrush,
}

pub struct Gfx {
    factory: ID2D1Factory1,
    dwrite: IDWriteFactory,
    target: Option<Target>,
    formats: RefCell<HashMap<(Font, Align, bool, u32), IDWriteTextFormat>>,
    widths: RefCell<HashMap<(String, Font), f32>>,
    bitmaps: HashMap<ImageKey, (ID2D1Bitmap, u64)>,
    frame: u64,
    icon_family: PCWSTR,
    mono_family: PCWSTR,
    text_scale: f32,
    dpi_scale: f32,
    /// True when running on software/CPU fallback because GPU was busy or unavailable.
    using_software: bool,
    gpu_retry_after: Option<std::time::Instant>,
}

fn d2c(c: Color) -> D2D1_COLOR_F {
    D2D1_COLOR_F {
        r: c.r,
        g: c.g,
        b: c.b,
        a: c.a,
    }
}

fn d2r(r: Rect, s: f32) -> D2D_RECT_F {
    D2D_RECT_F {
        left: r.l * s,
        top: r.t * s,
        right: r.r * s,
        bottom: r.b * s,
    }
}

fn utf16(s: &str) -> Vec<u16> {
    s.encode_utf16().collect()
}

/// Segoe Fluent Icons ships with Windows 11; Windows 10 has Segoe MDL2 Assets with the same code points.
fn icon_family(dwrite: &IDWriteFactory) -> PCWSTR {
    unsafe {
        let mut fonts = None;
        let (mut index, mut exists) = (0u32, BOOL(0));
        if dwrite.GetSystemFontCollection(&mut fonts, false).is_ok() {
            if let Some(fonts) = fonts {
                let _ = fonts.FindFamilyName(w!("Segoe Fluent Icons"), &mut index, &mut exists);
            }
        }
        if exists.as_bool() {
            w!("Segoe Fluent Icons")
        } else {
            w!("Segoe MDL2 Assets")
        }
    }
}

impl Gfx {
    pub fn new() -> Result<Self> {
        unsafe {
            let factory: ID2D1Factory1 =
                D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None)?;
            let dwrite: IDWriteFactory = DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED)?;
            let icon_family = icon_family(&dwrite);
            let mono_family = mono_family(&dwrite);
            Ok(Gfx {
                factory,
                dwrite,
                target: None,
                formats: RefCell::new(HashMap::new()),
                widths: RefCell::new(HashMap::new()),
                bitmaps: HashMap::new(),
                frame: 0,
                icon_family,
                mono_family,
                text_scale: 1.0,
                dpi_scale: 1.0,
                using_software: false,
                gpu_retry_after: None,
            })
        }
    }

    pub fn set_dpi_scale(&mut self, s: f32) {
        let s = s.clamp(0.75, 4.0);
        if (s - self.dpi_scale).abs() > 0.001 {
            self.dpi_scale = s;
            self.widths.borrow_mut().clear();
        }
    }

    pub fn set_text_scale(&mut self, s: f32) {
        let s = s.clamp(1.0, 2.25);
        if (s - self.text_scale).abs() > 0.001 {
            self.text_scale = s;
            self.formats.borrow_mut().clear();
            self.widths.borrow_mut().clear();
        }
    }

    fn format(
        &self,
        font: Font,
        align: Align,
        wrap: bool,
        pixel_scale: f32,
    ) -> Option<IDWriteTextFormat> {
        let key_scale = (pixel_scale * 100.0).round() as u32;
        if let Some(f) = self.formats.borrow().get(&(font, align, wrap, key_scale)) {
            return Some(f.clone());
        }
        let ts = self.text_scale;
        let (family, weight, base_size) = match font {
            Font::Ui => (w!("Segoe UI"), DWRITE_FONT_WEIGHT_NORMAL, 12.0 * ts),
            Font::UiSemibold => (w!("Segoe UI"), DWRITE_FONT_WEIGHT_SEMI_BOLD, 12.0 * ts),
            Font::Small => (
                w!("Segoe UI"),
                DWRITE_FONT_WEIGHT_NORMAL,
                11.5 * ts.max(1.0),
            ),
            Font::Icon16 => (self.icon_family, DWRITE_FONT_WEIGHT_NORMAL, 16.0),
            Font::Icon14 => (self.icon_family, DWRITE_FONT_WEIGHT_NORMAL, 14.0),
            Font::Mono => (self.mono_family, DWRITE_FONT_WEIGHT_NORMAL, 12.0),
            Font::Icon12 => (self.icon_family, DWRITE_FONT_WEIGHT_NORMAL, 12.0),
            Font::Icon10 => (self.icon_family, DWRITE_FONT_WEIGHT_NORMAL, 10.0),
            Font::Icon8 => (self.icon_family, DWRITE_FONT_WEIGHT_NORMAL, 8.0),
        };
        let size = base_size * pixel_scale;
        unsafe {
            let f = self
                .dwrite
                .CreateTextFormat(
                    family,
                    None,
                    weight,
                    DWRITE_FONT_STYLE_NORMAL,
                    DWRITE_FONT_STRETCH_NORMAL,
                    size,
                    w!(""),
                )
                .ok()?;
            let _ = f.SetTextAlignment(match align {
                Align::Left => DWRITE_TEXT_ALIGNMENT_LEADING,
                Align::Center => DWRITE_TEXT_ALIGNMENT_CENTER,
                Align::Right => DWRITE_TEXT_ALIGNMENT_TRAILING,
            });
            if wrap {
                let _ = f.SetWordWrapping(DWRITE_WORD_WRAPPING_EMERGENCY_BREAK);
                let _ = f.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_NEAR);
            } else {
                let _ = f.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP);
                let _ = f.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER);
            }
            if let Ok(ellipsis) = self.dwrite.CreateEllipsisTrimmingSign(&f) {
                let trimming = DWRITE_TRIMMING {
                    granularity: DWRITE_TRIMMING_GRANULARITY_CHARACTER,
                    delimiter: 0,
                    delimiterCount: 0,
                };
                let _ = f.SetTrimming(&trimming, &ellipsis);
            }
            self.formats
                .borrow_mut()
                .insert((font, align, wrap, key_scale), f.clone());
            Some(f)
        }
    }

    pub fn ensure_target(&mut self, hwnd: HWND) -> Result<()> {
        if self.using_software {
            if let Some(at) = self.gpu_retry_after {
                if std::time::Instant::now() >= at {
                    // Retry hardware GPU periodically once it may be free again.
                    self.target = None;
                    self.using_software = false;
                    self.gpu_retry_after = None;
                }
            }
        }
        if self.target.is_some() {
            return Ok(());
        }
        unsafe {
            let mut rc = RECT::default();
            GetClientRect(hwnd, &mut rc)?;
            let hprops = D2D1_HWND_RENDER_TARGET_PROPERTIES {
                hwnd,
                pixelSize: D2D_SIZE_U {
                    width: rc.right.max(1) as u32,
                    height: rc.bottom.max(1) as u32,
                },
                presentOptions: D2D1_PRESENT_OPTIONS_IMMEDIATELY,
            };
            // Prefer GPU hardware acceleration; automatically fall back to CPU (WARP) if GPU is busy/unavailable.
            let hw_props = D2D1_RENDER_TARGET_PROPERTIES {
                r#type: D2D1_RENDER_TARGET_TYPE_HARDWARE,
                pixelFormat: D2D1_PIXEL_FORMAT {
                    format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
                },
                dpiX: 96.0,
                dpiY: 96.0,
                ..Default::default()
            };
            let rt = match self.factory.CreateHwndRenderTarget(&hw_props, &hprops) {
                Ok(hw) => {
                    self.using_software = false;
                    self.gpu_retry_after = None;
                    hw
                }
                Err(_) => {
                    let sw_props = D2D1_RENDER_TARGET_PROPERTIES {
                        r#type: D2D1_RENDER_TARGET_TYPE_SOFTWARE,
                        ..hw_props
                    };
                    self.using_software = true;
                    self.gpu_retry_after =
                        Some(std::time::Instant::now() + std::time::Duration::from_secs(15));
                    self.factory.CreateHwndRenderTarget(&sw_props, &hprops)?
                }
            };
            // Default to ClearType for crisp native Windows text sharpness on opaque surfaces.
            rt.SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_CLEARTYPE);
            let brush = rt.CreateSolidColorBrush(&d2c(Color::default()), None)?;
            let dc = rt.cast::<ID2D1DeviceContext>().ok();
            self.bitmaps.clear();
            self.target = Some(Target { rt, dc, brush });
        }
        Ok(())
    }

    /// Drops stale GPU-side textures when the window goes idle or is minimized.
    pub fn trim_bitmaps(&mut self) {
        let f = self.frame;
        self.bitmaps
            .retain(|_, (_, used)| f.saturating_sub(*used) < 4);
    }

    pub fn resize(&mut self, w: u32, h: u32) {
        if let Some(t) = &self.target {
            let size = D2D_SIZE_U {
                width: w.max(1),
                height: h.max(1),
            };
            if unsafe { t.rt.Resize(&size) }.is_err() {
                self.target = None;
            }
        }
    }

    fn bitmap(
        &mut self,
        key: ImageKey,
        provider: &dyn Fn(&ImageKey) -> Option<Arc<Bitmap>>,
    ) -> Option<ID2D1Bitmap> {
        let frame = self.frame;
        if let Some((b, used)) = self.bitmaps.get_mut(&key) {
            *used = frame;
            return Some(b.clone());
        }
        let src = provider(&key)?;
        if src.w == 0 || src.h == 0 || src.w > 16384 || src.h > 16384 {
            return None;
        }
        let stride = src.w.checked_mul(4)?;
        let need = (stride as usize).checked_mul(src.h as usize)?;
        if src.data.len() < need {
            return None;
        }
        let t = self.target.as_ref()?;
        // Always upload with D2D1_ALPHA_MODE_PREMULTIPLIED (universally safe across GPU & WARP
        // drivers; opaque thumbnails already have alpha = 255 on every pixel).
        let props = D2D1_BITMAP_PROPERTIES {
            pixelFormat: D2D1_PIXEL_FORMAT {
                format: DXGI_FORMAT_B8G8R8A8_UNORM,
                alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
            },
            dpiX: 96.0,
            dpiY: 96.0,
        };
        let bmp = unsafe {
            t.rt.CreateBitmap(
                D2D_SIZE_U {
                    width: src.w,
                    height: src.h,
                },
                Some(src.data.as_ptr() as _),
                stride,
                &props,
            )
            .ok()?
        };
        self.bitmaps.insert(key, (bmp.clone(), frame));
        Some(bmp)
    }

    /// Draws a frame. `clear` is the background (transparent to show the Mica backdrop).
    /// Returns false if the device was lost (the caller should repaint).
    pub fn draw(
        &mut self,
        hwnd: HWND,
        scene: &Scene,
        scale: f32,
        clear: Color,
        provider: &dyn Fn(&ImageKey) -> Option<Arc<Bitmap>>,
    ) -> bool {
        if self.ensure_target(hwnd).is_err() {
            return false;
        }
        self.frame += 1;
        // Evict GPU bitmaps aggressively to keep idle RAM/VRAM super low.
        if self.bitmaps.len() > 256 {
            let f = self.frame;
            self.bitmaps
                .retain(|_, (_, used)| f.saturating_sub(*used) < 25);
        }
        self.set_dpi_scale(scale);
        let s = scale;
        let has_transparency = clear.a < 0.99;
        let Some(t) = self.target.as_ref() else {
            return false;
        };
        unsafe {
            t.rt.BeginDraw();
            t.rt.SetTransform(&Matrix3x2::identity());
            t.rt.Clear(Some(&d2c(clear)));
            t.rt.SetTextAntialiasMode(if has_transparency {
                D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE
            } else {
                D2D1_TEXT_ANTIALIAS_MODE_CLEARTYPE
            });
        }
        for cmd in &scene.cmds {
            match cmd {
                Cmd::Image { r, key, opacity } => {
                    if let Some(bmp) = self.bitmap(*key, provider) {
                        if let Some(t) = self.target.as_ref() {
                            draw_bitmap(t, &bmp, *r, s, *opacity);
                        }
                    }
                }
                Cmd::ImageCrop {
                    r,
                    key,
                    opacity,
                    radius,
                } => {
                    if let Some(bmp) = self.bitmap(*key, provider) {
                        if let Some(t) = self.target.as_ref() {
                            draw_bitmap_crop(t, &bmp, *r, s, *opacity, *radius);
                        }
                    }
                }
                Cmd::Text {
                    r,
                    s: text,
                    font,
                    color,
                    align,
                    wrap,
                } => {
                    if let Some(fmt) = self.format(*font, *align, *wrap, s) {
                        if let Some(t) = self.target.as_ref() {
                            unsafe {
                                // ClearType on opaque surfaces below tab bar; grayscale only on transparent Mica strip.
                                if has_transparency {
                                    let aa = if r.t >= 39.0 {
                                        D2D1_TEXT_ANTIALIAS_MODE_CLEARTYPE
                                    } else {
                                        D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE
                                    };
                                    t.rt.SetTextAntialiasMode(aa);
                                }
                                t.brush.SetColor(&d2c(*color));
                                // Keep fractional sub-pixel Y during 144Hz smooth scrolling to avoid 1px row judder.
                                // Use left + ceil(width) for single-line text so rounding can never shrink a rect
                                // by 1px and trigger premature ellipsis trimming (e.g. "OS (C:)" -> "OS (...").
                                let rl = (r.l * s).round();
                                let rr = D2D_RECT_F {
                                    left: rl,
                                    top: r.t * s,
                                    right: if *wrap {
                                        (r.r * s).round()
                                    } else {
                                        rl + ((r.r - r.l) * s).ceil()
                                    },
                                    bottom: r.b * s,
                                };
                                t.rt.DrawText(
                                    &utf16(text),
                                    &fmt,
                                    &rr,
                                    &t.brush,
                                    D2D1_DRAW_TEXT_OPTIONS_CLIP
                                        | D2D1_DRAW_TEXT_OPTIONS_ENABLE_COLOR_FONT,
                                    DWRITE_MEASURING_MODE_NATURAL,
                                );
                            }
                        }
                    }
                }
                _ => {
                    if let Some(t) = self.target.as_ref() {
                        draw_simple(t, cmd, s);
                    }
                }
            }
        }
        let Some(t) = self.target.as_ref() else {
            return false;
        };
        if unsafe { t.rt.EndDraw(None, None) }.is_err() {
            // GPU device lost or saturated: fall back cleanly to CPU/WARP until next retry.
            self.target = None;
            if !self.using_software {
                self.using_software = true;
                self.gpu_retry_after =
                    Some(std::time::Instant::now() + std::time::Duration::from_secs(10));
            }
            return false;
        }
        true
    }
}

fn draw_bitmap(t: &Target, bmp: &ID2D1Bitmap, r: Rect, s: f32, opacity: f32) {
    unsafe {
        let size = bmp.GetPixelSize();
        if size.width == 0 || size.height == 0 {
            return;
        }
        let (bw, bh) = (size.width as f32, size.height as f32);
        let (rw, rh) = (r.w() * s, r.h() * s);
        if !rw.is_finite() || !rh.is_finite() || rw <= 0.0 || rh <= 0.0 {
            return;
        }
        let k = (rw / bw).min(rh / bh);
        let (dw, dh) = (bw * k, bh * k);
        let x = r.l * s + (rw - dw) * 0.5;
        let y = r.t * s + (rh - dh) * 0.5;
        let dest = D2D_RECT_F {
            left: x,
            top: y,
            right: x + dw,
            bottom: y + dh,
        };
        if let Some(dc) = &t.dc {
            let mode = if (dw - bw).abs() < 0.5 && (dh - bh).abs() < 0.5 {
                D2D1_INTERPOLATION_MODE_NEAREST_NEIGHBOR
            } else if k < 0.75 {
                D2D1_INTERPOLATION_MODE_HIGH_QUALITY_CUBIC
            } else {
                D2D1_INTERPOLATION_MODE_LINEAR
            };
            dc.DrawBitmap(bmp, Some(&dest), opacity, mode, None, None);
        } else {
            t.rt.DrawBitmap(
                bmp,
                Some(&dest),
                opacity,
                D2D1_BITMAP_INTERPOLATION_MODE_LINEAR,
                None,
            );
        }
    }
}

/// Center-cropped ("cover") bitmap draw for Gallery tiles.
/// Uses direct `ID2D1RenderTarget::DrawBitmap` with `PushAxisAlignedClip` — zero `CreateBitmapBrush`,
/// zero `PushLayer`, zero driver layer/cubic-sampler bugs that cause black or solid-color tiles.
fn draw_bitmap_crop(t: &Target, bmp: &ID2D1Bitmap, r: Rect, s: f32, opacity: f32, _radius: f32) {
    unsafe {
        let size = bmp.GetPixelSize();
        if size.width == 0 || size.height == 0 {
            return;
        }
        let (bw, bh) = (size.width as f32, size.height as f32);
        let dest = D2D_RECT_F {
            left: (r.l * s).round(),
            top: (r.t * s).round(),
            right: (r.r * s).round(),
            bottom: (r.b * s).round(),
        };
        let (rw, rh) = (dest.right - dest.left, dest.bottom - dest.top);
        if !rw.is_finite() || !rh.is_finite() || rw <= 0.0 || rh <= 0.0 {
            return;
        }
        let scale = (rw / bw).max(rh / bh);
        let sw = (rw / scale).min(bw);
        let sh = (rh / scale).min(bh);
        let sx = ((bw - sw) * 0.5).max(0.0);
        let sy = ((bh - sh) * 0.5).max(0.0);
        let src = D2D_RECT_F {
            left: sx,
            top: sy,
            right: (sx + sw).min(bw),
            bottom: (sy + sh).min(bh),
        };
        t.rt.PushAxisAlignedClip(&dest, D2D1_ANTIALIAS_MODE_ALIASED);
        t.rt.DrawBitmap(
            bmp,
            Some(&dest),
            opacity,
            D2D1_BITMAP_INTERPOLATION_MODE_LINEAR,
            Some(&src),
        );
        t.rt.PopAxisAlignedClip();
    }
}

fn draw_simple(t: &Target, cmd: &Cmd, s: f32) {
    unsafe {
        match cmd {
            Cmd::Fill(r, c) => {
                t.brush.SetColor(&d2c(*c));
                t.rt.FillRectangle(&d2r(*r, s), &t.brush);
            }
            Cmd::Round(r, rad, c) => {
                t.brush.SetColor(&d2c(*c));
                let rr = D2D1_ROUNDED_RECT {
                    rect: d2r(*r, s),
                    radiusX: rad * s,
                    radiusY: rad * s,
                };
                t.rt.FillRoundedRectangle(&rr, &t.brush);
            }
            Cmd::Stroke(r, rad, width, c) => {
                t.brush.SetColor(&d2c(*c));
                // Inset by half the stroke so the outline stays inside the rect (crisp at 1px).
                let hw = (width * s).max(1.0) / 2.0;
                let mut rect = d2r(*r, s);
                rect.left = rect.left.round() + hw;
                rect.top = rect.top.round() + hw;
                rect.right = rect.right.round() - hw;
                rect.bottom = rect.bottom.round() - hw;
                if rect.right <= rect.left || rect.bottom <= rect.top {
                    return;
                }
                let rr = D2D1_ROUNDED_RECT {
                    rect,
                    radiusX: rad * s,
                    radiusY: rad * s,
                };
                t.rt.DrawRoundedRectangle(&rr, &t.brush, (width * s).max(1.0), None);
            }
            Cmd::Line(x0, y0, x1, y1, w, c) => {
                t.brush.SetColor(&d2c(*c));
                let lw = (w * s).max(1.0).round();
                // Snap axis-aligned 1px hairlines to half-pixel centers so lines never blur.
                let (mut px0, mut py0, mut px1, mut py1) = (x0 * s, y0 * s, x1 * s, y1 * s);
                if (px0 - px1).abs() < 0.01 && lw == 1.0 {
                    let sx = px0.floor() + 0.5;
                    px0 = sx;
                    px1 = sx;
                }
                if (py0 - py1).abs() < 0.01 && lw == 1.0 {
                    let sy = py0.floor() + 0.5;
                    py0 = sy;
                    py1 = sy;
                }
                let p0 = windows_numerics::Vector2 { X: px0, Y: py0 };
                let p1 = windows_numerics::Vector2 { X: px1, Y: py1 };
                t.rt.DrawLine(p0, p1, &t.brush, lw, None);
            }
            Cmd::PushClip(r) => {
                let mut rr = d2r(*r, s);
                rr.left = rr.left.round();
                rr.top = rr.top.round();
                rr.right = rr.right.round();
                rr.bottom = rr.bottom.round();
                t.rt.PushAxisAlignedClip(&rr, D2D1_ANTIALIAS_MODE_ALIASED);
            }
            Cmd::PopClip => t.rt.PopAxisAlignedClip(),
            _ => {}
        }
    }
}

impl Measure for Gfx {
    fn text_width(&self, s: &str, font: Font) -> f32 {
        if s.is_empty() {
            return 0.0;
        }
        let key = (s.to_string(), font);
        if let Some(w) = self.widths.borrow().get(&key) {
            return *w;
        }
        let scale = self.dpi_scale.max(0.75);
        let Some(fmt) = self.format(font, Align::Left, false, scale) else {
            return 0.0;
        };
        let w = unsafe {
            match self
                .dwrite
                .CreateTextLayout(&utf16(s), &fmt, 100_000.0, 1000.0)
            {
                Ok(layout) => {
                    let mut m = DWRITE_TEXT_METRICS::default();
                    let _ = layout.GetMetrics(&mut m);
                    (m.widthIncludingTrailingWhitespace / scale).ceil()
                }
                Err(_) => 0.0,
            }
        };
        let mut cache = self.widths.borrow_mut();
        if cache.len() > 20_000 {
            cache.clear();
        }
        cache.insert(key, w);
        w
    }
}

/// Cascadia Mono (Windows 11 / Terminal) when installed, else Consolas.
fn mono_family(dwrite: &IDWriteFactory) -> PCWSTR {
    unsafe {
        let mut fonts = None;
        let (mut index, mut exists) = (0u32, BOOL(0));
        if dwrite.GetSystemFontCollection(&mut fonts, false).is_ok() {
            if let Some(fonts) = fonts {
                let _ = fonts.FindFamilyName(w!("Cascadia Mono"), &mut index, &mut exists);
            }
        }
        if exists.as_bool() {
            w!("Cascadia Mono")
        } else {
            w!("Consolas")
        }
    }
}
