//! tmux-style binary split tree for the panes of one tab.

use ratatui::layout::Rect;

pub type PaneId = u64;

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Dir {
    /// Children sit side by side (a vertical divider between them).
    Horizontal,
    /// Children are stacked (a horizontal divider between them).
    Vertical,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Side {
    Left,
    Right,
    Up,
    Down,
}

#[derive(Debug, Clone)]
pub enum Node {
    Leaf(PaneId),
    Split { dir: Dir, ratio: f32, a: Box<Node>, b: Box<Node> },
}

/// A draggable boundary between the two children of a split.
#[derive(Debug, Clone)]
pub struct Divider {
    /// Path from the root to the split (false = first child, true = second).
    pub path: Vec<bool>,
    pub dir: Dir,
    /// Area covered by the whole split.
    pub area: Rect,
    /// Cells that grab the divider.
    pub grab: Rect,
}

pub const MIN_W: u16 = 6;
pub const MIN_H: u16 = 3;

fn split_area(dir: Dir, ratio: f32, area: Rect) -> (Rect, Rect) {
    match dir {
        Dir::Horizontal => {
            let w = area.width;
            let mut first = (w as f32 * ratio).round() as u16;
            if w >= MIN_W * 2 {
                first = first.clamp(MIN_W, w - MIN_W);
            } else {
                first = w / 2;
            }
            (
                Rect::new(area.x, area.y, first, area.height),
                Rect::new(area.x + first, area.y, w - first, area.height),
            )
        }
        Dir::Vertical => {
            let h = area.height;
            let mut first = (h as f32 * ratio).round() as u16;
            if h >= MIN_H * 2 {
                first = first.clamp(MIN_H, h - MIN_H);
            } else {
                first = h / 2;
            }
            (
                Rect::new(area.x, area.y, area.width, first),
                Rect::new(area.x, area.y + first, area.width, h - first),
            )
        }
    }
}

impl Node {
    pub fn panes(&self) -> Vec<PaneId> {
        match self {
            Node::Leaf(id) => vec![*id],
            Node::Split { a, b, .. } => {
                let mut v = a.panes();
                v.extend(b.panes());
                v
            }
        }
    }

    pub fn contains(&self, id: PaneId) -> bool {
        match self {
            Node::Leaf(p) => *p == id,
            Node::Split { a, b, .. } => a.contains(id) || b.contains(id),
        }
    }

    pub fn rects(&self, area: Rect) -> Vec<(PaneId, Rect)> {
        let mut out = Vec::new();
        self.collect_rects(area, &mut out);
        out
    }

    fn collect_rects(&self, area: Rect, out: &mut Vec<(PaneId, Rect)>) {
        match self {
            Node::Leaf(id) => out.push((*id, area)),
            Node::Split { dir, ratio, a, b } => {
                let (ra, rb) = split_area(*dir, *ratio, area);
                a.collect_rects(ra, out);
                b.collect_rects(rb, out);
            }
        }
    }

    pub fn dividers(&self, area: Rect) -> Vec<Divider> {
        let mut out = Vec::new();
        self.collect_dividers(area, &mut Vec::new(), &mut out);
        out
    }

    fn collect_dividers(&self, area: Rect, path: &mut Vec<bool>, out: &mut Vec<Divider>) {
        if let Node::Split { dir, ratio, a, b } = self {
            let (ra, rb) = split_area(*dir, *ratio, area);
            // Each pane draws its own border, so the boundary is two cells
            // thick: the last line of `a` and the first line of `b`.
            let grab = match dir {
                Dir::Horizontal => {
                    Rect::new(rb.x.saturating_sub(1), area.y, 2.min(area.width), area.height)
                }
                Dir::Vertical => {
                    Rect::new(area.x, rb.y.saturating_sub(1), area.width, 2.min(area.height))
                }
            };
            out.push(Divider { path: path.clone(), dir: *dir, area, grab });
            path.push(false);
            a.collect_dividers(ra, path, out);
            path.pop();
            path.push(true);
            b.collect_dividers(rb, path, out);
            path.pop();
        }
    }

    fn at_path_mut(&mut self, path: &[bool]) -> Option<&mut Node> {
        let mut node = self;
        for &second in path {
            match node {
                Node::Split { a, b, .. } => node = if second { b } else { a },
                Node::Leaf(_) => return None,
            }
        }
        Some(node)
    }

    /// Move the divider of the split at `path` so that it sits at screen
    /// column/row `pos`.
    pub fn drag_divider(&mut self, path: &[bool], area: Rect, pos: u16) {
        if let Some(Node::Split { dir, ratio, .. }) = self.at_path_mut(path) {
            let (start, len) = match dir {
                Dir::Horizontal => (area.x, area.width),
                Dir::Vertical => (area.y, area.height),
            };
            if len > 0 {
                let offset = pos.saturating_sub(start) as f32 + 0.5;
                *ratio = (offset / len as f32).clamp(0.05, 0.95);
            }
        }
    }

    /// Replace leaf `target` with a split holding `target` and `new`.
    pub fn split(&mut self, target: PaneId, new: PaneId, dir: Dir) -> bool {
        match self {
            Node::Leaf(id) if *id == target => {
                *self = Node::Split {
                    dir,
                    ratio: 0.5,
                    a: Box::new(Node::Leaf(target)),
                    b: Box::new(Node::Leaf(new)),
                };
                true
            }
            Node::Leaf(_) => false,
            Node::Split { a, b, .. } => a.split(target, new, dir) || b.split(target, new, dir),
        }
    }

    /// Remove leaf `target`, collapsing its parent split. Returns false when
    /// the pane is not found or is the root leaf (the caller closes the tab).
    pub fn remove(&mut self, target: PaneId) -> bool {
        let replacement = match self {
            Node::Leaf(_) => return false,
            Node::Split { a, b, .. } => {
                if matches!(**a, Node::Leaf(id) if id == target) {
                    Some((**b).clone())
                } else if matches!(**b, Node::Leaf(id) if id == target) {
                    Some((**a).clone())
                } else {
                    None
                }
            }
        };
        if let Some(node) = replacement {
            *self = node;
            return true;
        }
        match self {
            Node::Split { a, b, .. } => a.remove(target) || b.remove(target),
            Node::Leaf(_) => false,
        }
    }

    /// Grow/shrink the nearest enclosing split of matching orientation by
    /// moving its divider `cells` toward `side`.
    pub fn resize(&mut self, target: PaneId, side: Side, cells: u16, area: Rect) -> bool {
        let Node::Split { dir, ratio, a, b } = self else {
            return false;
        };
        let (ra, rb) = split_area(*dir, *ratio, area);
        // Prefer the deepest matching split.
        if a.contains(target) && a.resize(target, side, cells, ra) {
            return true;
        }
        if b.contains(target) && b.resize(target, side, cells, rb) {
            return true;
        }
        let (len, delta) = match (*dir, side) {
            (Dir::Horizontal, Side::Left) => (area.width, -(cells as f32)),
            (Dir::Horizontal, Side::Right) => (area.width, cells as f32),
            (Dir::Vertical, Side::Up) => (area.height, -(cells as f32)),
            (Dir::Vertical, Side::Down) => (area.height, cells as f32),
            _ => return false,
        };
        if len == 0 {
            return false;
        }
        *ratio = (*ratio + delta / len as f32).clamp(0.05, 0.95);
        true
    }
}

/// `items` laid out along `dir`, every one getting the same share.
fn chain(dir: Dir, mut items: Vec<Node>) -> Option<Node> {
    let count = items.len();
    if count <= 1 {
        return items.pop();
    }
    let first = items.remove(0);
    let rest = chain(dir, items)?;
    Some(Node::Split { dir, ratio: 1.0 / count as f32, a: Box::new(first), b: Box::new(rest) })
}

/// Tile panes in a near-square grid: 2 -> side by side, 4 -> 2x2, 6 -> 3x2.
pub fn grid(panes: &[PaneId]) -> Option<Node> {
    let count = panes.len();
    let cols = (1..=count).find(|c| c * c >= count)?;
    let rows = count.div_ceil(cols);
    // Spread the panes over the rows as evenly as possible.
    let (base, extra) = (count / rows, count % rows);
    let mut next = panes.iter().map(|id| Node::Leaf(*id));
    let lines = (0..rows)
        .filter_map(|row| {
            let width = base + usize::from(row < extra);
            chain(Dir::Horizontal, next.by_ref().take(width).collect())
        })
        .collect();
    chain(Dir::Vertical, lines)
}

/// The pane adjacent to `from` in direction `side`, judged geometrically.
pub fn neighbor(rects: &[(PaneId, Rect)], from: PaneId, side: Side) -> Option<PaneId> {
    let cur = rects.iter().find(|(id, _)| *id == from)?.1;
    let overlap = |a0: u16, a1: u16, b0: u16, b1: u16| a1.min(b1).saturating_sub(a0.max(b0));
    // Reversed so that, among equally good candidates, the top/left-most
    // pane wins (`max_by_key` keeps the last maximum).
    rects
        .iter()
        .rev()
        .filter(|(id, _)| *id != from)
        .filter_map(|(id, r)| {
            let (adjacent, shared) = match side {
                Side::Left => (
                    r.right() == cur.left(),
                    overlap(r.top(), r.bottom(), cur.top(), cur.bottom()),
                ),
                Side::Right => (
                    r.left() == cur.right(),
                    overlap(r.top(), r.bottom(), cur.top(), cur.bottom()),
                ),
                Side::Up => (
                    r.bottom() == cur.top(),
                    overlap(r.left(), r.right(), cur.left(), cur.right()),
                ),
                Side::Down => (
                    r.top() == cur.bottom(),
                    overlap(r.left(), r.right(), cur.left(), cur.right()),
                ),
            };
            (adjacent && shared > 0).then_some((*id, shared))
        })
        .max_by_key(|(_, shared)| *shared)
        .map(|(id, _)| id)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_remove_and_neighbors() {
        let area = Rect::new(0, 0, 100, 40);
        let mut root = Node::Leaf(1);
        assert!(root.split(1, 2, Dir::Horizontal));
        assert!(root.split(2, 3, Dir::Vertical));
        let rects = root.rects(area);
        assert_eq!(rects.len(), 3);
        let total: u32 = rects.iter().map(|(_, r)| r.width as u32 * r.height as u32).sum();
        assert_eq!(total, 100 * 40);

        assert_eq!(neighbor(&rects, 1, Side::Right), Some(2));
        assert_eq!(neighbor(&rects, 2, Side::Down), Some(3));
        assert_eq!(neighbor(&rects, 3, Side::Left), Some(1));
        assert_eq!(neighbor(&rects, 1, Side::Left), None);

        assert_eq!(root.dividers(area).len(), 2);
        assert!(root.resize(3, Side::Left, 10, area));
        assert!(root.rects(area)[0].1.width < 50);

        assert!(root.remove(2));
        assert_eq!(root.panes(), vec![1, 3]);
        assert!(root.remove(1));
        assert!(matches!(root, Node::Leaf(3)));
        assert!(!root.remove(3));
    }

    #[test]
    fn grid_tiles_evenly() {
        let area = Rect::new(0, 0, 100, 40);
        assert!(grid(&[]).is_none());
        assert!(matches!(grid(&[7]), Some(Node::Leaf(7))));
        let four = grid(&[1, 2, 3, 4]).unwrap();
        let rects = four.rects(area);
        assert_eq!(rects.len(), 4);
        for (_, r) in &rects {
            assert_eq!((r.width, r.height), (50, 20));
        }
        assert_eq!(neighbor(&rects, 1, Side::Right), Some(2));
        assert_eq!(neighbor(&rects, 1, Side::Down), Some(3));
        let five = grid(&[1, 2, 3, 4, 5]).unwrap();
        assert_eq!(five.panes(), vec![1, 2, 3, 4, 5]);
        let widths: Vec<u16> = grid(&[1, 2, 3]).unwrap().rects(area).iter().map(|(_, r)| r.width).collect();
        assert_eq!(widths, vec![50, 50, 100]);
    }
}
