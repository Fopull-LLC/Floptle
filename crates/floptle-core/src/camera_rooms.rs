//! Rooms, sections and transitions for a 2D camera ([`crate::camera2d`]).
//!
//! A **room** is a rectangle of the world the camera keeps its view inside. It
//! comes from the tile layers of a tagged node, or from a plain rectangle on a
//! node ([`CameraRoom`]), so a game without a tilemap has rooms too.
//!
//! A **section** is several rooms that form one camera space: rooms carrying
//! the same section name. The view may go anywhere in their union and never
//! outside it. An L-shaped section is the case that decides the design: the
//! union is not a rectangle, so clamping to its bounding box would show the
//! empty corner, and clamping to whichever room the target is in would stop the
//! camera at the inside of the bend. Instead the union is split into its
//! **maximal rectangles** (for an L, the full-length bar of each arm), each
//! shrinks by half the view, and the camera goes to the nearest point of any of
//! them. Every point of a shrunken rectangle is a view that lies wholly inside
//! one rectangle of the union, so the view is always inside the union, and the
//! shrunken rectangles overlap wherever the rooms join, so the camera slides
//! round the bend instead of stopping at it.
//!
//! Crossing from one section to another plays a [`TransitionStyle`]: a glide by
//! default, or a screen effect. Rooms with no section name keep the behaviour
//! they always had: each is its own space, and the camera glides between them
//! on its smoothing.

use crate::math::DVec2;

/// A rectangle the camera keeps to, on a node: a room for games without a
/// tilemap, and the section a room belongs to.
///
/// The rectangle is centred on the node and is `size` across before the node's
/// scale, so moving or scaling the node moves or scales the room. A `size` of
/// zero takes the area of the tile layers the node is or holds instead, which
/// is how a tilemap room is given a section name.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct CameraRoom {
    /// Width and height, in the node's units. `[0, 0]` = the node's tile layers.
    pub size: [f32; 2],
    /// The section this room belongs to. Rooms with the same name are one
    /// camera space; empty is a room on its own, as rooms have always been.
    pub section: String,
}

impl CameraRoom {
    /// Does this room take its area from tile layers rather than its own size?
    pub fn from_tiles(&self) -> bool {
        !(self.size[0] > 0.0 && self.size[1] > 0.0)
    }
}

/// A room as the camera sees it this frame: a world rectangle
/// `[min x, min y, max x, max y]` and its section (empty = none).
#[derive(Clone, Debug, PartialEq)]
pub struct Room {
    pub rect: [f64; 4],
    pub section: String,
}

impl Room {
    /// A room with no section — what rooms were before sections existed.
    pub fn plain(rect: [f64; 4]) -> Self {
        Self { rect, section: String::new() }
    }
}

/// How the camera gets from one section to the next, or through a door.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TransitionStyle {
    /// Ease across, following the target as it goes.
    #[default]
    Glide,
    /// Jump straight there.
    Cut,
    /// The screen fills with the transition colour, the camera jumps while it is
    /// covered, and the colour clears.
    Cover,
    /// Pan across at a steady speed, the way a screen scrolls to the next room
    /// in a game that moves a screen at a time.
    Move,
    /// Jump there under the colour, and clear it.
    Reveal,
}

impl TransitionStyle {
    pub const ALL: [TransitionStyle; 5] = [Self::Glide, Self::Cut, Self::Cover, Self::Move, Self::Reveal];

    /// The name a scene file and a script use.
    pub fn name(self) -> &'static str {
        match self {
            Self::Glide => "glide",
            Self::Cut => "cut",
            Self::Cover => "cover",
            Self::Move => "move",
            Self::Reveal => "reveal",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|t| t.name() == s)
    }

    /// Does this style draw over the screen?
    pub fn covers(self) -> bool {
        matches!(self, Self::Cover | Self::Reveal)
    }
}

/// The transition to play between one pair of sections. Either name may be
/// `*` (or empty) for any section; a rule works in both directions.
#[derive(Clone, Debug, PartialEq)]
pub struct TransitionRule {
    pub a: String,
    pub b: String,
    pub style: TransitionStyle,
    /// Seconds; `0` uses the camera's own transition time.
    pub seconds: f32,
}

impl TransitionRule {
    /// Does this rule cover crossing from section `from` to `to`?
    pub fn matches(&self, from: &str, to: &str) -> bool {
        let m = |rule: &str, s: &str| rule.is_empty() || rule == "*" || rule == s;
        (m(&self.a, from) && m(&self.b, to)) || (m(&self.a, to) && m(&self.b, from))
    }
}

/// Edges closer than this are the same edge. Rooms built from tile layers go
/// through an `f32` transform, so two rooms that meet can be a hair apart, and
/// without this a seam between them is a sliver of "outside" that splits the
/// union in two.
const EDGE_EPS: f64 = 1e-4;

/// Merge sorted values closer than [`EDGE_EPS`].
fn cluster(mut v: Vec<f64>) -> Vec<f64> {
    v.retain(|x| x.is_finite());
    v.sort_by(|a, b| a.total_cmp(b));
    let mut out: Vec<f64> = Vec::with_capacity(v.len());
    for x in v {
        match out.last() {
            Some(l) if x - l < EDGE_EPS => {}
            _ => out.push(x),
        }
    }
    out
}

/// Past this many rooms in one section the exact search is skipped and the
/// rooms themselves are the rectangles: still never outside the union, only
/// without sliding across a join. Sections are a handful of rooms in practice.
const MAX_EXACT: usize = 48;

/// The maximal rectangles of the union of `rects`: every rectangle that lies
/// wholly inside the union and cannot grow in any direction without leaving it.
///
/// Worked on the grid of every room edge, so it is exact for axis-aligned rooms.
pub fn maximal_rects(rects: &[[f64; 4]]) -> Vec<[f64; 4]> {
    let rects: Vec<[f64; 4]> = rects
        .iter()
        .copied()
        .filter(|r| r.iter().all(|v| v.is_finite()) && r[2] - r[0] > EDGE_EPS && r[3] - r[1] > EDGE_EPS)
        .collect();
    if rects.len() <= 1 || rects.len() > MAX_EXACT {
        return rects;
    }
    let xs = cluster(rects.iter().flat_map(|r| [r[0], r[2]]).collect());
    let ys = cluster(rects.iter().flat_map(|r| [r[1], r[3]]).collect());
    let (nx, ny) = (xs.len() - 1, ys.len() - 1);
    // Which grid cells the union covers, tested at each cell's centre.
    let covered = |i: usize, j: usize| {
        let (cx, cy) = ((xs[i] + xs[i + 1]) * 0.5, (ys[j] + ys[j + 1]) * 0.5);
        rects.iter().any(|r| cx > r[0] && cx < r[2] && cy > r[1] && cy < r[3])
    };
    // Prefix sums of uncovered cells, so "is this block all inside" is O(1).
    let mut holes = vec![0u32; (nx + 1) * (ny + 1)];
    let at = |i: usize, j: usize| i * (ny + 1) + j;
    for i in 0..nx {
        for j in 0..ny {
            let h = u32::from(!covered(i, j));
            holes[at(i + 1, j + 1)] = h + holes[at(i, j + 1)] + holes[at(i + 1, j)] - holes[at(i, j)];
        }
    }
    // Cells i0..i1, j0..j1 (exclusive ends) all covered?
    let full = |i0: usize, i1: usize, j0: usize, j1: usize| {
        holes[at(i1, j1)] + holes[at(i0, j0)] == holes[at(i0, j1)] + holes[at(i1, j0)]
    };
    let mut out = Vec::new();
    for i0 in 0..nx {
        for i1 in i0 + 1..=nx {
            for j0 in 0..ny {
                for j1 in j0 + 1..=ny {
                    if !full(i0, i1, j0, j1) {
                        // Taller only gets worse from here.
                        break;
                    }
                    let grows = (i0 > 0 && full(i0 - 1, i1, j0, j1))
                        || (i1 < nx && full(i0, i1 + 1, j0, j1))
                        || (j0 > 0 && full(i0, i1, j0 - 1, j1))
                        || (j1 < ny && full(i0, i1, j0, j1 + 1));
                    if !grows {
                        out.push([xs[i0], ys[j0], xs[i1], ys[j1]]);
                    }
                }
            }
        }
    }
    out
}

/// Does a view of half-size `half` fit inside `r`?
fn fits(r: &[f64; 4], half: DVec2) -> bool {
    r[2] - r[0] + EDGE_EPS >= 2.0 * half.x && r[3] - r[1] + EDGE_EPS >= 2.0 * half.y
}

/// How much a view of half-size `half` must shrink to fit `r`: `1` when it
/// already does.
fn fit_scale(r: &[f64; 4], half: DVec2) -> f64 {
    let sx = if half.x > 0.0 { (r[2] - r[0]) / (2.0 * half.x) } else { 1.0 };
    let sy = if half.y > 0.0 { (r[3] - r[1]) / (2.0 * half.y) } else { 1.0 };
    sx.min(sy).clamp(1e-3, 1.0)
}

/// `p` clamped into `r` shrunk by `half`; an axis the view does not fit is
/// centred instead.
fn clamp_shrunk(r: &[f64; 4], half: DVec2, p: DVec2) -> DVec2 {
    let mut out = p;
    for i in 0..2 {
        let (lo, hi) = (r[i] + half[i], r[i + 2] - half[i]);
        out[i] = if lo <= hi { p[i].clamp(lo, hi) } else { (r[i] + r[i + 2]) * 0.5 };
    }
    out
}

fn contains(r: &[f64; 4], p: DVec2) -> bool {
    p.x >= r[0] - EDGE_EPS && p.x <= r[2] + EDGE_EPS && p.y >= r[1] - EDGE_EPS && p.y <= r[3] + EDGE_EPS
}

fn dist2(r: &[f64; 4], p: DVec2) -> f64 {
    let dx = (r[0] - p.x).max(p.x - r[2]).max(0.0);
    let dy = (r[1] - p.y).max(p.y - r[3]).max(0.0);
    dx * dx + dy * dy
}

/// Where a camera centred at `p` may be in a section, and the zoom it needs.
///
/// `shape` is the section's [`maximal_rects`], `target` is what the camera
/// follows (it decides which part of the section the camera belongs in), and
/// `half` is half the view at the authored zoom.
///
/// - Where some rectangle the target is in can hold the whole view, `p` goes
///   to the nearest point of any rectangle that can, shrunk by half the view.
///   The view is then inside the union, whatever the union's shape.
/// - Where none can, the view is too big for this part of the section. With
///   `auto_zoom` the view shrinks until the roomiest such rectangle holds it,
///   and never grows past the authored zoom. Without it the camera keeps inside
///   on the axis that fits and centres on the axis that does not.
///
/// Returns the position and the zoom as a fraction of the authored view (`1`
/// is unzoomed, smaller is closer in).
pub fn section_aim(shape: &[[f64; 4]], target: DVec2, p: DVec2, half: DVec2, auto_zoom: bool) -> (DVec2, f64) {
    if shape.is_empty() {
        return (p, 1.0);
    }
    let mut home: Vec<&[f64; 4]> = shape.iter().filter(|r| contains(r, target)).collect();
    if home.is_empty() {
        // Outside every rectangle (in a gap between two rooms of the section,
        // say): the nearest one is where the target belongs.
        let near = shape.iter().min_by(|a, b| dist2(a, target).total_cmp(&dist2(b, target))).expect("non-empty");
        home.push(near);
    }
    let nearest_fitting = |half: DVec2| {
        shape
            .iter()
            .filter(|r| fits(r, half))
            .map(|r| clamp_shrunk(r, half, p))
            .min_by(|a, b| (*a - p).length_squared().total_cmp(&(*b - p).length_squared()))
    };
    if home.iter().any(|r| fits(r, half))
        && let Some(q) = nearest_fitting(half)
    {
        return (q, 1.0);
    }
    // Too big for every rectangle the target is in: the roomiest of them.
    let best = home
        .iter()
        .max_by(|a, b| fit_scale(a, half).total_cmp(&fit_scale(b, half)))
        .expect("non-empty");
    if auto_zoom {
        let z = fit_scale(best, half);
        let h = half * z;
        if let Some(q) = nearest_fitting(h) {
            return (q, z);
        }
    }
    (clamp_shrunk(best, half, p), 1.0)
}

/// Each rectangle of `shape` shrunk by `half` — where the camera's centre may
/// go. A rectangle the view does not fit collapses to its centre line on that
/// axis. For drawing the section in the editor.
pub fn shrunk_rects(shape: &[[f64; 4]], half: DVec2) -> Vec<[f64; 4]> {
    shape
        .iter()
        .map(|r| {
            let mut o = *r;
            for i in 0..2 {
                let (lo, hi) = (r[i] + half[i], r[i + 2] - half[i]);
                if lo <= hi {
                    o[i] = lo;
                    o[i + 2] = hi;
                } else {
                    let c = (r[i] + r[i + 2]) * 0.5;
                    o[i] = c;
                    o[i + 2] = c;
                }
            }
            o
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An L: a 40×10 floor along the bottom, and a 10×30 shaft up its left end.
    fn ell() -> Vec<[f64; 4]> {
        vec![[0.0, 0.0, 40.0, 10.0], [0.0, 10.0, 10.0, 40.0]]
    }

    fn inside_union(rects: &[[f64; 4]], c: DVec2, half: DVec2) -> bool {
        // Sample the view's area: every sample point must be in some room.
        for i in 0..=20 {
            for j in 0..=20 {
                let p = DVec2::new(
                    c.x - half.x + 2.0 * half.x * i as f64 / 20.0,
                    c.y - half.y + 2.0 * half.y * j as f64 / 20.0,
                );
                if !rects.iter().any(|r| contains(r, p)) {
                    return false;
                }
            }
        }
        true
    }

    /// An L is two maximal rectangles, each the full length of an arm and
    /// overlapping in the corner — not the two rooms it was drawn as.
    #[test]
    fn an_l_is_two_overlapping_bars() {
        let mut got = maximal_rects(&ell());
        got.sort_by(|a, b| a.partial_cmp(b).unwrap());
        assert_eq!(got, vec![[0.0, 0.0, 10.0, 40.0], [0.0, 0.0, 40.0, 10.0]]);
    }

    /// Rooms that meet a hair apart, as rooms built through an `f32` transform
    /// do, are still one space.
    #[test]
    fn rooms_a_hair_apart_still_join() {
        let got = maximal_rects(&[[0.0, 0.0, 10.0, 10.0], [10.000_01, 0.0, 20.0, 10.0]]);
        assert_eq!(got.len(), 1, "{got:?}");
        assert!((got[0][2] - 20.0).abs() < 1e-9);
    }

    /// The acceptance case: wherever the target goes in the L, and wherever the
    /// camera is asked to be, the view never shows outside the union.
    #[test]
    fn an_l_shaped_section_never_shows_outside_its_union() {
        let shape = maximal_rects(&ell());
        let half = DVec2::new(4.0, 3.0);
        for tx in 0..=40 {
            for ty in 0..=40 {
                let t = DVec2::new(tx as f64, ty as f64);
                if !ell().iter().any(|r| contains(r, t)) {
                    continue;
                }
                // Asked for the target itself, and for points well off it (a
                // look-ahead, a lagging smoothed camera).
                for off in [DVec2::ZERO, DVec2::new(9.0, 9.0), DVec2::new(-9.0, 7.0), DVec2::new(20.0, -20.0)] {
                    let (q, z) = section_aim(&shape, t, t + off, half, false);
                    assert_eq!(z, 1.0);
                    assert!(inside_union(&ell(), q, half), "target {t:?} asked {:?} got {q:?}", t + off);
                }
            }
        }
    }

    /// At the bend the camera slides from one arm into the other: a target
    /// going up the shaft is followed up it, not held at the floor's ceiling.
    #[test]
    fn the_camera_follows_round_the_bend() {
        let shape = maximal_rects(&ell());
        let half = DVec2::new(4.0, 3.0);
        let (q, _) = section_aim(&shape, DVec2::new(5.0, 30.0), DVec2::new(5.0, 30.0), half, false);
        assert_eq!(q, DVec2::new(5.0, 30.0), "up the shaft, the camera is on the target");
        let (q, _) = section_aim(&shape, DVec2::new(30.0, 5.0), DVec2::new(30.0, 5.0), half, false);
        assert_eq!(q, DVec2::new(30.0, 5.0), "along the floor too");
        // Just above the floor, inside the shaft: on the target, not pushed up
        // to where a view would fit in the shaft room alone. Treating each
        // room as its own rectangle jumped the camera three units here.
        let (q, _) = section_aim(&shape, DVec2::new(5.0, 11.0), DVec2::new(5.0, 11.0), half, false);
        assert_eq!(q, DVec2::new(5.0, 11.0));
        // In the corner, asked for a point over the empty quarter: the nearest
        // view inside an arm, which here is the floor's top edge.
        let (q, _) = section_aim(&shape, DVec2::new(8.0, 8.0), DVec2::new(14.0, 12.0), half, false);
        assert_eq!(q, DVec2::new(14.0, 7.0));
    }

    /// A view wider than the shaft: with auto-zoom it closes in to fit and no
    /// further, and never opens out past the authored zoom; without it, it
    /// centres across the shaft and keeps inside vertically.
    #[test]
    fn a_view_too_big_zooms_in_or_centres() {
        let shape = maximal_rects(&ell());
        let half = DVec2::new(8.0, 4.5);
        let t = DVec2::new(3.0, 30.0);
        let (q, z) = section_aim(&shape, t, t, half, true);
        assert!((z - 10.0 / 16.0).abs() < 1e-9, "zoomed in to the shaft's width: {z}");
        assert!(inside_union(&ell(), q, half * z), "{q:?}");
        let (q, z) = section_aim(&shape, t, t, half, false);
        assert_eq!(z, 1.0);
        assert_eq!(q, DVec2::new(5.0, 30.0), "centred across the shaft");
        // Where the view fits, auto-zoom leaves the authored zoom alone.
        let (_, z) = section_aim(&shape, DVec2::new(30.0, 5.0), DVec2::new(30.0, 5.0), half, true);
        assert_eq!(z, 1.0);
    }

    #[test]
    fn a_rule_covers_its_pair_both_ways_and_stars_match_anything() {
        let r = TransitionRule { a: "cave".into(), b: "town".into(), style: TransitionStyle::Cover, seconds: 0.0 };
        assert!(r.matches("cave", "town") && r.matches("town", "cave"));
        assert!(!r.matches("cave", "sky"));
        let r = TransitionRule { a: "*".into(), b: "boss".into(), style: TransitionStyle::Reveal, seconds: 0.0 };
        assert!(r.matches("anything", "boss") && r.matches("boss", "x"));
    }
}
