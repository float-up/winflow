//! Pure grid layout math: equal-height thumbnails with per-window widths
//! proportional to the window's aspect ratio, packed into centered rows.
//! All coordinates are bottom-left origin (AppKit style), matching how the
//! overlay compositor draws.

use crate::config::Config;
use crate::state::Item;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Dir {
    Left,
    Right,
    Up,
    Down,
    Next,
    Prev,
}

#[derive(Clone, Copy, Debug)]
pub struct Rect {
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
}

impl Rect {
    pub fn contains(&self, px: f64, py: f64) -> bool {
        px >= self.x && px <= self.x + self.w && py >= self.y && py <= self.y + self.h
    }
}

#[derive(Clone, Copy, Debug)]
pub struct ItemRect {
    pub thumb: Rect,
    pub label: Rect,
}

#[derive(Clone, Debug)]
pub struct Layout {
    pub total_w: f64,
    pub total_h: f64,
    pub content_h: f64,
    pub offset: f64,
    /// Row-major item indices.
    pub rows: Vec<Vec<usize>>,
    pub rects: Vec<ItemRect>,
}

const PAD: f64 = 20.0;
const GAP: f64 = 12.0;
const LABEL_H: f64 = 24.0;
const MIN_ITEM_W: f64 = 90.0;

pub fn compute(items: &[Item], screen_w: f64, screen_h: f64, cfg: &Config) -> Layout {
    if items.is_empty() {
        return Layout { total_w: 360.0, total_h: 84.0, content_h: 84.0, offset: 0.0, rows: Vec::new(), rects: Vec::new() };
    }
    let max_w = (screen_w * cfg.max_width_frac).max(240.0).min(screen_w);
    let max_h = screen_h * 0.86;
    let mut h = cfg.thumb_height.max(80.0);
    loop {
        let rows = pack(items, max_w - PAD * 2.0, h);
        let n = rows.len() as f64;
        let total_h = PAD * 2.0 + n * (h + LABEL_H) + (n - 1.0) * GAP;
        if total_h <= max_h || h <= 100.0 {
            let mut l = build(items, rows, max_w, h);
            l.content_h = l.total_h;
            l.total_h = l.total_h.min(max_h);
            l.offset = l.content_h - l.total_h;
            for r in &mut l.rects { r.thumb.y -= l.offset; r.label.y -= l.offset; }
            return l;
        }
        h = (h * 0.92).max(100.0);
    }
}

fn item_w(item: &Item, h: f64, avail: f64) -> f64 {
    (h * item.aspect).clamp(MIN_ITEM_W, avail)
}

fn pack(items: &[Item], avail: f64, h: f64) -> Vec<Vec<usize>> {
    let mut rows: Vec<Vec<usize>> = Vec::new();
    let mut cur: Vec<usize> = Vec::new();
    let mut cur_w: f64 = 0.0;
    for (i, item) in items.iter().enumerate() {
        let w = item_w(item, h, avail);
        if !cur.is_empty() && cur_w + GAP + w > avail {
            rows.push(std::mem::take(&mut cur));
            cur_w = 0.0;
        }
        cur.push(i);
        cur_w = if cur_w == 0.0 { w } else { cur_w + GAP + w };
    }
    if !cur.is_empty() {
        rows.push(cur);
    }
    rows
}

fn build(items: &[Item], rows: Vec<Vec<usize>>, max_w: f64, h: f64) -> Layout {
    let n_rows = rows.len();
    let total_h =
        PAD * 2.0 + n_rows as f64 * (h + LABEL_H) + n_rows.saturating_sub(1) as f64 * GAP;
    let avail = max_w - PAD * 2.0;
    let mut rects: Vec<Option<ItemRect>> = vec![None; items.len()];
    for (r, row) in rows.iter().enumerate() {
        let widths: Vec<f64> = row.iter().map(|&i| item_w(&items[i], h, avail)).collect();
        let row_w: f64 = widths.iter().sum::<f64>() + GAP * row.len().saturating_sub(1) as f64;
        let mut x = (max_w - row_w) / 2.0;
        // Bottom-left origin: top row has the largest y. Position cards so the
        // bottom row's label bottom sits `PAD` above the overlay's bottom edge,
        // symmetric with the top row's card top (`PAD` below the overlay's top).
        let rows_below = (n_rows - 1 - r) as f64;
        let thumb_y = PAD + LABEL_H + rows_below * (h + LABEL_H + GAP);
        for (c, &i) in row.iter().enumerate() {
            let w = widths[c];
            rects[i] = Some(ItemRect {
                thumb: Rect { x, y: thumb_y, w, h },
                label: Rect { x, y: thumb_y - LABEL_H, w, h: LABEL_H },
            });
            x += w + GAP;
        }
    }
    Layout {
        total_w: max_w,
        total_h,
        content_h: total_h,
        offset: 0.0,
        rows,
        rects: rects.into_iter().map(|r| r.unwrap()).collect(),
    }
}

impl Layout {
    pub fn pos_of(&self, idx: usize) -> (usize, usize) {
        for (r, row) in self.rows.iter().enumerate() {
            if let Some(c) = row.iter().position(|&x| x == idx) {
                return (r, c);
            }
        }
        (0, 0)
    }

    /// Move from `idx` in direction `dir`, wrapping at grid edges.
    pub fn nav(&self, idx: usize, dir: Dir, wrap: bool) -> usize {
        if self.rects.is_empty() {
            return idx;
        }
        let n = self.rects.len();
        match dir {
            Dir::Next => (idx + 1) % n,
            Dir::Prev => (idx + n - 1) % n,
            Dir::Left | Dir::Right => {
                let (r, c) = self.pos_of(idx);
                let row = &self.rows[r];
                if row.len() <= 1 {
                    return idx;
                }
                let nc = match dir {
                    Dir::Left => {
                        if c == 0 && !wrap {
                            return idx;
                        }
                        (c + row.len() - 1) % row.len()
                    }
                    _ => {
                        if c + 1 == row.len() && !wrap {
                            return idx;
                        }
                        (c + 1) % row.len()
                    }
                };
                row[nc]
            }
            Dir::Up | Dir::Down => {
                let (r, _c) = self.pos_of(idx);
                let n_rows = self.rows.len();
                let nr = match dir {
                    Dir::Up => {
                        if r == 0 {
                            if wrap { n_rows - 1 } else { r }
                        } else {
                            r - 1
                        }
                    }
                    _ => {
                        if r + 1 == n_rows {
                            if wrap { 0 } else { r }
                        } else {
                            r + 1
                        }
                    }
                };
                if nr == r {
                    return idx;
                }
                self.nearest_in_row(nr, idx)
            }
        }
    }

    /// Pick the item in `row` whose center is horizontally closest to `idx`'s center.
    fn nearest_in_row(&self, row: usize, idx: usize) -> usize {
        let cur = &self.rects[idx].thumb;
        let cx = cur.x + cur.w / 2.0;
        self.rows[row]
            .iter()
            .min_by_key(|&&i| {
                let r = &self.rects[i].thumb;
                let c = r.x + r.w / 2.0;
                ((c - cx).abs() * 1000.0).round() as i64
            })
            .copied()
            .unwrap_or(idx)
    }

    /// Keep surviving cards at their existing positions; fill no vacated slots.
    /// New cards append below the existing content until the next invocation.
    pub fn reconcile(&self, old: &[Item], items: &[Item]) -> Self {
        let mut result = self.clone();
        let indices: std::collections::HashMap<_,_> = items.iter().enumerate().map(|(i,it)| (it.id,i)).collect();
        let old_ids: std::collections::HashSet<_> = old.iter().map(|it| it.id).collect();
        result.rows = self.rows.iter().map(|row| row.iter().filter_map(|&i| indices.get(&old[i].id).copied()).collect::<Vec<_>>()).filter(|r| !r.is_empty()).collect();
        result.rects = vec![ItemRect { thumb: Rect{x:0.0,y:0.0,w:0.0,h:0.0}, label: Rect{x:0.0,y:0.0,w:0.0,h:0.0} }; items.len()];
        for (i,it) in old.iter().enumerate() { if let Some(&j) = indices.get(&it.id) { result.rects[j] = self.rects[i]; } }
        let added: Vec<_> = items.iter().filter(|it| !old_ids.contains(&it.id)).cloned().collect();
        if !added.is_empty() {
            let h = self.rects.first().map_or(100.0, |r| r.thumb.h);
            let extra = build(&added,pack(&added,self.total_w-PAD*2.0,h),self.total_w,h);
            let bottom = self.rects.iter().map(|r| r.label.y).fold(self.total_h-PAD, f64::min);
            let extra_top = extra.rects.iter().map(|r| r.thumb.y+r.thumb.h).fold(0.0,f64::max);
            let shift = bottom-GAP-extra_top;
            for row in extra.rows {
                result.rows.push(row.iter().map(|&i| indices[&added[i].id]).collect());
            }
            for (i,it) in added.iter().enumerate() {
                let mut r=extra.rects[i]; r.thumb.y+=shift; r.label.y+=shift;
                result.rects[indices[&it.id]]=r;
            }
            let new_bottom = result.rects.iter().map(|r| r.label.y).fold(PAD,f64::min);
            let extension = (PAD-new_bottom).max(0.0);
            result.content_h += extension;
            result.offset += extension;
        }
        result
    }

    pub fn ensure_visible(&mut self, idx: usize) -> bool {
        let Some(r) = self.rects.get(idx) else { return false };
        let shift = if r.label.y < PAD { PAD - r.label.y }
            else if r.thumb.y + r.thumb.h > self.total_h - PAD { self.total_h - PAD - r.thumb.y - r.thumb.h }
            else { return false };
        let offset = (self.offset - shift).clamp(0.0, (self.content_h - self.total_h).max(0.0));
        let delta = self.offset - offset;
        self.offset = offset;
        for r in &mut self.rects { r.thumb.y += delta; r.label.y += delta; }
        delta.abs() > 0.1
    }

    pub fn card_visible(&self, idx: usize) -> bool {
        self.rects.get(idx).is_some_and(|r| r.label.y >= 0.0 && r.thumb.y + r.thumb.h <= self.total_h)
    }

    pub fn hit(&self, px: f64, py: f64) -> Option<usize> {
        if py < 0.0 || py > self.total_h { return None; }
        self.rects.iter().enumerate().position(|(i, r)| self.card_visible(i) && (r.thumb.contains(px, py) || r.label.contains(px, py)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::Item;

    fn item(id: u32, aspect: f64) -> Item {
        Item { id, pid: 1, owner: "t".into(), title: "t".into(), aspect, x: 0.0, y: 0.0, w: aspect * 100.0, h: 100.0, n_same_pid: 1 }
    }

    #[test]
    fn all_sixty_windows_can_be_selected_and_seen_without_overflow() {
        let items:Vec<_>=(0..60).map(|i|item(i,16.0/9.0)).collect();
        let mut l=compute(&items,1280.0,800.0,&Config::default());
        assert!(l.total_h<=800.0*0.86);
        for i in (0..60).chain((0..60).rev()) {
            l.ensure_visible(i);
            assert!(l.card_visible(i),"card {i} must be entirely visible");
            let r=l.rects[i].label;
            assert_eq!(l.hit(r.x+1.0,r.y+1.0),Some(i));
        }
    }

    #[test]
    fn vertical_navigation_chooses_nearest_column() {
        let items:Vec<_>=(0..4).map(|i|item(i,1.6)).collect();
        let l=compute(&items,1000.0,800.0,&Config::default());
        assert_eq!(l.nav(1,Dir::Down,true),3);
        assert_eq!(l.nav(3,Dir::Up,true),1);
    }

    #[test]
    fn incremental_windows_keep_survivor_positions_and_remain_reachable() {
        let old=vec![item(1,1.6),item(2,1.6),item(3,1.6)];
        let l=compute(&old,1000.0,800.0,&Config::default());
        let new=vec![old[0].clone(),old[2].clone(),item(4,1.6)];
        let mut next=l.reconcile(&old,&new);
        assert_eq!(next.rects[0].thumb.x,l.rects[0].thumb.x);
        assert_eq!(next.rects[1].thumb.y,l.rects[2].thumb.y);
        for i in 0..new.len() {next.ensure_visible(i);assert!(next.card_visible(i));}
    }

    #[test]
    fn pack_respects_width() {
        // Default thumb height is 200 → w = 320 per window; avail = 760
        // → 320*2+12=652 fits, 3 wide (984) doesn't → 2 rows.
        let items = vec![item(1, 1.6), item(2, 1.6), item(3, 1.6)];
        let l = compute(&items, 1000.0, 800.0, &crate::config::Config::default());
        assert_eq!(l.rows.len(), 2);
        assert_eq!(l.rows[0].len(), 2);
        assert_eq!(l.rows[1].len(), 1);
    }

    #[test]
    fn pack_multiple_rows() {
        let items = vec![item(1, 1.6), item(2, 1.6), item(3, 1.6), item(4, 1.6), item(5, 1.6)];
        let l = compute(&items, 800.0, 800.0, &crate::config::Config::default());
        // avail = 800*0.8-40 = 600; per item 240; 2 per row → 3 rows
        assert_eq!(l.rows.len(), 3);
        assert_eq!(l.rows[0].len(), 2);
        assert_eq!(l.rows[1].len(), 2);
        assert_eq!(l.rows[2].len(), 1);
    }

    #[test]
    fn nav_wraps_edges() {
        let items = vec![item(1, 1.6), item(2, 1.6), item(3, 1.6), item(4, 1.6), item(5, 1.6)];
        let l = compute(&items, 800.0, 800.0, &crate::config::Config::default());
        // row0 = [0,1]; at 0 press Left → wraps to 1
        assert_eq!(l.nav(0, Dir::Left, true), 1);
        // at 1 press Right → wraps to 0
        assert_eq!(l.nav(1, Dir::Right, true), 0);
        // at 0 (row0) press Up → wraps to last row's nearest (row2 = [4])
        assert_eq!(l.nav(0, Dir::Up, true), 4);
        // at 4 (row2, centered) press Down → wraps to row0; item 4's center is
        // equidistant from items 0 and 1, so the tie resolves to the first.
        assert_eq!(l.nav(4, Dir::Down, true), 0);
        // global next/prev
        assert_eq!(l.nav(4, Dir::Next, true), 0);
        assert_eq!(l.nav(0, Dir::Prev, true), 4);
        // no wrap mode keeps position
        assert_eq!(l.nav(0, Dir::Left, false), 0);
        assert_eq!(l.nav(0, Dir::Up, false), 0);
    }

    #[test]
    fn hit_testing() {
        let items = vec![item(1, 1.6), item(2, 1.6)];
        let l = compute(&items, 800.0, 800.0, &crate::config::Config::default());
        let r = &l.rects[0].thumb;
        assert_eq!(l.hit(r.x + 1.0, r.y + 1.0), Some(0));
        // far outside
        assert_eq!(l.hit(0.0, 0.0), None);
    }
}
