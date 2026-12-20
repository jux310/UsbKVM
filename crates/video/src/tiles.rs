//! Changed screen tiles and the rectangles that cover them.

/// Tiles are 32 lines high.
pub const TILE_HEIGHT_SHIFT: u32 = 5;

// Joining two rectangles costs this many tiles of extra encoded area at most
// before one JPEG for each is cheaper (headers, tables and per-call setup).
const RECT_OVERHEAD_TILES: i32 = 4;
const MAX_RECTS: usize = 24;

/// A pixel rectangle.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Rect {
    pub x: usize,
    pub y: usize,
    pub width: usize,
    pub height: usize,
}

impl Rect {
    pub const fn new(x: usize, y: usize, width: usize, height: usize) -> Rect {
        Rect { x, y, width, height }
    }

    pub const fn area(&self) -> usize {
        self.width * self.height
    }
}

/// Set of changed screen tiles. Tiles are 32 pixels high and 32 pixels wide (wider
/// when the screen is wider than 2048 pixels, so that one row of tiles fits in a u64).
#[derive(Clone, Debug)]
pub struct DirtyTiles {
    rows: Vec<u64>,
    any: bool,
    all: bool,
    width: usize,
    height: usize,
    tile_width_shift: u32,
    columns: usize,
    tile_rows: usize,
}

impl Default for DirtyTiles {
    fn default() -> Self {
        DirtyTiles::new()
    }
}

/// Bits `c0..=c1` set.
pub(crate) fn column_mask(c0: usize, c1: usize) -> u64 {
    let upper = if c1 >= 63 { u64::MAX } else { (1u64 << (c1 + 1)) - 1 };
    upper & !((1u64 << c0) - 1)
}

impl DirtyTiles {
    /// An empty set for a 0x0 screen.
    pub const fn new() -> DirtyTiles {
        DirtyTiles { rows: Vec::new(), any: false, all: false, width: 0, height: 0, tile_width_shift: 5, columns: 0, tile_rows: 0 }
    }

    /// An empty set for a width x height screen.
    pub fn with_size(width: usize, height: usize) -> DirtyTiles {
        let mut tiles = DirtyTiles::new();
        tiles.reset(width, height);
        tiles
    }

    pub fn width(&self) -> usize {
        self.width
    }

    pub fn height(&self) -> usize {
        self.height
    }

    pub fn tile_width_shift(&self) -> u32 {
        self.tile_width_shift
    }

    pub fn tile_width(&self) -> usize {
        1 << self.tile_width_shift
    }

    pub fn columns(&self) -> usize {
        self.columns
    }

    pub fn tile_rows(&self) -> usize {
        self.tile_rows
    }

    pub fn is_empty(&self) -> bool {
        !self.any && !self.all
    }

    pub fn is_all(&self) -> bool {
        self.all
    }

    /// The column bits of one tile row (meaningless when [`is_all`](Self::is_all)).
    pub fn row(&self, tile_row: usize) -> u64 {
        self.rows[tile_row]
    }

    /// Clears the set and gives it the geometry of a width x height screen.
    pub fn reset(&mut self, width: usize, height: usize) {
        if width != self.width || height != self.height {
            let mut shift = 5;
            while (width + (1 << shift) - 1) >> shift > 64 {
                shift += 1;
            }

            self.width = width;
            self.height = height;
            self.tile_width_shift = shift;
            self.columns = (width + (1 << shift) - 1) >> shift;
            self.tile_rows = (height + (1 << TILE_HEIGHT_SHIFT) - 1) >> TILE_HEIGHT_SHIFT;
            // Rows past the old geometry may hold bits from an earlier, larger one.
            self.rows.fill(0);
            if self.rows.len() < self.tile_rows {
                self.rows.resize(self.tile_rows, 0);
            }
            self.any = false;
        }

        self.clear();
    }

    pub fn clear(&mut self) {
        if self.any {
            self.rows[..self.tile_rows].fill(0);
        }

        self.any = false;
        self.all = false;
    }

    pub fn set_all(&mut self) {
        self.all = true;
    }

    /// Marks tiles of one tile row; bit i is tile column i.
    pub fn mark_row(&mut self, tile_row: usize, columns: u64) {
        if columns != 0 {
            self.rows[tile_row] |= columns;
            self.any = true;
        }
    }

    /// Adds the tiles of `other`, keeping this geometry. A set with another geometry
    /// belongs to an older screen size and turns this set into the whole screen.
    pub fn include(&mut self, other: &DirtyTiles) {
        if other.is_empty() || self.all {
            return;
        }

        if other.all || other.width != self.width || other.height != self.height {
            self.all = true;
            return;
        }

        for (row, other_row) in self.rows[..self.tile_rows].iter_mut().zip(&other.rows[..self.tile_rows]) {
            *row |= *other_row;
        }

        self.any = true;
    }

    /// Moves the set to the geometry of a width x height screen. A non-empty set with
    /// another geometry becomes the whole screen.
    pub fn retarget(&mut self, width: usize, height: usize) {
        if width != self.width || height != self.height {
            let was_empty = self.is_empty();
            self.reset(width, height);
            self.all = !was_empty;
        }
    }

    /// Whether a tile in the set overlaps the pixel rectangle [x1, x2) x [y1, y2).
    pub fn intersects(&self, x1: i64, y1: i64, x2: i64, y2: i64) -> bool {
        let x1 = x1.max(0);
        let y1 = y1.max(0);
        let x2 = x2.min(self.width as i64);
        let y2 = y2.min(self.height as i64);
        if self.is_empty() || x2 <= x1 || y2 <= y1 {
            return false;
        }

        if self.all {
            return true;
        }

        let first_column = (x1 as usize) >> self.tile_width_shift;
        let last_column = ((x2 - 1) as usize) >> self.tile_width_shift;
        let columns = column_mask(first_column, last_column);
        let first_row = (y1 as usize) >> TILE_HEIGHT_SHIFT;
        let last_row = ((y2 - 1) as usize) >> TILE_HEIGHT_SHIFT;
        self.rows[first_row..=last_row].iter().any(|row| row & columns != 0)
    }

    pub fn copy_from(&mut self, other: &DirtyTiles) {
        self.reset(other.width, other.height);
        self.include(other);
    }

    /// Covers the set with a few rectangles in pixels: runs of tiles in a row, joined
    /// with the same runs in the rows below, then merged while that does not add much
    /// encoded area.
    pub fn to_rects(&self, rects: &mut Vec<Rect>) {
        rects.clear();
        if self.all {
            if self.width > 0 && self.height > 0 {
                rects.push(Rect::new(0, 0, self.width, self.height));
            }

            return;
        }

        if !self.any {
            return;
        }

        let mut boxes: Vec<TileBox> = Vec::new();
        let mut open: Vec<TileBox> = Vec::new();
        let mut next_open: Vec<TileBox> = Vec::new();
        for (row, &row_bits) in self.rows[..self.tile_rows].iter().enumerate() {
            let mut bits = row_bits;

            // Fill one-tile gaps: a separate JPEG costs more than a 32-pixel strip.
            bits |= (bits >> 1) & (bits << 1);
            while bits != 0 {
                let x0 = bits.trailing_zeros();
                let length = (!(bits >> x0)).trailing_zeros();
                let x1 = x0 + length;
                bits &= if length >= 64 { 0 } else { !(((1u64 << length) - 1) << x0) };
                let (x0, x1, row) = (x0 as i32, x1 as i32, row as i32);

                // Extend the box of the row above when it has the same columns.
                if let Some(index) = open.iter().position(|b| b.x0 == x0 && b.x1 == x1) {
                    let extended = TileBox { y1: row + 1, ..open[index] };
                    next_open.push(extended);
                    open.remove(index);
                } else {
                    next_open.push(TileBox { x0, y0: row, x1, y1: row + 1 });
                }
            }

            boxes.append(&mut open);
            std::mem::swap(&mut open, &mut next_open);
        }

        boxes.append(&mut open);

        let mut bounds = boxes[0];
        let mut total_area = 0;
        for b in &boxes {
            bounds = bounds.union(b);
            total_area += b.area();
        }

        if boxes.len() > MAX_RECTS || total_area + RECT_OVERHEAD_TILES >= bounds.area() {
            boxes.clear();
            boxes.push(bounds);
        } else {
            merge_boxes(&mut boxes);
        }

        for b in &boxes {
            let x = (b.x0 as usize) << self.tile_width_shift;
            let y = (b.y0 as usize) << TILE_HEIGHT_SHIFT;
            rects.push(Rect::new(
                x,
                y,
                ((b.x1 as usize) << self.tile_width_shift).min(self.width) - x,
                ((b.y1 as usize) << TILE_HEIGHT_SHIFT).min(self.height) - y,
            ));
        }
    }
}

fn merge_boxes(boxes: &mut Vec<TileBox>) {
    while boxes.len() > 1 {
        let mut best = (usize::MAX, usize::MAX);
        let mut best_gain = i32::MAX;
        for i in 0..boxes.len() {
            for j in i + 1..boxes.len() {
                let gain = boxes[i].union(&boxes[j]).area() - boxes[i].area() - boxes[j].area();
                if gain < best_gain {
                    best_gain = gain;
                    best = (i, j);
                }
            }
        }

        if best_gain > RECT_OVERHEAD_TILES {
            break;
        }

        let (i, j) = best;
        boxes[i] = boxes[i].union(&boxes[j]);
        boxes.remove(j);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct TileBox {
    x0: i32,
    y0: i32,
    x1: i32,
    y1: i32,
}

impl TileBox {
    fn area(&self) -> i32 {
        (self.x1 - self.x0) * (self.y1 - self.y0)
    }

    fn union(&self, other: &TileBox) -> TileBox {
        TileBox { x0: self.x0.min(other.x0), y0: self.y0.min(other.y0), x1: self.x1.max(other.x1), y1: self.y1.max(other.y1) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tiles(width: usize, height: usize, marks: &[(usize, u64)]) -> DirtyTiles {
        let mut t = DirtyTiles::with_size(width, height);
        for &(row, cols) in marks {
            t.mark_row(row, cols);
        }
        t
    }

    fn rects(t: &DirtyTiles) -> Vec<Rect> {
        let mut r = Vec::new();
        t.to_rects(&mut r);
        r
    }

    #[test]
    fn geometry() {
        let t = DirtyTiles::with_size(1920, 1080);
        assert_eq!((t.tile_width(), t.columns(), t.tile_rows()), (32, 60, 34));
        let t = DirtyTiles::with_size(2048, 100);
        assert_eq!((t.tile_width(), t.columns()), (32, 64));
        let t = DirtyTiles::with_size(2049, 100);
        assert_eq!((t.tile_width(), t.columns()), (64, 33));
        let t = DirtyTiles::with_size(4096, 100);
        assert_eq!((t.tile_width(), t.columns()), (64, 64));
    }

    // Rows a smaller geometry did not cover do not come back when the set grows again.
    #[test]
    fn shrink_then_grow_forgets_old_rows() {
        let mut t = DirtyTiles::with_size(1920, 1080);
        t.mark_row(30, 1 << 40);
        t.reset(800, 600);
        t.set_all();
        t.reset(1920, 1080);
        t.mark_row(0, 1);
        assert_eq!(rects(&t), vec![Rect::new(0, 0, 32, 32)]);
    }

    #[test]
    fn empty_and_all() {
        let mut t = DirtyTiles::with_size(100, 100);
        assert!(t.is_empty());
        assert!(rects(&t).is_empty());
        t.set_all();
        assert_eq!(rects(&t), vec![Rect::new(0, 0, 100, 100)]);
        t.clear();
        assert!(t.is_empty());
    }

    #[test]
    fn single_tile_clipped_at_edge() {
        // 100x70: 4 columns (last 4 px wide), 3 rows (last 6 px high).
        let t = tiles(100, 70, &[(2, 1 << 3)]);
        assert_eq!(rects(&t), vec![Rect::new(96, 64, 4, 6)]);
    }

    #[test]
    fn vertical_runs_join_and_gaps_fill() {
        // Columns 2..5 on rows 1..4: one box.
        let t = tiles(640, 480, &[(1, 0b111100), (2, 0b111100), (3, 0b111100)]);
        assert_eq!(rects(&t), vec![Rect::new(64, 32, 128, 96)]);
        // One-tile gap between columns 0 and 2 is filled.
        let t = tiles(640, 480, &[(0, 0b101)]);
        assert_eq!(rects(&t), vec![Rect::new(0, 0, 96, 32)]);
    }

    #[test]
    fn far_apart_tiles_stay_separate() {
        let t = tiles(1920, 1080, &[(0, 1), (30, 1 << 50)]);
        let r = rects(&t);
        assert_eq!(r, vec![Rect::new(0, 0, 32, 32), Rect::new(1600, 960, 32, 32)]);
    }

    #[test]
    fn close_tiles_merge_into_bounds() {
        // Two tiles diagonally adjacent: bounds 2x2 = 4 tiles, total 2 + 4 overhead >= 4.
        let t = tiles(640, 480, &[(0, 1), (1, 2)]);
        assert_eq!(rects(&t), vec![Rect::new(0, 0, 64, 64)]);
    }

    #[test]
    fn pairwise_merge_when_cheap() {
        // Three far apart groups; two of them adjacent rows with different widths merge.
        let t = tiles(1920, 1080, &[(0, 0b11), (1, 0b111), (20, 1 << 40), (33, 1 << 10)]);
        let r = rects(&t);
        // Rows 0 and 1 (columns 0..3) merge: union 3x2 = 6, areas 2 + 3, gain 1.
        assert!(r.contains(&Rect::new(0, 0, 96, 64)), "{r:?}");
        assert!(r.contains(&Rect::new(1280, 640, 32, 32)), "{r:?}");
        assert!(r.contains(&Rect::new(320, 1056, 32, 24)), "{r:?}");
        assert_eq!(r.len(), 3);
    }

    #[test]
    fn many_boxes_become_bounds() {
        // 25 isolated tiles (every other row, every 4th column).
        let mut marks = Vec::new();
        for i in 0..25usize {
            marks.push(((i / 5) * 2, 1u64 << ((i % 5) * 4)));
        }
        let t = tiles(1920, 1080, &marks);
        assert_eq!(rects(&t), vec![Rect::new(0, 0, 17 * 32, 9 * 32)]);
    }

    #[test]
    fn full_row_of_64_columns() {
        let t = tiles(2048, 64, &[(0, u64::MAX)]);
        assert_eq!(rects(&t), vec![Rect::new(0, 0, 2048, 32)]);
    }

    #[test]
    fn include_and_retarget() {
        let mut a = tiles(640, 480, &[(0, 1)]);
        let b = tiles(640, 480, &[(5, 1 << 7)]);
        a.include(&b);
        assert!(a.intersects(224, 160, 225, 161));
        assert!(a.intersects(0, 0, 1, 1));
        assert!(!a.intersects(32, 0, 224, 160));
        // Another geometry turns the set into everything.
        let c = tiles(800, 600, &[(0, 1)]);
        a.include(&c);
        assert!(a.is_all());
        // Retarget: non-empty becomes all, empty stays empty.
        let mut d = tiles(640, 480, &[(0, 1)]);
        d.retarget(800, 600);
        assert!(d.is_all() && d.width() == 800);
        let mut e = DirtyTiles::with_size(640, 480);
        e.retarget(800, 600);
        assert!(e.is_empty() && e.width() == 800);
        // Including an empty set changes nothing, whatever its geometry.
        let mut f = DirtyTiles::with_size(640, 480);
        f.include(&DirtyTiles::with_size(800, 600));
        assert!(f.is_empty());
        // A non-empty set of another geometry makes even an empty set everything.
        f.include(&c);
        assert!(f.is_all());
    }

    #[test]
    fn intersects_clamps() {
        let t = tiles(100, 100, &[(3, 1 << 3)]);
        assert!(t.intersects(90, 90, 1000, 1000));
        assert!(!t.intersects(-10, -10, 96, 96));
        assert!(!t.intersects(50, 50, 50, 60)); // empty rect
    }

    #[test]
    fn rects_cover_exactly_the_marked_tiles_or_more() {
        // Pseudo-random sets: every marked tile is covered, nothing outside the screen.
        let mut seed = 0x1234_5678u32;
        for _ in 0..200 {
            let mut t = DirtyTiles::with_size(1600, 900);
            for row in 0..t.tile_rows() {
                seed ^= seed << 13;
                seed ^= seed >> 17;
                seed ^= seed << 5;
                if seed.is_multiple_of(3) {
                    let cols = (u64::from(seed) | (u64::from(seed.rotate_left(7)) << 32)) & ((1u64 << t.columns()) - 1);
                    t.mark_row(row, cols & (cols >> 3));
                }
            }
            let r = rects(&t);
            assert!(r.len() <= MAX_RECTS);
            for row in 0..t.tile_rows() {
                let bits = t.row(row);
                for col in 0..t.columns() {
                    if bits & (1 << col) != 0 {
                        let (x, y) = (col * 32, row * 32);
                        assert!(r.iter().any(|q| q.x <= x && x < q.x + q.width && q.y <= y && y < q.y + q.height));
                    }
                }
            }
            for q in &r {
                assert!(q.x + q.width <= 1600 && q.y + q.height <= 900 && q.width > 0 && q.height > 0);
            }
        }
    }
}
