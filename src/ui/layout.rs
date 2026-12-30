//! Geometry shared by painting, hit testing and keyboard navigation (DIPs).

use std::ops::Range;

use crate::scene::Rect;

use super::ViewMode;

pub const TAB_H: f32 = 40.0;
pub const TAB_TOP: f32 = 8.0;
pub const TAB_MAX_W: f32 = 240.0;
pub const TAB_MIN_W: f32 = 80.0;
pub const CAPTION_W: f32 = 46.0;
pub const ADDR_H: f32 = 48.0;
pub const CMD_H: f32 = 48.0;
pub const TOOLBAR_B: f32 = TAB_H + ADDR_H + CMD_H;
pub const STATUS_H: f32 = 24.0;
pub const HEADER_H: f32 = 32.0;
pub const SCROLL_W: f32 = 12.0;
pub const NAV_MIN: f32 = 120.0;
pub const NAV_MAX: f32 = 600.0;
pub const BUTTON: f32 = 32.0;

pub fn row_h(compact: bool) -> f32 {
    if compact {
        22.0
    } else {
        30.0
    }
}

pub fn nav_row_h(compact: bool) -> f32 {
    if compact {
        24.0
    } else {
        30.0
    }
}

/// Item placement for a view mode inside the file area.
#[derive(Clone, Copy, Debug)]
pub struct Grid {
    pub mode: ViewMode,
    /// Viewport for items (below the details header, left of the scrollbar).
    pub area: Rect,
    pub cell_w: f32,
    pub cell_h: f32,
    /// Items per row (vertical scrolling) or per column (List view, horizontal scrolling).
    pub per_line: usize,
    pub n: usize,
    pub horizontal: bool,
    pub pad_x: f32,
    pub pad_y: f32,
}

impl Grid {
    pub fn new(mode: ViewMode, area: Rect, n: usize, compact: bool, details_w: f32) -> Grid {
        let rh = row_h(compact);
        let (cell_w, cell_h, pad_x, pad_y) = match mode {
            // Rows end at the last column: the space to the right is background (folder menu, rubber band).
            ViewMode::Details => (details_w.max(1.0), rh, 0.0, 0.0),
            ViewMode::List => (260.0, rh, 8.0, 4.0),
            ViewMode::Small => (230.0, rh, 8.0, 4.0),
            ViewMode::Medium => (92.0, 104.0, 8.0, 6.0),
            ViewMode::Large => (124.0, 152.0, 8.0, 6.0),
            ViewMode::ExtraLarge => (276.0, 310.0, 8.0, 6.0),
            ViewMode::Tiles => (272.0, 68.0, 8.0, 6.0),
        };
        let cell_h = cell_h.max(1.0);
        let horizontal = mode == ViewMode::List;
        let per_line = if mode == ViewMode::Details {
            1
        } else if horizontal {
            (((area.h() - pad_y * 2.0) / cell_h).floor().max(1.0)) as usize
        } else {
            (((area.w() - pad_x * 2.0) / cell_w).floor().max(1.0)) as usize
        };
        Grid {
            mode,
            area,
            cell_w,
            cell_h,
            per_line,
            n,
            horizontal,
            pad_x,
            pad_y,
        }
    }

    pub fn lines(&self) -> usize {
        self.n.div_ceil(self.per_line)
    }

    /// Cell of item `pos` in content coordinates (scroll 0, relative to the area's origin).
    pub fn cell(&self, pos: usize) -> Rect {
        let (line, within) = (pos / self.per_line, pos % self.per_line);
        if self.horizontal {
            Rect::xywh(
                self.pad_x + line as f32 * self.cell_w,
                self.pad_y + within as f32 * self.cell_h,
                self.cell_w,
                self.cell_h,
            )
        } else {
            Rect::xywh(
                self.pad_x + within as f32 * self.cell_w,
                self.pad_y + line as f32 * self.cell_h,
                self.cell_w,
                self.cell_h,
            )
        }
    }

    /// Cell of item `pos` on screen for a scroll offset.
    pub fn screen(&self, pos: usize, scroll: f32) -> Rect {
        let c = self.cell(pos);
        if self.horizontal {
            c.offset(self.area.l - scroll, self.area.t)
        } else {
            c.offset(self.area.l, self.area.t - scroll)
        }
    }

    pub fn extent(&self) -> f32 {
        let pad = if self.horizontal {
            self.pad_x
        } else {
            self.pad_y
        };
        let len = if self.horizontal {
            self.cell_w
        } else {
            self.cell_h
        };
        pad * 2.0 + self.lines() as f32 * len
    }

    pub fn viewport(&self) -> f32 {
        if self.horizontal {
            self.area.w()
        } else {
            self.area.h()
        }
    }

    pub fn max_scroll(&self) -> f32 {
        (self.extent() - self.viewport()).max(0.0)
    }

    pub fn visible(&self, scroll: f32) -> Range<usize> {
        let len = (if self.horizontal {
            self.cell_w
        } else {
            self.cell_h
        })
        .max(1.0);
        let pad = if self.horizontal {
            self.pad_x
        } else {
            self.pad_y
        };
        let first = (((scroll - pad) / len).floor().max(0.0)) as usize;
        let last = (((scroll + self.viewport() - pad) / len).ceil().max(0.0)) as usize + 1;
        first.saturating_mul(self.per_line).min(self.n)
            ..last.saturating_mul(self.per_line).min(self.n)
    }

    /// Item under a screen point.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn at(&self, x: f32, y: f32, scroll: f32) -> Option<usize> {
        if !self.area.contains(x, y) {
            return None;
        }
        let (cx, cy) = if self.horizontal {
            (
                x - self.area.l + scroll - self.pad_x,
                y - self.area.t - self.pad_y,
            )
        } else {
            (
                x - self.area.l - self.pad_x,
                y - self.area.t + scroll - self.pad_y,
            )
        };
        if cx < 0.0 || cy < 0.0 {
            return None;
        }
        let (col, row) = ((cx / self.cell_w) as usize, (cy / self.cell_h) as usize);
        let pos = if self.horizontal {
            if row >= self.per_line {
                return None;
            }
            col * self.per_line + row
        } else {
            if col >= self.per_line {
                return None;
            }
            row * self.per_line + col
        };
        (pos < self.n).then_some(pos)
    }

    /// Items whose cells intersect a content-space rectangle.
    pub fn intersecting(&self, r: Rect) -> Vec<usize> {
        let mut out = Vec::new();
        let (along0, along1) = if self.horizontal {
            (r.l, r.r)
        } else {
            (r.t, r.b)
        };
        let len = if self.horizontal {
            self.cell_w
        } else {
            self.cell_h
        };
        let pad = if self.horizontal {
            self.pad_x
        } else {
            self.pad_y
        };
        let first = (((along0 - pad) / len).floor().max(0.0)) as usize;
        let last = (((along1 - pad) / len).ceil().max(0.0)) as usize;
        for line in first..=last.min(self.lines()) {
            for k in 0..self.per_line {
                let pos = line * self.per_line + k;
                if pos >= self.n {
                    break;
                }
                if self.hit_rect(pos).intersects(&r) {
                    out.push(pos);
                }
            }
        }
        out
    }

    /// The part of a cell that counts as the item (selection/hit), in content coordinates.
    pub fn hit_rect(&self, pos: usize) -> Rect {
        let c = self.cell(pos);
        match self.mode {
            ViewMode::Details => c,
            _ => c.inset(2.0, 1.0),
        }
    }

    /// Keyboard navigation target.
    pub fn step(&self, pos: usize, vk: u32, page_items: usize) -> usize {
        let n = self.n.max(1);
        let pl = self.per_line;
        let p = pos as isize;
        let target = match (vk, self.horizontal) {
            (0x25, false) => p - 1,
            (0x27, false) => p + 1,
            (0x26, false) => p - pl as isize,
            (0x28, false) => p + pl as isize,
            (0x26, true) => p - 1,
            (0x28, true) => p + 1,
            (0x25, true) => p - pl as isize,
            (0x27, true) => p + pl as isize,
            (0x21, _) => p - page_items as isize,
            (0x22, _) => p + page_items as isize,
            (0x24, _) => 0,
            (0x23, _) => n as isize - 1,
            _ => p,
        };
        // Moving down past the last full row lands on the last item, like Explorer.
        target.clamp(0, n as isize - 1) as usize
    }

    pub fn page_items(&self) -> usize {
        let len = (if self.horizontal {
            self.cell_w
        } else {
            self.cell_h
        })
        .max(1.0);
        (((self.viewport() / len).floor().max(1.0)) as usize)
            .saturating_mul(self.per_line)
            .max(1)
    }

    /// Scroll offset that brings `pos` fully into view.
    pub fn scroll_to(&self, pos: usize, scroll: f32) -> f32 {
        let vp = self.viewport();
        let max = self.max_scroll();
        if vp <= 0.0 {
            return scroll.clamp(0.0, max);
        }
        let c = self.cell(pos);
        let (a, b) = if self.horizontal {
            (c.l, c.r)
        } else {
            (c.t, c.b)
        };
        let s = if a - self.pad_y.min(4.0) < scroll {
            a - if self.horizontal {
                self.pad_x
            } else {
                self.pad_y
            }
        } else if b > scroll + vp {
            b - vp
                + if self.horizontal {
                    self.pad_x
                } else {
                    self.pad_y
                }
        } else {
            scroll
        };
        s.clamp(0.0, max)
    }
}

/// A contiguous date group inside the Gallery view (indices into `tab.order`).
#[derive(Clone, Debug)]
pub struct GalleryGroup {
    pub label: String,
    pub year: u16,
    pub start: usize,
    pub count: usize,
}

pub const GALLERY_HEADER_H: f32 = 34.0;
pub const GALLERY_GAP: f32 = 6.0;
pub const GALLERY_PAD_X: f32 = 16.0;
pub const GALLERY_PAD_Y: f32 = 10.0;
pub const GALLERY_TIMELINE_W: f32 = 44.0;

#[derive(Clone, Debug)]
pub struct GalleryTile {
    pub pos: usize,
    /// Content-space rect (scroll = 0, relative to `area.l, area.t`).
    pub rect: Rect,
}

#[derive(Clone, Debug)]
pub struct GallerySection {
    pub label: String,
    pub start: usize,
    pub count: usize,
    pub header_y: f32,
    pub items_y: f32,
    pub end_y: f32,
    pub tiles: Vec<GalleryTile>,
}

/// Explorer-style justified aspect-ratio thumbnail layout grouped by Month/Year.
#[derive(Clone, Debug)]
pub struct GalleryLayout {
    pub area: Rect,
    pub sections: Vec<GallerySection>,
    /// Distinct years and their scroll Y positions for the right-side timeline scrubber.
    pub years: Vec<(u16, f32)>,
    pub extent: f32,
}

impl GalleryLayout {
    pub fn new_justified(
        area: Rect,
        thumb_size: f32,
        groups: &[GalleryGroup],
        aspect_at: impl Fn(usize) -> f32,
    ) -> GalleryLayout {
        let target_h = thumb_size.clamp(90.0, 300.0);
        let avail_w = (area.w() - GALLERY_PAD_X - GALLERY_TIMELINE_W).max(target_h);
        let mut y = GALLERY_PAD_Y;
        let mut sections = Vec::with_capacity(groups.len());
        let mut years: Vec<(u16, f32)> = Vec::new();

        for g in groups {
            if g.year > 0 && !years.iter().any(|&(yr, _)| yr == g.year) {
                years.push((g.year, (y - 6.0).max(0.0)));
            }
            let header_y = y;
            let items_y = y + GALLERY_HEADER_H;
            let mut ry = items_y;
            let mut tiles = Vec::with_capacity(g.count);
            let mut row_start = 0usize;
            let mut row_aspect_sum = 0.0f32;

            for local in 0..g.count {
                let pos = g.start + local;
                let ar = aspect_at(pos);
                let ar = if ar.is_finite() { ar } else { 1.55 }.clamp(0.55, 3.0);
                row_aspect_sum += ar;
                let row_len = local - row_start + 1;
                let gaps = (row_len.saturating_sub(1)) as f32 * GALLERY_GAP;
                let projected_w = row_aspect_sum * target_h + gaps;
                let is_last_in_group = local + 1 == g.count;

                if projected_w >= avail_w || is_last_in_group {
                    // Full rows justify cleanly edge-to-edge; partial tail rows keep natural target height.
                    let row_h = if projected_w >= avail_w && row_aspect_sum > 0.0 {
                        ((avail_w - gaps) / row_aspect_sum).clamp(target_h * 0.68, target_h * 1.42)
                    } else {
                        target_h
                    };
                    let mut rx = GALLERY_PAD_X;
                    for k in row_start..=local {
                        let kpos = g.start + k;
                        let kar = aspect_at(kpos);
                        let kar = if kar.is_finite() { kar } else { 1.55 }.clamp(0.55, 3.0);
                        let is_row_end = k == local && projected_w >= avail_w;
                        let tw = if is_row_end {
                            (GALLERY_PAD_X + avail_w - rx).max(24.0)
                        } else {
                            (row_h * kar).max(24.0)
                        };
                        tiles.push(GalleryTile {
                            pos: kpos,
                            rect: Rect::xywh(rx, ry, tw, row_h),
                        });
                        rx += tw + GALLERY_GAP;
                    }
                    ry += row_h + GALLERY_GAP;
                    row_start = local + 1;
                    row_aspect_sum = 0.0;
                }
            }

            let end_y = ry + 14.0;
            sections.push(GallerySection {
                label: g.label.clone(),
                start: g.start,
                count: g.count,
                header_y,
                items_y,
                end_y,
                tiles,
            });
            y = end_y;
        }
        let extent = y + GALLERY_PAD_Y;
        GalleryLayout {
            area,
            sections,
            years,
            extent,
        }
    }

    pub fn max_scroll(&self) -> f32 {
        (self.extent - self.area.h()).max(0.0)
    }

    pub fn visible_items(&self, scroll: f32, pad_px: f32) -> Vec<usize> {
        let mut out = Vec::new();
        let top = (scroll - pad_px).max(0.0);
        let bot = scroll + self.area.h() + pad_px;
        for sec in &self.sections {
            if sec.end_y < top || sec.items_y > bot {
                continue;
            }
            for t in &sec.tiles {
                if t.rect.b >= top && t.rect.t <= bot {
                    out.push(t.pos);
                }
            }
        }
        out
    }

    pub fn scroll_to(&self, pos: usize, scroll: f32) -> f32 {
        for sec in &self.sections {
            if pos >= sec.start && pos < sec.start + sec.count {
                if let Some(t) = sec.tiles.iter().find(|t| t.pos == pos) {
                    let s = if t.rect.t < scroll {
                        t.rect.t - 8.0
                    } else if t.rect.b > scroll + self.area.h() {
                        t.rect.b - self.area.h() + 8.0
                    } else {
                        scroll
                    };
                    return s.clamp(0.0, self.max_scroll());
                }
            }
        }
        scroll.clamp(0.0, self.max_scroll())
    }

    /// Rough neighbor step for Up/Down arrows in justified rows.
    pub fn step(&self, pos: usize, vk: u32) -> usize {
        let total: usize = self.sections.iter().map(|s| s.count).sum();
        if total == 0 {
            return 0;
        }
        match vk {
            0x25 => pos.saturating_sub(1),
            0x27 => (pos + 1).min(total - 1),
            0x24 => 0,
            0x23 => total - 1,
            0x26 | 0x28 => {
                // Find the tile directly above or below `pos` by horizontal center.
                let mut cur_r = None;
                for sec in &self.sections {
                    if let Some(t) = sec.tiles.iter().find(|t| t.pos == pos) {
                        cur_r = Some(t.rect);
                        break;
                    }
                }
                let Some(cr) = cur_r else {
                    return pos;
                };
                let cx = cr.cx();
                let target_down = vk == 0x28;
                let mut best: Option<(f32, usize)> = None;
                for sec in &self.sections {
                    for t in &sec.tiles {
                        let dy = if target_down {
                            t.rect.t - cr.b
                        } else {
                            cr.t - t.rect.b
                        };
                        if dy >= -1.0 && dy < cr.h() * 2.5 {
                            let score = dy * 2.0 + (t.rect.cx() - cx).abs();
                            if best.is_none_or(|(bs, _)| score < bs) {
                                best = Some((score, t.pos));
                            }
                        }
                    }
                }
                best.map(|(_, p)| p).unwrap_or(pos)
            }
            _ => pos,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grid_roundtrip() {
        let area = Rect::new(0.0, 0.0, 500.0, 400.0);
        for mode in ViewMode::ALL {
            let g = Grid::new(mode, area, 1000, false, 600.0);
            for pos in [0usize, 1, 7, 33, 999] {
                let r = g.screen(pos, 0.0);
                let s = g.scroll_to(pos, 0.0);
                let r2 = g.screen(pos, s);
                let (cx, cy) = (r2.cx(), r2.cy());
                if g.area.contains(cx, cy) {
                    assert_eq!(g.at(cx, cy, s), Some(pos), "{mode:?} {pos}");
                }
                let _ = r;
            }
            assert_eq!(g.step(0, 0x24, 10), 0);
            assert_eq!(g.step(5, 0x23, 10), 999);
        }
    }
}
