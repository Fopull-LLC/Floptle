//! Edits over a vector layer's shapes as a set: picking them up together,
//! stacking order, mirroring, groups, recolouring, removing nodes, and turning
//! a freehand stroke into a shape. The editor's Select and Reshape tools call
//! these; nothing here knows about a canvas or a pointer.

use crate::vector::{Affine, NodeKind, Paint, VNode, VPath};

/// Which way a stacking-order change goes.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Arrange {
    /// One place up.
    Forward,
    /// One place down.
    Backward,
    /// Above everything.
    Front,
    /// Below everything.
    Back,
}

/// Restack the shapes at `sel` (indices into `paths`) and return where they
/// ended up, in order. A selection of several moves as a block and keeps its
/// own order.
pub fn arrange(paths: &mut Vec<VPath>, sel: &[usize], how: Arrange) -> Vec<usize> {
    let n = paths.len();
    let mut picked = vec![false; n];
    for &i in sel {
        if i < n {
            picked[i] = true;
        }
    }
    let mut order: Vec<usize> = (0..n).collect();
    match how {
        Arrange::Front | Arrange::Back => {
            let (mine, rest): (Vec<usize>, Vec<usize>) = order.iter().partition(|&&i| picked[i]);
            order = if how == Arrange::Front { [rest, mine].concat() } else { [mine, rest].concat() };
        }
        Arrange::Forward => {
            // From the top down, so a block of picked shapes moves up together.
            for i in (0..n.saturating_sub(1)).rev() {
                if picked[order[i]] && !picked[order[i + 1]] {
                    order.swap(i, i + 1);
                }
            }
        }
        Arrange::Backward => {
            for i in 1..n {
                if picked[order[i]] && !picked[order[i - 1]] {
                    order.swap(i - 1, i);
                }
            }
        }
    }
    let mut old: Vec<Option<VPath>> = std::mem::take(paths).into_iter().map(Some).collect();
    *paths = order.iter().map(|&i| old[i].take().expect("each index once")).collect();
    order.iter().enumerate().filter(|(_, i)| picked[**i]).map(|(at, _)| at).collect()
}

/// The box round the shapes at `sel`, outlines included: (x0, y0, x1, y1).
pub fn bounds(paths: &[VPath], sel: &[usize]) -> Option<(f32, f32, f32, f32)> {
    sel.iter().filter_map(|&i| paths.get(i)?.extent()).reduce(|a, b| (a.0.min(b.0), a.1.min(b.1), a.2.max(b.2), a.3.max(b.3)))
}

/// Mirror the shapes at `sel` across the middle of their own box, left to
/// right (`horizontal`) or top to bottom. They stay where they were.
pub fn flip(paths: &mut [VPath], sel: &[usize], horizontal: bool) {
    let Some((x0, y0, x1, y1)) = bounds(paths, sel) else { return };
    let m = if horizontal {
        Affine([-1.0, 0.0, 0.0, 1.0, x0 + x1, 0.0])
    } else {
        Affine([1.0, 0.0, 0.0, -1.0, 0.0, y0 + y1])
    };
    for &i in sel {
        if let Some(p) = paths.get_mut(i) {
            p.transform(&m);
        }
    }
}

/// `sel` grown to whole groups: picking one shape of a group picks the group.
pub fn expand_groups(paths: &[VPath], sel: &[usize]) -> Vec<usize> {
    let groups: Vec<u32> = sel.iter().filter_map(|&i| paths.get(i)).map(|p| p.group).filter(|g| *g != 0).collect();
    let mut out: Vec<usize> = (0..paths.len())
        .filter(|&i| sel.contains(&i) || (paths[i].group != 0 && groups.contains(&paths[i].group)))
        .collect();
    out.dedup();
    out
}

/// Make the shapes at `sel` one group. Returns the group's number (0 when
/// there were fewer than two shapes to group).
pub fn group(paths: &mut [VPath], sel: &[usize]) -> u32 {
    let sel: Vec<usize> = sel.iter().copied().filter(|&i| i < paths.len()).collect();
    if sel.len() < 2 {
        return 0;
    }
    let id = paths.iter().map(|p| p.group).max().unwrap_or(0) + 1;
    for i in sel {
        paths[i].group = id;
    }
    id
}

/// Take the shapes at `sel` out of their groups.
pub fn ungroup(paths: &mut [VPath], sel: &[usize]) {
    for &i in sel {
        if let Some(p) = paths.get_mut(i) {
            p.group = 0;
        }
    }
}

/// How a fill is coloured, as the toolbar offers it: one colour, or a
/// two-colour ramp across the shape, down it, or out from its middle.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum FillStyle {
    #[default]
    Solid,
    Horizontal,
    Vertical,
    Radial,
}

impl FillStyle {
    pub const ALL: [FillStyle; 4] = [FillStyle::Solid, FillStyle::Horizontal, FillStyle::Vertical, FillStyle::Radial];

    pub fn label(self) -> &'static str {
        match self {
            FillStyle::Solid => "Solid",
            FillStyle::Horizontal => "Horizontal gradient",
            FillStyle::Vertical => "Vertical gradient",
            FillStyle::Radial => "Radial gradient",
        }
    }
}

/// The box a shape's fill covers, without its outline.
fn fill_box(p: &VPath) -> Option<(f32, f32, f32, f32)> {
    let pad = p.stroke.as_ref().map_or(0.0, |s| s.width) * 0.5;
    p.extent().map(|(x0, y0, x1, y1)| (x0 + pad, y0 + pad, x1 - pad, y1 - pad))
}

/// A paint in `style` from `a` to `b`, fitted to the shape's own box.
pub fn paint_for(p: &VPath, style: FillStyle, a: [u8; 4], b: [u8; 4]) -> Paint {
    let stops = vec![(0.0, a), (1.0, b)];
    let Some((x0, y0, x1, y1)) = fill_box(p) else { return Paint::Solid(a) };
    let (cx, cy) = ((x0 + x1) * 0.5, (y0 + y1) * 0.5);
    match style {
        FillStyle::Solid => Paint::Solid(a),
        FillStyle::Horizontal => Paint::Linear { a: [x0, cy], b: [x1, cy], stops },
        FillStyle::Vertical => Paint::Linear { a: [cx, y0], b: [cx, y1], stops },
        FillStyle::Radial => Paint::Radial { c: [cx, cy], r: ((x1 - x0).max(y1 - y0) * 0.5).max(0.5), stops },
    }
}

/// Read a paint back as the toolbar shows it: its style and its two colours
/// (the first and last stop of a gradient).
pub fn style_of(paint: &Paint) -> (FillStyle, [u8; 4], [u8; 4]) {
    match paint {
        Paint::Solid(c) => (FillStyle::Solid, *c, *c),
        Paint::Linear { a, b, stops } => {
            let style = if (b[0] - a[0]).abs() >= (b[1] - a[1]).abs() { FillStyle::Horizontal } else { FillStyle::Vertical };
            (style, ends(stops).0, ends(stops).1)
        }
        Paint::Radial { stops, .. } => (FillStyle::Radial, ends(stops).0, ends(stops).1),
    }
}

fn ends(stops: &[(f32, [u8; 4])]) -> ([u8; 4], [u8; 4]) {
    let first = stops.first().map_or([0, 0, 0, 255], |s| s.1);
    (first, stops.last().map_or(first, |s| s.1))
}

/// Colour the shape the fill bucket was clicked on. An open line with no
/// fill is a line, so its outline takes the colour; anything else is filled.
pub fn fill_shape(p: &mut VPath, style: FillStyle, a: [u8; 4], b: [u8; 4]) {
    if p.fill.is_none()
        && !p.closed
        && let Some(s) = p.stroke.as_mut()
    {
        s.color = a;
        return;
    }
    p.fill = Some(paint_for(p, style, a, b));
}

/// Remove `nodes` from a shape's outline. Returns false when too few are left
/// for a shape at all (fewer than two), and the shape should go.
pub fn delete_nodes(p: &mut VPath, nodes: &[usize]) -> bool {
    let mut i = 0;
    p.nodes.retain(|_| {
        let keep = !nodes.contains(&i);
        i += 1;
        keep
    });
    if p.nodes.len() < 2 {
        return false;
    }
    if p.closed && p.nodes.len() == 2 {
        p.closed = false;
    }
    true
}

/// Ramer–Douglas–Peucker: the points of a polyline worth keeping, within `eps`.
fn simplify(pts: &[(f32, f32)], eps: f32) -> Vec<(f32, f32)> {
    if pts.len() < 3 {
        return pts.to_vec();
    }
    let mut keep = vec![false; pts.len()];
    keep[0] = true;
    keep[pts.len() - 1] = true;
    let mut stack = vec![(0usize, pts.len() - 1)];
    while let Some((a, b)) = stack.pop() {
        let (ax, ay) = pts[a];
        let (bx, by) = pts[b];
        let (dx, dy) = (bx - ax, by - ay);
        let len = (dx * dx + dy * dy).sqrt();
        let mut far = (0.0f32, a);
        for (i, &(x, y)) in pts.iter().enumerate().take(b).skip(a + 1) {
            let d = if len < 1e-6 { (x - ax).hypot(y - ay) } else { ((x - ax) * dy - (y - ay) * dx).abs() / len };
            if d > far.0 {
                far = (d, i);
            }
        }
        if far.0 > eps {
            keep[far.1] = true;
            stack.push((a, far.1));
            stack.push((far.1, b));
        }
    }
    pts.iter().zip(keep).filter(|(_, k)| *k).map(|(p, _)| *p).collect()
}

/// A freehand stroke, `width` across, as one smooth filled shape with a
/// handful of curve nodes: the vector brush. `points` are where the pointer
/// went. `None` for an empty stroke.
///
/// The pointer's path is thinned to the points that shape it, and each of
/// those is pushed out half the width either side, with a round end at each
/// tip. Those points become curve nodes, whose handles come from their
/// neighbours. Hundreds of pointer samples become a few dozen nodes you can
/// reshape.
pub fn brush_path(points: &[(f32, f32)], width: f32, color: [u8; 4]) -> Option<VPath> {
    let hw = (width * 0.5).max(0.5);
    let mut pts: Vec<(f32, f32)> = Vec::with_capacity(points.len());
    for &p in points {
        if pts.last().is_none_or(|l: &(f32, f32)| (l.0 - p.0).hypot(l.1 - p.1) >= 0.5) {
            pts.push(p);
        }
    }
    let first = *pts.first()?;
    let mut shape = if pts.len() < 2 || pts.iter().all(|p| (p.0 - first.0).hypot(p.1 - first.1) < hw * 0.5) {
        // A dab: a round spot.
        VPath::ellipse(first.0, first.1, hw, hw)
    } else {
        // The spine: the few points that shape the line, as a smooth curve.
        let spine = simplify(&pts, (hw * 0.2).clamp(0.4, 1.5));
        let n = spine.len();
        // Each spine point pushed out half the width either side, square to
        // the line there (the way its neighbours run). Curve nodes through
        // those follow the spine's own curve, so the edges stay as smooth as
        // the line and there are only twice as many nodes as it has.
        let mut left = Vec::with_capacity(n);
        let mut right = Vec::with_capacity(n);
        for i in 0..n {
            let a = spine[i.saturating_sub(1)];
            let b = spine[(i + 1).min(n - 1)];
            let (dx, dy) = (b.0 - a.0, b.1 - a.1);
            let l = (dx * dx + dy * dy).sqrt().max(1e-6);
            let (nx, ny) = (-dy / l * hw, dx / l * hw);
            left.push((spine[i].0 + nx, spine[i].1 + ny));
            right.push((spine[i].0 - nx, spine[i].1 - ny));
        }
        // A round end: three points on the half circle from one side to the other.
        let cap = |c: (f32, f32), from: (f32, f32)| -> Vec<(f32, f32)> {
            let a0 = (from.1 - c.1).atan2(from.0 - c.0);
            (1..4)
                .map(|k| {
                    let a = a0 - std::f32::consts::PI * k as f32 / 4.0;
                    (c.0 + hw * a.cos(), c.1 + hw * a.sin())
                })
                .collect()
        };
        let mut ring = left.clone();
        ring.extend(cap(spine[n - 1], left[n - 1]));
        ring.extend(right.iter().rev());
        ring.extend(cap(spine[0], right[0]));
        VPath { nodes: ring.iter().map(|&(x, y)| VNode { kind: NodeKind::Curve, ..VNode::corner(x, y) }).collect(), ..Default::default() }
    };
    shape.fill = Some(Paint::Solid(color));
    shape.stroke = None;
    Some(shape)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vector::{hit_shape, Stroke};

    fn row() -> Vec<VPath> {
        // Three overlapping squares, left to right, bottom to top.
        (0..3).map(|i| VPath::rect(i as f32 * 10.0, 0.0, 20.0, 20.0)).collect()
    }

    fn xs(paths: &[VPath]) -> Vec<f32> {
        paths.iter().map(|p| p.nodes[0].p[0]).collect()
    }

    #[test]
    fn a_click_picks_the_topmost_shape_under_it() {
        let paths = row();
        assert_eq!(hit_shape(&paths, 15.0, 10.0, 0.5), Some(1), "the overlap of 0 and 1 is 1's");
        assert_eq!(hit_shape(&paths, 25.0, 10.0, 0.5), Some(2));
        assert_eq!(hit_shape(&paths, 5.0, 10.0, 0.5), Some(0));
        assert_eq!(hit_shape(&paths, 60.0, 10.0, 0.5), None, "outside every box");
        // An unfilled outline is picked on its line, not in its hollow.
        let mut ring = VPath::ellipse(50.0, 50.0, 20.0, 20.0);
        ring.fill = None;
        ring.stroke = Some(Stroke { width: 4.0, ..Default::default() });
        let paths = vec![ring];
        assert_eq!(hit_shape(&paths, 50.0, 50.0, 1.0), None, "the hollow middle");
        assert_eq!(hit_shape(&paths, 71.0, 50.0, 1.0), Some(0), "on the line");
        // A hole is not the shape.
        let mut donut = VPath::rect(0.0, 0.0, 30.0, 30.0);
        donut.more = vec![VPath::rect(10.0, 10.0, 10.0, 10.0).nodes];
        donut.even_odd = true;
        assert!(!donut.hit(15.0, 15.0, 0.5));
        assert!(donut.hit(5.0, 15.0, 0.5));
    }

    #[test]
    fn arranging_moves_the_selection_through_the_stack() {
        let mut p = row();
        assert_eq!(arrange(&mut p, &[0], Arrange::Forward), vec![1]);
        assert_eq!(xs(&p), vec![10.0, 0.0, 20.0]);
        assert_eq!(arrange(&mut p, &[1], Arrange::Front), vec![2]);
        assert_eq!(xs(&p), vec![10.0, 20.0, 0.0]);
        assert_eq!(arrange(&mut p, &[2], Arrange::Back), vec![0]);
        assert_eq!(xs(&p), vec![0.0, 10.0, 20.0]);
        assert_eq!(arrange(&mut p, &[2], Arrange::Backward), vec![1]);
        assert_eq!(xs(&p), vec![0.0, 20.0, 10.0]);
        // Two together keep their order and move as one.
        let mut p = row();
        assert_eq!(arrange(&mut p, &[0, 1], Arrange::Forward), vec![1, 2]);
        assert_eq!(xs(&p), vec![20.0, 0.0, 10.0]);
        // Already on top: nowhere to go.
        assert_eq!(arrange(&mut p, &[2], Arrange::Forward), vec![2]);
        // Two already on top stay as they are, in their own order.
        let mut p = row();
        assert_eq!(arrange(&mut p, &[1, 2], Arrange::Forward), vec![1, 2]);
        assert_eq!(xs(&p), vec![0.0, 10.0, 20.0]);
    }

    #[test]
    fn flipping_mirrors_in_place() {
        let mut p = vec![VPath::polygon(20.0, 20.0, 10.0, 3)];
        p[0].fill = Some(Paint::Linear { a: [10.0, 20.0], b: [30.0, 20.0], stops: vec![(0.0, [0; 4]), (1.0, [255; 4])] });
        let before = bounds(&p, &[0]).unwrap();
        let tip = p[0].nodes[0].p;
        flip(&mut p, &[0], false);
        let after = bounds(&p, &[0]).unwrap();
        for (a, b) in [(before.0, after.0), (before.1, after.1), (before.2, after.2), (before.3, after.3)] {
            assert!((a - b).abs() < 1e-3, "the box stays put: {before:?} vs {after:?}");
        }
        assert!((p[0].nodes[0].p[1] - (before.1 + before.3 - tip[1])).abs() < 1e-3, "the point at the top went to the bottom");
        flip(&mut p, &[0], true);
        let side = bounds(&p, &[0]).unwrap();
        assert!((side.0 - before.0).abs() < 1e-3 && (side.2 - before.2).abs() < 1e-3, "left to right in place too: {side:?}");
        let Some(Paint::Linear { a, b, .. }) = &p[0].fill else { panic!() };
        assert!(a[0] > b[0], "a ramp flipped left to right runs the other way");
    }

    #[test]
    fn groups_pick_up_together_and_come_apart() {
        let mut p = row();
        p.push(VPath::rect(50.0, 0.0, 5.0, 5.0));
        let g = group(&mut p, &[0, 2]);
        assert_ne!(g, 0);
        assert_eq!(expand_groups(&p, &[2]), vec![0, 2]);
        assert_eq!(expand_groups(&p, &[1]), vec![1], "an ungrouped shape is on its own");
        let g2 = group(&mut p, &[1, 3]);
        assert_ne!(g2, g, "a new group is a new number");
        assert_eq!(group(&mut p, &[1]), 0, "one shape is not a group");
        ungroup(&mut p, &[0, 2]);
        assert_eq!(expand_groups(&p, &[2]), vec![2]);
    }

    #[test]
    fn the_bucket_fills_a_shape_or_colours_a_line() {
        let mut r = VPath::rect(0.0, 0.0, 40.0, 20.0);
        fill_shape(&mut r, FillStyle::Solid, [1, 2, 3, 255], [9, 9, 9, 255]);
        assert_eq!(r.fill, Some(Paint::Solid([1, 2, 3, 255])));
        fill_shape(&mut r, FillStyle::Horizontal, [1, 2, 3, 255], [9, 9, 9, 255]);
        let Some(Paint::Linear { a, b, .. }) = &r.fill else { panic!("{:?}", r.fill) };
        assert_eq!((a[0], b[0]), (0.0, 40.0), "the ramp spans the shape");
        assert_eq!(style_of(r.fill.as_ref().unwrap()), (FillStyle::Horizontal, [1, 2, 3, 255], [9, 9, 9, 255]));
        fill_shape(&mut r, FillStyle::Radial, [1, 2, 3, 255], [9, 9, 9, 255]);
        assert_eq!(style_of(r.fill.as_ref().unwrap()).0, FillStyle::Radial);
        let mut line = VPath::line(0.0, 0.0, 10.0, 10.0, Stroke::default());
        fill_shape(&mut line, FillStyle::Solid, [7, 7, 7, 255], [0; 4]);
        assert!(line.fill.is_none(), "a line is not filled");
        assert_eq!(line.stroke.unwrap().color, [7, 7, 7, 255]);
    }

    /// A filled shape whose colour was changed goes out to SVG and comes back
    /// with the new colour, gradient included.
    #[test]
    fn a_new_fill_survives_the_svg_round_trip() {
        let mut img = crate::Image::new(64, 32, crate::Mode::Vector);
        let mut a = VPath::rect(2.0, 2.0, 30.0, 20.0);
        fill_shape(&mut a, FillStyle::Solid, [10, 200, 30, 255], [0; 4]);
        let mut b = VPath::ellipse(45.0, 15.0, 10.0, 10.0);
        fill_shape(&mut b, FillStyle::Vertical, [255, 0, 0, 255], [0, 0, 255, 255]);
        img.layers = vec![crate::Layer::vector("Shapes")];
        img.layers[0].kind = crate::LayerKind::Vector { paths: vec![a, b] };
        let back = crate::svg::import(crate::svg::export(&img, 0).as_bytes()).expect("parse").image;
        let crate::LayerKind::Vector { paths } = &back.layers[0].kind else { panic!() };
        assert_eq!(paths[0].fill, Some(Paint::Solid([10, 200, 30, 255])));
        let (style, top, bottom) = style_of(paths[1].fill.as_ref().unwrap());
        assert_eq!((style, top, bottom), (FillStyle::Vertical, [255, 0, 0, 255], [0, 0, 255, 255]));
    }

    #[test]
    fn deleting_nodes_keeps_a_shape_until_too_few_are_left() {
        let mut p = VPath::rect(0.0, 0.0, 10.0, 10.0);
        assert!(delete_nodes(&mut p, &[1]));
        assert_eq!(p.nodes.len(), 3);
        assert_eq!(p.nodes[1].p, [10.0, 10.0], "the rest keep their order");
        assert!(delete_nodes(&mut p, &[0]));
        assert!(!p.closed, "two nodes are a line");
        assert!(!delete_nodes(&mut p, &[0]), "one node is no shape");
    }

    #[test]
    fn a_brush_stroke_becomes_a_few_smooth_nodes_round_the_line() {
        // A wavy stroke sampled every half pixel: 600 pointer positions.
        let pts: Vec<(f32, f32)> = (0..600).map(|i| {
            let x = 10.0 + i as f32 * 0.5;
            (x, 50.0 + 20.0 * (x / 40.0).sin())
        }).collect();
        let p = brush_path(&pts, 8.0, [200, 30, 30, 255]).expect("a shape");
        assert!(p.closed && p.fill == Some(Paint::Solid([200, 30, 30, 255])) && p.stroke.is_none());
        assert!(p.nodes.len() <= 60, "a few dozen nodes, not hundreds: {}", p.nodes.len());
        assert!(p.nodes.iter().all(|n| n.kind == NodeKind::Curve), "smooth all the way round");
        // The shape covers the line it was drawn along, and not far beside it.
        for &(x, y) in pts.iter().step_by(25) {
            assert!(p.hit(x, y, 0.0), "the stroke's own line at ({x}, {y})");
            assert!(!p.hit(x, y + 9.0, 0.0) || !p.hit(x, y - 9.0, 0.0), "not wider than drawn at ({x}, {y})");
        }
        // A click without a drag is a round dab.
        let dot = brush_path(&[(5.0, 5.0)], 6.0, [0, 0, 0, 255]).unwrap();
        assert!(dot.hit(5.0, 5.0, 0.0) && !dot.hit(9.0, 5.0, 0.0));
        assert!(brush_path(&[], 6.0, [0; 4]).is_none());
    }
}
