//! Renderer-agnostic display list.
//!
//! The UI never talks to Direct2D directly: every frame it fills a [`Scene`] with simple drawing
//! commands in DIPs. The native backend (`render.rs`) replays the scene with Direct2D; a future web
//! backend can serialize the same commands to a `<canvas>` client (see docs/ARCHITECTURE.md).
//! Images are referenced by [`ImageKey`] so a remote client only has to receive each bitmap once.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

#[derive(Clone, Copy, Debug, PartialEq, Default)]
pub struct Color {
    pub r: f32,
    pub g: f32,
    pub b: f32,
    pub a: f32,
}

pub const fn rgba(r: u8, g: u8, b: u8, a: f32) -> Color {
    Color {
        r: r as f32 / 255.0,
        g: g as f32 / 255.0,
        b: b as f32 / 255.0,
        a,
    }
}

impl Color {
    pub fn with_alpha(self, a: f32) -> Color {
        Color {
            a: self.a * a,
            ..self
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Default)]
pub struct Rect {
    pub l: f32,
    pub t: f32,
    pub r: f32,
    pub b: f32,
}

impl Rect {
    pub const fn new(l: f32, t: f32, r: f32, b: f32) -> Rect {
        Rect { l, t, r, b }
    }
    pub fn xywh(x: f32, y: f32, w: f32, h: f32) -> Rect {
        Rect::new(x, y, x + w, y + h)
    }
    pub fn w(&self) -> f32 {
        self.r - self.l
    }
    pub fn h(&self) -> f32 {
        self.b - self.t
    }
    pub fn cx(&self) -> f32 {
        (self.l + self.r) * 0.5
    }
    pub fn cy(&self) -> f32 {
        (self.t + self.b) * 0.5
    }
    pub fn contains(&self, x: f32, y: f32) -> bool {
        x >= self.l && x < self.r && y >= self.t && y < self.b
    }
    pub fn inset(&self, dx: f32, dy: f32) -> Rect {
        Rect::new(self.l + dx, self.t + dy, self.r - dx, self.b - dy)
    }
    pub fn offset(&self, dx: f32, dy: f32) -> Rect {
        Rect::new(self.l + dx, self.t + dy, self.r + dx, self.b + dy)
    }
    /// The overlapping part of two rects (may be empty: check with `is_empty`).
    pub fn intersect(&self, o: &Rect) -> Rect {
        Rect::new(
            self.l.max(o.l),
            self.t.max(o.t),
            self.r.min(o.r),
            self.b.min(o.b),
        )
    }
    pub fn is_empty(&self) -> bool {
        self.r <= self.l || self.b <= self.t
    }
    pub fn intersects(&self, o: &Rect) -> bool {
        self.l < o.r && o.l < self.r && self.t < o.b && o.t < self.b
    }
    /// Normalized rectangle spanning two points (for rubber-band selection).
    pub fn span(x0: f32, y0: f32, x1: f32, y1: f32) -> Rect {
        Rect::new(x0.min(x1), y0.min(y1), x0.max(x1), y0.max(y1))
    }
}

/// Logical fonts. Backends map these to real faces (Segoe UI / Segoe Fluent Icons).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Font {
    /// Body text, 12 DIP (Explorer's 9pt).
    Ui,
    UiSemibold,
    /// Secondary text in tiles and the status bar.
    Small,
    /// Icon font glyphs.
    Icon16,
    Icon14,
    Icon12,
    Icon10,
    Icon8,
    /// Monospace text (preview pane).
    Mono,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Align {
    Left,
    Center,
    Right,
}

/// Bitmaps a scene can draw. Icons come from the shell's system image list; thumbnails are
/// produced by the thumbnail workers and live in the [`ImageStore`] under a unique id.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ImageKey {
    /// System image list index (overlay in bits 24..28) and list (`SHIL_*`).
    SysIcon {
        index: i32,
        list: u8,
    },
    Thumb(u64),
    /// Full-resolution Spacebar Quick Viewer image (kept outside thumbnail LRU eviction).
    Lightbox(u64),
}

#[derive(Clone, Debug)]
pub enum Cmd {
    Fill(Rect, Color),
    Round(Rect, f32, Color),
    Stroke(Rect, f32, f32, Color),
    Line(f32, f32, f32, f32, f32, Color),
    Text {
        r: Rect,
        s: String,
        font: Font,
        color: Color,
        align: Align,
        /// Wrap onto several lines (icon-view labels); otherwise single line with ellipsis.
        wrap: bool,
    },
    /// Image fitted into `r` preserving aspect ratio, centered.
    Image {
        r: Rect,
        key: ImageKey,
        opacity: f32,
    },
    /// Image center-cropped to fill `r` completely ("cover" fit) with rounded corners.
    ImageCrop {
        r: Rect,
        key: ImageKey,
        opacity: f32,
        radius: f32,
    },
    PushClip(Rect),
    PopClip,
}

#[derive(Default)]
pub struct Scene {
    pub cmds: Vec<Cmd>,
}

impl Scene {
    pub fn clear(&mut self) {
        self.cmds.clear();
    }
    pub fn fill(&mut self, r: Rect, c: Color) {
        if c.a > 0.0 {
            self.cmds.push(Cmd::Fill(r, c));
        }
    }
    pub fn round(&mut self, r: Rect, radius: f32, c: Color) {
        if c.a > 0.0 {
            self.cmds.push(Cmd::Round(r, radius, c));
        }
    }
    pub fn stroke(&mut self, r: Rect, radius: f32, width: f32, c: Color) {
        if c.a > 0.0 {
            self.cmds.push(Cmd::Stroke(r, radius, width, c));
        }
    }
    pub fn line(&mut self, x0: f32, y0: f32, x1: f32, y1: f32, w: f32, c: Color) {
        self.cmds.push(Cmd::Line(x0, y0, x1, y1, w, c));
    }
    pub fn text(&mut self, r: Rect, s: impl Into<String>, font: Font, color: Color, align: Align) {
        self.cmds.push(Cmd::Text {
            r,
            s: s.into(),
            font,
            color,
            align,
            wrap: false,
        });
    }
    pub fn text_wrap(&mut self, r: Rect, s: impl Into<String>, font: Font, color: Color) {
        self.cmds.push(Cmd::Text {
            r,
            s: s.into(),
            font,
            color,
            align: Align::Center,
            wrap: true,
        });
    }
    pub fn glyph(&mut self, r: Rect, g: char, font: Font, color: Color) {
        self.text(r, g.to_string(), font, color, Align::Center);
    }
    pub fn image(&mut self, r: Rect, key: ImageKey, opacity: f32) {
        self.cmds.push(Cmd::Image { r, key, opacity });
    }
    pub fn image_crop(&mut self, r: Rect, key: ImageKey, opacity: f32, radius: f32) {
        self.cmds.push(Cmd::ImageCrop {
            r,
            key,
            opacity,
            radius,
        });
    }
    pub fn clip(&mut self, r: Rect) {
        self.cmds.push(Cmd::PushClip(r));
    }
    pub fn unclip(&mut self) {
        self.cmds.push(Cmd::PopClip);
    }
}

/// Text measurement, implemented by each backend (DirectWrite natively).
pub trait Measure {
    fn text_width(&self, s: &str, font: Font) -> f32;
}

/// Premultiplied BGRA pixels.
pub struct Bitmap {
    pub w: u32,
    pub h: u32,
    pub data: Vec<u8>,
}

/// Strict byte & count budget for decoded thumbnails kept in RAM (keeps idle RAM low like Glint).
const MAX_THUMB_CACHE: usize = 192;
const MAX_THUMB_BYTES: usize = 24 * 1024 * 1024; // 24 MB hard cap

struct StoreInner {
    map: HashMap<ImageKey, (Arc<Bitmap>, u64)>,
    tick: u64,
    thumbs: usize,
    thumb_bytes: usize,
}

impl Default for StoreInner {
    fn default() -> Self {
        StoreInner {
            map: HashMap::new(),
            tick: 1,
            thumbs: 0,
            thumb_bytes: 0,
        }
    }
}

/// Decoded bitmaps shared between workers (producers) and renderers (consumers),
/// with a strict byte-budgeted LRU cache so memory stays low even while scrolling huge Galleries.
#[derive(Default)]
pub struct ImageStore {
    inner: Mutex<StoreInner>,
}

impl ImageStore {
    pub fn contains(&self, key: &ImageKey) -> bool {
        // Counts as a use, so a bitmap that is only probed is not evicted as stale.
        let mut s = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let next = s.tick + 1;
        s.tick = next;
        if let Some((_, last)) = s.map.get_mut(key) {
            *last = next;
            return true;
        }
        false
    }
    pub fn get(&self, key: &ImageKey) -> Option<Arc<Bitmap>> {
        let mut s = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let next = s.tick + 1;
        s.tick = next;
        if let Some((bmp, last)) = s.map.get_mut(key) {
            *last = next;
            return Some(bmp.clone());
        }
        None
    }
    pub fn put(&self, key: ImageKey, bmp: Bitmap) {
        let mut s = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let next = s.tick + 1;
        s.tick = next;
        let is_thumb = matches!(key, ImageKey::Thumb(_));
        let inserted = key;
        let added_bytes = if is_thumb { bmp.data.len() } else { 0 };
        if let Some((old, _)) = s.map.insert(key, (Arc::new(bmp), next)) {
            if is_thumb {
                s.thumb_bytes = s.thumb_bytes.saturating_sub(old.data.len());
            }
        } else if is_thumb {
            s.thumbs += 1;
        }
        s.thumb_bytes = s.thumb_bytes.saturating_add(added_bytes);
        if s.thumbs > MAX_THUMB_CACHE || s.thumb_bytes > MAX_THUMB_BYTES {
            let target_count = MAX_THUMB_CACHE * 3 / 4;
            let target_bytes = MAX_THUMB_BYTES * 3 / 4;
            let mut entries: Vec<(ImageKey, u64, usize)> = s
                .map
                .iter()
                .filter(|(k, _)| matches!(k, ImageKey::Thumb(_)))
                .map(|(k, (b, last))| (*k, *last, b.data.len()))
                .collect();
            entries.sort_by_key(|&(_, last, _)| last);
            for (k, _, sz) in entries {
                if s.thumbs <= target_count && s.thumb_bytes <= target_bytes {
                    break;
                }
                // Never evict the bitmap we were just asked to store, even if it alone is
                // larger than the budget: the caller is about to draw it.
                if k == inserted {
                    continue;
                }
                if s.map.remove(&k).is_some() {
                    s.thumbs = s.thumbs.saturating_sub(1);
                    s.thumb_bytes = s.thumb_bytes.saturating_sub(sz);
                }
            }
        }
    }
    pub fn remove(&self, key: &ImageKey) {
        let mut s = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((old, _)) = s.map.remove(key) {
            if matches!(key, ImageKey::Thumb(_)) {
                s.thumbs = s.thumbs.saturating_sub(1);
                s.thumb_bytes = s.thumb_bytes.saturating_sub(old.data.len());
            }
        }
    }
    /// Drops all thumbnails whose ids are not in `keep`.
    pub fn retain_thumbs(&self, keep: impl Fn(u64) -> bool) {
        let mut s = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let mut count = 0usize;
        let mut bytes = 0usize;
        s.map.retain(|k, (b, _)| match k {
            ImageKey::Thumb(id) => {
                let ok = keep(*id);
                if ok {
                    count += 1;
                    bytes += b.data.len();
                }
                ok
            }
            _ => true,
        });
        s.thumbs = count;
        s.thumb_bytes = bytes;
    }
}

#[cfg(test)]
mod image_store_tests {
    use super::*;

    #[test]
    fn oversized_insert_is_not_evicted_by_its_own_put() {
        let store = ImageStore::default();
        // One bitmap larger than the whole thumbnail byte budget.
        let big = Bitmap {
            w: 1,
            h: 1,
            data: vec![0u8; MAX_THUMB_BYTES + 1024],
        };
        store.put(ImageKey::Thumb(7), big);
        assert!(
            store.get(&ImageKey::Thumb(7)).is_some(),
            "just-stored bitmap was evicted"
        );
    }
}
