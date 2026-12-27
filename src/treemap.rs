//! Squarified treemap with cushion shading, drawn into a pixel buffer.

use crate::tree::{NONE, Tree};
use eframe::egui::Color32;

#[derive(Clone, Copy, PartialEq, Debug)]
pub struct Area {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

pub struct Tile {
    pub node: u32,
    pub depth: u32,
    pub area: Area,
}

pub struct Treemap {
    pub width: usize,
    pub height: usize,
    pub pixels: Vec<Color32>,
    /// The node under every pixel.
    pub ids: Vec<u32>,
    pub tiles: Vec<Tile>,
}

/// Coefficients of the parabolic bump each nesting level adds: x², x, y², y.
type Surface = [f32; 4];

const FOLDER_COLOR: Color32 = Color32::from_rgb(95, 100, 110);
/// Tiles smaller than this many pixels are merged into their folder.
const MIN_PIXELS: f64 = 0.5;

impl Treemap {
    pub fn render(tree: &Tree, root: u32, width: usize, height: usize, colors: &[Color32]) -> Treemap {
        let mut map = Treemap {
            width,
            height,
            pixels: vec![Color32::from_gray(30); width * height],
            ids: vec![NONE; width * height],
            tiles: Vec::new(),
        };
        let full = Area { x: 0.0, y: 0.0, w: width as f32, h: height as f32 };
        // An explicit stack, because folders can nest deeper than the thread stack allows.
        let mut stack = vec![(root, full, [0.0; 4], 0)];
        while let Some((node, area, mut surface, depth)) = stack.pop() {
            if depth > 0 {
                add_ridge(&mut surface, area, 0.5 * 0.75f32.powi(depth as i32));
            }
            map.tiles.push(Tile { node, depth, area });
            let n = tree.node(node);
            if !n.is_dir() {
                map.fill(node, area, surface, colors[n.ext as usize]);
                continue;
            }
            let rest = squarify(tree, node, area, |child, a| stack.push((child, a, surface, depth + 1)));
            map.fill(node, rest, surface, FOLDER_COLOR);
        }
        map
    }

    pub fn at(&self, x: usize, y: usize) -> Option<u32> {
        if x >= self.width || y >= self.height {
            return None;
        }
        Some(self.ids[y * self.width + x]).filter(|&i| i != NONE)
    }

    fn fill(&mut self, node: u32, a: Area, s: Surface, color: Color32) {
        let (x0, x1) = (a.x.round() as usize, ((a.x + a.w).round() as usize).min(self.width));
        let (y0, y1) = (a.y.round() as usize, ((a.y + a.h).round() as usize).min(self.height));
        for y in y0..y1 {
            let ny = -(2.0 * s[2] * (y as f32 + 0.5) + s[3]);
            for x in x0..x1 {
                let nx = -(2.0 * s[0] * (x as f32 + 0.5) + s[1]);
                let light = (nx * 0.09759 + ny * 0.19518 + 0.9759) / (nx * nx + ny * ny + 1.0).sqrt();
                let k = 0.2 + 0.9 * light.max(0.0);
                let shade = |c: u8| (c as f32 * k).min(255.0) as u8;
                let at = y * self.width + x;
                self.pixels[at] = Color32::from_rgb(shade(color.r()), shade(color.g()), shade(color.b()));
                self.ids[at] = node;
            }
        }
    }
}

fn add_ridge(s: &mut Surface, a: Area, h: f32) {
    for (i, lo, len) in [(0, a.x, a.w), (2, a.y, a.h)] {
        if len > 0.0 {
            s[i] -= 4.0 * h / len;
            s[i + 1] += 4.0 * h * (2.0 * lo + len) / len;
        }
    }
}

/// Divides `area` among the children in rows with tiles as square as possible.
/// Returns the leftover space belonging to children too small to draw.
fn squarify(tree: &Tree, node: u32, area: Area, mut place: impl FnMut(u32, Area)) -> Area {
    let total = tree.node(node).alloc as f64;
    let (mut x, mut y, mut w, mut h) = (area.x as f64, area.y as f64, area.w as f64, area.h as f64);
    if total <= 0.0 {
        return area;
    }
    let scale = w * h / total;
    let mut children = tree
        .children(node)
        .map(|c| (c, tree.node(c).alloc as f64 * scale))
        .take_while(|&(_, px)| px >= MIN_PIXELS)
        .peekable();
    let mut row: Vec<(u32, f64)> = Vec::new();
    while children.peek().is_some() {
        let side = w.min(h);
        if side <= 0.0 {
            break;
        }
        row.clear();
        let mut sum = 0.0;
        let mut worst = f64::INFINITY;
        // Children come largest first, so only the row's first and last item matter.
        while let Some(&(c, px)) = children.peek() {
            let largest = row.first().map_or(px, |r| r.1);
            let s2 = (sum + px) * (sum + px);
            let ratio = (side * side * largest / s2).max(s2 / (side * side * px));
            if ratio > worst {
                break;
            }
            worst = ratio;
            sum += px;
            row.push((c, px));
            children.next();
        }
        let vertical = w >= h;
        let thick = (sum / side).min(if vertical { w } else { h });
        let mut along = 0.0;
        for &(c, px) in &row {
            let len = px / sum * side;
            let a = if vertical { (x, y + along, thick, len) } else { (x + along, y, len, thick) };
            place(c, Area { x: a.0 as f32, y: a.1 as f32, w: a.2 as f32, h: a.3 as f32 });
            along += len;
        }
        if vertical {
            x += thick;
            w -= thick;
        } else {
            y += thick;
            h -= thick;
        }
    }
    Area { x: x as f32, y: y as f32, w: w as f32, h: h as f32 }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tree::{DIR, Entry, push_name};

    fn tree(items: &[(u32, u8, u64)]) -> Tree {
        let mut names = Vec::new();
        let entries = items
            .iter()
            .map(|&(parent, flags, alloc)| {
                let (name_off, name_len) = push_name(&mut names, "f.x");
                Entry { name_off, name_len, flags, parent, size: alloc, alloc, mtime: 0 }
            })
            .collect();
        Tree::build(names, entries, 0, "X:\\".into())
    }

    #[test]
    fn areas_match_sizes() {
        let t = tree(&[(NONE, DIR, 0), (0, DIR, 0), (0, 0, 300), (1, 0, 500), (1, 0, 200), (0, 0, 0)]);
        let m = Treemap::render(&t, 0, 200, 100, &[Color32::RED]);
        assert!(m.ids.iter().all(|&i| i != NONE), "every pixel is covered");
        for (node, share) in [(2, 0.3), (3, 0.5), (4, 0.2)] {
            let got = m.ids.iter().filter(|&&i| i == node).count() as f64 / 20_000.0;
            assert!((got - share).abs() < 0.02, "node {node}: {got} instead of {share}");
        }
        assert_eq!(m.at(200, 0), None);
    }

    #[test]
    fn handles_extremes() {
        // Very deep nesting, very many tiny files, and nothing at all.
        let mut deep = vec![(NONE, DIR, 0)];
        deep.extend((0..50_000).map(|i| (i, DIR, 0)));
        deep.push((50_000, 0, 1));
        Treemap::render(&tree(&deep), 0, 64, 64, &[Color32::RED]);
        let mut many = vec![(NONE, DIR, 0)];
        many.extend((0..100_000).map(|_| (0, 0, 1)));
        let m = Treemap::render(&tree(&many), 0, 100, 100, &[Color32::RED]);
        assert!(m.ids.iter().all(|&i| i == 0));
        Treemap::render(&tree(&[(NONE, DIR, 0)]), 0, 10, 10, &[]);
        Treemap::render(&tree(&[(NONE, DIR, 0)]), 0, 0, 0, &[]);
    }
}
