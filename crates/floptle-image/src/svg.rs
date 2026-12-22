//! SVG in and out of a vector document.
//!
//! **In:** usvg parses the file into absolute paths (groups, `use`, CSS and
//! units already resolved), and each one becomes a [`VPath`] with its own
//! nodes and handles, so an `.svg` from Inkscape, Illustrator, Flash or Scratch
//! opens as shapes you can reshape. What a path in this editor cannot carry is
//! approximated or left out, and counted in [`Imported::simplified`] so the
//! editor can say so: masks, clip paths, filters, patterns and embedded
//! pictures, and text (there are no fonts here; convert it to outlines first).
//!
//! **Out:** a vector document saves as SVG beside its `.flimg`, as a pixel
//! document saves a PNG: the `.svg` is what sprites and materials point at, and
//! it is drawn sharp at every zoom. Vector layers write paths; a pixel layer is
//! embedded as a PNG picture (other SVG readers draw it, the engine's sprites
//! do not), and adjustment layers, masks and effects are not written.

use usvg::tiny_skia_path::PathSegment;

use crate::doc::{Image, Layer, LayerKind, Mode};
use crate::vector::{num, Affine, Cap, Clip, ClipShape, Join, NodeKind, Paint, Stroke, VNode, VPath};
use crate::Blend;

/// An SVG read into a document, and what had to be simplified on the way.
pub struct Imported {
    pub image: Image,
    /// One short line per kind of thing left out or approximated, e.g.
    /// "3 clip paths". Empty when the file came in whole.
    pub simplified: Vec<String>,
    /// How many parts were kept as written rather than read as shapes (see
    /// `svg_keep`): each a locked layer that saves back unchanged.
    pub kept: usize,
}

#[derive(Default)]
struct Skipped {
    clips: usize,
    masks: usize,
    filters: usize,
    patterns: usize,
    pictures: usize,
    text: usize,
}

/// Parse SVG bytes into a vector document the size of the SVG.
///
/// What a shape here can carry is read as shapes, on one vector layer per
/// run of them. Each part that uses something a shape cannot (a mask, a
/// filter, a pattern, a dash, a marker, text, an embedded picture) is kept as
/// the file wrote it, on a locked pixel layer of its own in its place in the
/// stack, and saving writes it back unchanged.
pub fn import(bytes: &[u8]) -> Result<Imported, String> {
    let text = String::from_utf8_lossy(bytes);
    let split = crate::svg_keep::split(&text);
    let source: &[u8] = split.as_ref().map_or(bytes, |s| s.marked.as_bytes());
    let tree = usvg::Tree::from_data(source, &usvg::Options::default(), &usvg::Resolvers::default())
        .map_err(|e| e.to_string())?;
    let size = tree.size();
    let (w, h) = (size.width().ceil().max(1.0) as u32, size.height().ceil().max(1.0) as u32);
    let mut paths = Vec::new();
    let mut skipped = Skipped::default();
    walk(tree.root(), 1.0, &[], &mut paths, &mut skipped);
    let mut image = Image::new(w, h, Mode::Vector);
    let kept = split.as_ref().map_or(0, |s| s.parts.len());
    match split {
        None => {
            let mut layer = Layer::vector("Shapes");
            layer.kind = LayerKind::Vector { paths: paths.into_iter().flat_map(|(_, p)| p).collect() };
            image.layers = vec![layer];
        }
        Some(split) => {
            image.layers = Vec::new();
            let mut run: Vec<VPath> = Vec::new();
            let mut placed = vec![false; split.parts.len()];
            let push_run = |layers: &mut Vec<Layer>, run: &mut Vec<VPath>| {
                if !run.is_empty() {
                    let mut layer = Layer::vector(if layers.is_empty() { "Shapes".to_string() } else { format!("Shapes {}", layers.len() + 1) });
                    layer.kind = LayerKind::Vector { paths: std::mem::take(run) };
                    layers.push(layer);
                }
            };
            let kept_layer = |i: usize| -> Layer {
                let part = &split.parts[i];
                let px = crate::svg_keep::draw(part, &split.defs, w, h);
                let mut layer = Layer::raster(format!("Kept {} (as written)", i + 1), w, h);
                if let Some(g) = layer.grid_mut(0) {
                    *g = crate::tiles::TileGrid::from_rgba(w, h, &px);
                }
                let stamp = layer.grid(0).map(crate::doc::pixel_stamp).unwrap_or(0);
                layer.locked = true;
                layer.svg = Some(crate::doc::RawSvg { xml: part.clone(), stamp });
                layer
            };
            for (mark, p) in paths {
                match mark {
                    Some(i) if i < placed.len() => {
                        push_run(&mut image.layers, &mut run);
                        if !placed[i] {
                            placed[i] = true;
                            image.layers.push(kept_layer(i));
                        }
                    }
                    Some(_) => {}
                    None => run.extend(p),
                }
            }
            push_run(&mut image.layers, &mut run);
            // A part whose place was not drawn (inside something hidden)
            // still saves: on top, drawing what it drew there, nothing.
            for (i, _) in placed.iter().enumerate().filter(|(_, p)| !**p) {
                image.layers.push(kept_layer(i));
            }
            if image.layers.is_empty() {
                image.layers.push(Layer::vector("Shapes"));
            }
            image.svg_defs = split.defs;
        }
    }
    image.active = image.layers.iter().position(|l| l.kind.is_vector()).unwrap_or(0);
    let mut simplified = Vec::new();
    for (n, what) in [
        (skipped.clips, "clip paths"),
        (skipped.masks, "masks"),
        (skipped.filters, "filters"),
        (skipped.patterns, "pattern fills"),
        (skipped.pictures, "embedded pictures"),
        (skipped.text, "text (convert it to outlines)"),
    ] {
        if n > 0 {
            simplified.push(format!("{n} {what}"));
        }
    }
    Ok(Imported { image, simplified, kept })
}

fn affine(t: usvg::Transform) -> Affine {
    Affine([t.sx, t.ky, t.kx, t.sy, t.tx, t.ty])
}

fn walk(g: &usvg::Group, opacity: f32, clips: &[Clip], out: &mut Vec<(Option<usize>, Vec<VPath>)>, sk: &mut Skipped) {
    // A clip on a group clips every shape inside it, as a clip of each shape.
    // resvg draws a clip in the group's own space through the clip's
    // transform; its own clip (a clip of the clip) narrows it further.
    let mut clips = clips.to_vec();
    let mut cp = g.clip_path();
    while let Some(c) = cp {
        clips.push(clip_of(c, &affine(g.abs_transform()), sk));
        cp = c.clip_path();
    }
    if g.mask().is_some() {
        sk.masks += 1;
    }
    if !g.filters().is_empty() {
        sk.filters += 1;
    }
    // A group's opacity is folded into each shape's colours: exact where the
    // shapes do not overlap, which is most art.
    let opacity = opacity * g.opacity().get();
    for node in g.children() {
        match node {
            usvg::Node::Group(c) => walk(c, opacity, &clips, out, sk),
            // The place of a part kept as written.
            usvg::Node::Path(p) if p.id().starts_with(crate::svg_keep::MARK) => {
                out.push((p.id()[crate::svg_keep::MARK.len()..].parse().ok(), Vec::new()));
            }
            usvg::Node::Path(p) if p.is_visible() => out.push((None, path(p, opacity, &clips, sk))),
            usvg::Node::Path(_) => {}
            usvg::Node::Image(_) => sk.pictures += 1,
            usvg::Node::Text(_) => sk.text += 1,
        }
    }
}

fn rgba(c: usvg::Color, a: f32) -> [u8; 4] {
    [c.red, c.green, c.blue, (a.clamp(0.0, 1.0) * 255.0).round() as u8]
}

fn stops(g: &usvg::BaseGradient, a: f32) -> Vec<(f32, [u8; 4])> {
    g.stops().iter().map(|s| (s.offset().get(), rgba(s.color(), s.opacity().get() * a))).collect()
}

/// The paint of a fill or stroke, in canvas space.
fn paint(p: &usvg::Paint, a: f32, m: &Affine, sk: &mut Skipped) -> Paint {
    match p {
        usvg::Paint::Color(c) => Paint::Solid(rgba(*c, a)),
        usvg::Paint::LinearGradient(g) => {
            let gm = m.then_after(&affine(g.transform()));
            Paint::Linear { a: gm.apply([g.x1(), g.y1()]), b: gm.apply([g.x2(), g.y2()]), stops: stops(g, a) }
        }
        usvg::Paint::RadialGradient(g) => {
            let gm = m.then_after(&affine(g.transform()));
            Paint::Radial { c: gm.apply([g.cx(), g.cy()]), r: g.r().get() * gm.scale(), stops: stops(g, a) }
        }
        usvg::Paint::Pattern(_) => {
            sk.patterns += 1;
            Paint::Solid([128, 128, 128, (a * 255.0) as u8])
        }
    }
}

/// A clip path as a [`Clip`] in canvas space, `base` the referencing group's
/// transform.
fn clip_of(c: &usvg::ClipPath, base: &Affine, sk: &mut Skipped) -> Clip {
    fn shapes(g: &usvg::Group, m: &Affine, out: &mut Vec<ClipShape>, sk: &mut Skipped) {
        for node in g.children() {
            match node {
                usvg::Node::Group(c) => {
                    if c.clip_path().is_some() {
                        sk.clips += 1; // a clip inside a clip: drawn unclipped
                    }
                    shapes(c, &m.then_after(&affine(c.transform())), out, sk);
                }
                usvg::Node::Path(p) => {
                    let rings = rings_of(p.data())
                        .into_iter()
                        .map(|(mut nodes, _)| {
                            map_nodes(&mut nodes, m);
                            nodes
                        })
                        .collect();
                    let even_odd = p.fill().is_some_and(|f| f.rule() == usvg::FillRule::EvenOdd);
                    out.push(ClipShape { rings, even_odd });
                }
                usvg::Node::Text(_) => sk.text += 1,
                usvg::Node::Image(_) => sk.pictures += 1,
            }
        }
    }
    let mut out = Vec::new();
    shapes(c.root(), &base.then_after(&affine(c.transform())), &mut out, sk);
    Clip { shapes: out }
}

fn map_nodes(nodes: &mut [VNode], m: &Affine) {
    for n in nodes.iter_mut() {
        n.p = m.apply(n.p);
        n.h_in = m.linear(n.h_in);
        n.h_out = m.linear(n.h_out);
    }
}

/// One usvg path as editor shapes: one [`VPath`] holding every ring when all
/// of them are closed (so holes stay holes), one per ring otherwise.
fn path(p: &usvg::Path, opacity: f32, clips: &[Clip], sk: &mut Skipped) -> Vec<VPath> {
    let m = affine(p.abs_transform());
    let mut rings = rings_of(p.data());
    for (nodes, _) in rings.iter_mut() {
        map_nodes(nodes, &m);
    }
    shapes_of(p, rings, opacity, clips, &m, sk)
}

/// Path data as rings of nodes in its own space, each closed or not.
fn rings_of(data: &usvg::tiny_skia_path::Path) -> Vec<(Vec<VNode>, bool)> {
    let mut rings: Vec<(Vec<VNode>, bool)> = Vec::new();
    let mut cur: Vec<VNode> = Vec::new();
    // Each segment's control points, kept per node so a straight side next to
    // a curve can be given handles along itself (see `settle`).
    for seg in data.segments() {
        match seg {
            PathSegment::MoveTo(pt) => {
                if cur.len() > 1 {
                    rings.push((std::mem::take(&mut cur), false));
                }
                cur.clear();
                cur.push(VNode::corner(pt.x, pt.y));
            }
            PathSegment::LineTo(pt) => cur.push(VNode::corner(pt.x, pt.y)),
            PathSegment::QuadTo(q, pt) => {
                let Some(prev) = cur.last().map(|n| n.p) else { continue };
                // The cubic that draws the same quadratic.
                let c1 = [prev[0] + (q.x - prev[0]) * 2.0 / 3.0, prev[1] + (q.y - prev[1]) * 2.0 / 3.0];
                let c2 = [pt.x + (q.x - pt.x) * 2.0 / 3.0, pt.y + (q.y - pt.y) * 2.0 / 3.0];
                cubic_to(&mut cur, c1, c2, [pt.x, pt.y]);
            }
            PathSegment::CubicTo(c1, c2, pt) => cubic_to(&mut cur, [c1.x, c1.y], [c2.x, c2.y], [pt.x, pt.y]),
            PathSegment::Close => {
                if cur.len() > 1 {
                    // A closing segment drawn out to the start lands on it: one node.
                    let (f, l) = (cur[0].p, cur[cur.len() - 1].p);
                    if (f[0] - l[0]).abs() < 1e-3 && (f[1] - l[1]).abs() < 1e-3 {
                        let last = cur.pop().expect("len > 1");
                        cur[0].h_in = last.h_in;
                        if last.kind == NodeKind::Curve {
                            cur[0].kind = NodeKind::Curve;
                        }
                    }
                    rings.push((std::mem::take(&mut cur), true));
                }
                cur.clear();
            }
        }
    }
    if cur.len() > 1 {
        rings.push((cur, false));
    }
    for (nodes, closed) in rings.iter_mut() {
        settle(nodes, *closed);
    }
    rings
}

fn shapes_of(
    p: &usvg::Path,
    rings: Vec<(Vec<VNode>, bool)>,
    opacity: f32,
    clips: &[Clip],
    m: &Affine,
    sk: &mut Skipped,
) -> Vec<VPath> {
    let m = *m;
    let fill = p.fill().map(|f| (paint(f.paint(), f.opacity().get() * opacity, &m, sk), f.rule() == usvg::FillRule::EvenOdd));
    let stroke = p.stroke().map(|s| Stroke {
        color: match paint(s.paint(), s.opacity().get() * opacity, &m, sk) {
            Paint::Solid(c) => c,
            Paint::Linear { stops, .. } | Paint::Radial { stops, .. } => stops.first().map_or([0, 0, 0, 255], |s| s.1),
        },
        width: s.width().get() * m.scale(),
        cap: match s.linecap() {
            usvg::LineCap::Butt => Cap::Butt,
            usvg::LineCap::Round => Cap::Round,
            usvg::LineCap::Square => Cap::Square,
        },
        join: match s.linejoin() {
            usvg::LineJoin::Round => Join::Round,
            usvg::LineJoin::Bevel => Join::Bevel,
            usvg::LineJoin::Miter | usvg::LineJoin::MiterClip => Join::Miter,
        },
    });
    let even_odd = fill.as_ref().is_some_and(|f| f.1);
    let fill = fill.map(|f| f.0);
    let make = |nodes: Vec<VNode>, closed: bool, more: Vec<Vec<VNode>>| VPath {
        nodes,
        closed,
        fill: fill.clone(),
        stroke: stroke.clone(),
        even_odd,
        more,
        clips: clips.to_vec(),
        group: 0,
    };
    if rings.iter().all(|r| r.1) && !rings.is_empty() {
        let mut it = rings.into_iter().map(|r| r.0);
        let first = it.next().expect("not empty");
        vec![make(first, true, it.collect())]
    } else {
        rings.into_iter().map(|(n, c)| make(n, c, Vec::new())).collect()
    }
}

fn cubic_to(cur: &mut Vec<VNode>, c1: [f32; 2], c2: [f32; 2], pt: [f32; 2]) {
    let Some(prev) = cur.last_mut() else { return };
    prev.h_out = [c1[0] - prev.p[0], c1[1] - prev.p[1]];
    let mut n = VNode::corner(pt[0], pt[1]);
    n.h_in = [c2[0] - pt[0], c2[1] - pt[1]];
    cur.push(n);
}

/// Make the nodes mean what the file meant. A node with a handle on either
/// side is a curve node (a corner node's handles are not drawn). But a curve
/// node with one side left at zero would have that side's handle *derived*
/// from its neighbours, bending a straight side: so a straight side next to a
/// curve gets handles a third of the way along itself, which draws exactly
/// the same straight line.
fn settle(nodes: &mut [VNode], closed: bool) {
    let n = nodes.len();
    for node in nodes.iter_mut() {
        if node.h_in != [0.0, 0.0] || node.h_out != [0.0, 0.0] {
            node.kind = NodeKind::Curve;
        }
    }
    let segs = if closed { n } else { n.saturating_sub(1) };
    for i in 0..segs {
        let j = (i + 1) % n;
        let straight = nodes[i].h_out == [0.0, 0.0] && nodes[j].h_in == [0.0, 0.0];
        if straight && (nodes[i].kind == NodeKind::Curve || nodes[j].kind == NodeKind::Curve) {
            let d = [(nodes[j].p[0] - nodes[i].p[0]) / 3.0, (nodes[j].p[1] - nodes[i].p[1]) / 3.0];
            nodes[i].h_out = d;
            nodes[j].h_in = [-d[0], -d[1]];
        }
    }
    // An open path's two ends: a curve node there with a zero outer handle
    // would derive one from itself (zero), which is already right.
}

// --- writing ----------------------------------------------------------------

/// The document as an SVG file: frame `frame`, every visible layer bottom first.
pub fn export(img: &Image, frame: usize) -> String {
    use std::fmt::Write;
    let mut defs = String::new();
    let mut body = String::new();
    let mut grad = 0usize;
    let mut clip_n = 0usize;
    // Ids of our own that cannot meet the kept definitions' ids.
    let pre = if img.svg_defs.is_empty() { "" } else { "floptle-" };
    for layer in img.layers.iter().filter(|l| l.visible) {
        let mut attrs = String::new();
        if layer.opacity < 0.999 {
            let _ = write!(attrs, r#" opacity="{}""#, num(layer.opacity));
        }
        if let Some(mode) = css_blend(layer.blend) {
            let _ = write!(attrs, r#" style="mix-blend-mode:{mode}""#);
        }
        if layer.offset != (0, 0) {
            let _ = write!(attrs, r#" transform="translate({} {})""#, layer.offset.0, layer.offset.1);
        }
        match &layer.kind {
            LayerKind::Vector { paths } => {
                let _ = writeln!(body, "<g{attrs}>");
                for p in paths {
                    let fill = match &p.fill {
                        None => r#"fill="none""#.to_string(),
                        Some(Paint::Solid(c)) => color(c, "fill"),
                        Some(g) => {
                            grad += 1;
                            gradient_def(&mut defs, &format!("{pre}g{grad}"), g);
                            format!(r#"fill="url(#{pre}g{grad})""#)
                        }
                    };
                    // Each clip a group round the shape; a shape keeps its
                    // own clips, so they are written per shape.
                    for clip in &p.clips {
                        clip_n += 1;
                        let _ = write!(defs, r#"<clipPath id="{pre}c{clip_n}" clipPathUnits="userSpaceOnUse">"#);
                        for shape in &clip.shapes {
                            let ring = VPath {
                                nodes: shape.rings.first().cloned().unwrap_or_default(),
                                closed: true,
                                more: shape.rings.iter().skip(1).cloned().collect(),
                                ..Default::default()
                            };
                            let rule = if shape.even_odd { r#" clip-rule="evenodd""# } else { "" };
                            let _ = write!(defs, r#"<path d="{}"{rule}/>"#, ring.svg_d());
                        }
                        defs.push_str("</clipPath>\n");
                        let _ = write!(body, r#"<g clip-path="url(#{pre}c{clip_n})">"#);
                    }
                    let _ = write!(body, r#"<path d="{}" {fill}"#, p.svg_d());
                    if p.even_odd {
                        body.push_str(r#" fill-rule="evenodd""#);
                    }
                    if let Some(s) = &p.stroke {
                        let _ = write!(
                            body,
                            r#" {} stroke-width="{}" stroke-linecap="{}" stroke-linejoin="{}""#,
                            color(&s.color, "stroke"),
                            num(s.width),
                            match s.cap {
                                Cap::Butt => "butt",
                                Cap::Round => "round",
                                Cap::Square => "square",
                            },
                            match s.join {
                                Join::Round => "round",
                                Join::Bevel => "bevel",
                                Join::Miter => "miter",
                            }
                        );
                    }
                    body.push_str("/>");
                    for _ in &p.clips {
                        body.push_str("</g>");
                    }
                    body.push('\n');
                }
                body.push_str("</g>\n");
            }
            // A part of an imported SVG kept as written, not painted on
            // since: written back as it was.
            LayerKind::Raster { frames } if frames.len() == 1 && layer.svg.as_ref().is_some_and(|r| layer.grid(0).map(crate::doc::pixel_stamp) == Some(r.stamp)) => {
                let Some(r) = layer.svg.as_ref() else { continue };
                let _ = writeln!(body, "<g{attrs}>{}</g>", r.xml);
            }
            LayerKind::Raster { .. } => {
                let Some(g) = layer.grid(frame) else { continue };
                let (w, h) = (g.width(), g.height());
                let Some(png) = crate::io::encode_png(&g.to_rgba(), w, h) else { continue };
                let _ = writeln!(
                    body,
                    r#"<image{attrs} width="{w}" height="{h}" href="data:image/png;base64,{}"/>"#,
                    base64(&png)
                );
            }
            LayerKind::Adjust(_) => {}
        }
    }
    // What the parts kept as written use, as the file wrote it, first.
    let defs = format!("{}{defs}", img.svg_defs);
    let defs = if defs.is_empty() { String::new() } else { format!("<defs>\n{defs}</defs>\n") };
    let xlink = if img.svg_defs.is_empty() && img.layers.iter().all(|l| l.svg.is_none()) {
        ""
    } else {
        " xmlns:xlink=\"http://www.w3.org/1999/xlink\""
    };
    format!(
        "<svg xmlns=\"http://www.w3.org/2000/svg\"{xlink} width=\"{w}\" height=\"{h}\" viewBox=\"0 0 {w} {h}\">\n{defs}{body}</svg>\n",
        w = img.w,
        h = img.h
    )
}

fn color(c: &[u8; 4], what: &str) -> String {
    let mut s = format!(r##"{what}="#{:02x}{:02x}{:02x}""##, c[0], c[1], c[2]);
    if c[3] < 255 {
        s.push_str(&format!(r#" {what}-opacity="{}""#, num(c[3] as f32 / 255.0)));
    }
    s
}

fn gradient_def(defs: &mut String, id: &str, g: &Paint) {
    use std::fmt::Write;
    let stops_of = |stops: &[(f32, [u8; 4])]| {
        let mut s = String::new();
        for (t, c) in stops {
            let _ = write!(
                s,
                r##"<stop offset="{}" stop-color="#{:02x}{:02x}{:02x}" stop-opacity="{}"/>"##,
                num(*t),
                c[0],
                c[1],
                c[2],
                num(c[3] as f32 / 255.0)
            );
        }
        s
    };
    match g {
        Paint::Linear { a, b, stops } => {
            let _ = writeln!(
                defs,
                r#"<linearGradient id="{id}" gradientUnits="userSpaceOnUse" x1="{}" y1="{}" x2="{}" y2="{}">{}</linearGradient>"#,
                num(a[0]),
                num(a[1]),
                num(b[0]),
                num(b[1]),
                stops_of(stops)
            );
        }
        Paint::Radial { c, r, stops } => {
            let _ = writeln!(
                defs,
                r#"<radialGradient id="{id}" gradientUnits="userSpaceOnUse" cx="{}" cy="{}" r="{}">{}</radialGradient>"#,
                num(c[0]),
                num(c[1]),
                num(*r),
                stops_of(stops)
            );
        }
        Paint::Solid(_) => {}
    }
}

/// The CSS name of a blend mode SVG has; `None` for the normal one and for the
/// two (add, subtract) SVG cannot say, which are written as normal.
fn css_blend(b: Blend) -> Option<&'static str> {
    Some(match b {
        Blend::Mix | Blend::Add | Blend::Subtract => return None,
        Blend::Multiply => "multiply",
        Blend::Screen => "screen",
        Blend::Overlay => "overlay",
        Blend::Darken => "darken",
        Blend::Lighten => "lighten",
        Blend::ColorDodge => "color-dodge",
        Blend::ColorBurn => "color-burn",
        Blend::HardLight => "hard-light",
        Blend::SoftLight => "soft-light",
        Blend::Difference => "difference",
        Blend::Exclusion => "exclusion",
        Blend::Hue => "hue",
        Blend::Saturation => "saturation",
        Blend::Color => "color",
        Blend::Luminosity => "luminosity",
    })
}

fn base64(bytes: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for c in bytes.chunks(3) {
        let n = (c[0] as u32) << 16 | (*c.get(1).unwrap_or(&0) as u32) << 8 | *c.get(2).unwrap_or(&0) as u32;
        out.push(T[(n >> 18) as usize & 63] as char);
        out.push(T[(n >> 12) as usize & 63] as char);
        out.push(if c.len() > 1 { T[(n >> 6) as usize & 63] as char } else { '=' });
        out.push(if c.len() > 2 { T[n as usize & 63] as char } else { '=' });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn paths_of(img: &Image) -> &Vec<VPath> {
        match &img.layers[0].kind {
            LayerKind::Vector { paths } => paths,
            _ => panic!("not a vector layer"),
        }
    }

    /// **An SVG opens as shapes, and saves back as the same picture.** A
    /// rectangle with a hole (two rings, even-odd), a cubic curve, a
    /// quadratic, a gradient and a stroke go in, come out as SVG text, and
    /// read in again: the pictures the kernel draws from the two documents
    /// match pixel for pixel.
    #[test]
    fn an_svg_round_trips_through_a_document() {
        let src = br##"<svg xmlns="http://www.w3.org/2000/svg" width="40" height="30" viewBox="0 0 20 15">
            <defs><linearGradient id="a" x1="0" y1="0" x2="20" y2="0" gradientUnits="userSpaceOnUse">
              <stop offset="0" stop-color="#ff0000"/><stop offset="1" stop-color="#0000ff"/></linearGradient></defs>
            <path d="M1 1H9V9H1ZM3 3V7H7V3Z" fill="#20c040" fill-rule="evenodd"/>
            <path d="M10 2C14 2 18 6 18 10L10 10Z" fill="url(#a)" stroke="#000" stroke-width="1"/>
            <path d="M2 12Q6 9 10 12" fill="none" stroke="#fff" stroke-width="0.5"/>
        </svg>"##;
        let a = import(src).expect("parses");
        assert!(a.simplified.is_empty(), "{:?}", a.simplified);
        let img = &a.image;
        assert_eq!((img.w, img.h), (40, 30), "the SVG's own size, its viewBox scaled into it");
        let paths = paths_of(img);
        assert_eq!(paths.len(), 3);
        assert_eq!(paths[0].more.len(), 1, "the hole stays a second ring of the same shape");
        assert!(paths[0].even_odd);
        assert!(!paths[2].closed, "an open stroke stays open");
        assert!(matches!(paths[1].fill, Some(Paint::Linear { .. })));
        let first = crate::composite::flatten(img, 0);
        // The hole: the middle of the square is empty, its ring is painted.
        let at = |px: &[u8], x: u32, y: u32| px[((y * 40 + x) * 4 + 3) as usize];
        assert_eq!(at(&first, 10, 10), 0, "the hole is a hole");
        assert_eq!(at(&first, 3, 10), 255, "the ring round it is solid");

        let text = export(img, 0);
        let b = import(text.as_bytes()).expect("our own output parses");
        let again = crate::composite::flatten(&b.image, 0);
        let worst = first.iter().zip(&again).map(|(x, y)| x.abs_diff(*y)).max().unwrap_or(0);
        assert!(worst <= 2, "saved and reopened, the picture moved by {worst} levels");
    }

    /// **A clip path clips, in and out.** A square clipped to a circle on a
    /// translated group: its corners are empty, its middle is solid, and an
    /// outline round the circle shows only its inner half (the art the editor
    /// is used on does exactly this). Saved and reopened, the same picture.
    #[test]
    fn a_clip_path_survives_the_round_trip() {
        let src = br##"<svg xmlns="http://www.w3.org/2000/svg" width="40" height="40">
            <defs><clipPath id="c"><circle cx="10" cy="10" r="8"/></clipPath></defs>
            <g transform="translate(10 10)" clip-path="url(#c)">
              <rect x="0" y="0" width="20" height="20" fill="#f00"/>
              <circle cx="10" cy="10" r="8" fill="none" stroke="#000" stroke-width="4"/>
            </g></svg>"##;
        let a = import(src).expect("parses");
        assert!(a.simplified.is_empty(), "{:?}", a.simplified);
        let px = crate::composite::flatten(&a.image, 0);
        let at = |px: &[u8], x: u32, y: u32| px[((y * 40 + x) * 4 + 3) as usize];
        assert_eq!(at(&px, 11, 11), 0, "the square's corner is outside the circle");
        assert_eq!(at(&px, 20, 20), 255, "its middle is inside");
        // The circle is centred at (20, 20), radius 8: its top edge is y = 12.
        // The outline's inner half (y 12..14) shows; its outer half
        // (y 10..12) is clipped away.
        assert_eq!(at(&px, 20, 13), 255, "the inner half of the outline");
        let outer = (0..40).map(|x| at(&px, x, 11)).max().unwrap_or(0);
        assert_eq!(outer, 0, "the outer half of the outline is clipped away");
        let again = import(export(&a.image, 0).as_bytes()).expect("our own output parses");
        let px2 = crate::composite::flatten(&again.image, 0);
        let worst = px.iter().zip(&px2).map(|(x, y)| x.abs_diff(*y)).max().unwrap_or(0);
        assert!(worst <= 2, "saved and reopened, the clipped picture moved by {worst} levels");
    }

    /// **A straight side next to a curve stays straight.** A curve node with
    /// one side left at zero would have that side's handle derived from its
    /// neighbours, bowing the straight side outward.
    #[test]
    fn a_straight_side_beside_a_curve_is_not_bent() {
        let src = br##"<svg xmlns="http://www.w3.org/2000/svg" width="20" height="20">
            <path d="M2 18L2 10C2 2 18 2 18 10L18 18Z" fill="#fff"/></svg>"##;
        let img = import(src).expect("parses").image;
        let p = &paths_of(&img)[0];
        for (x, y) in p.flatten() {
            if y > 10.5 {
                assert!((x - 2.0).abs() < 0.01 || (x - 18.0).abs() < 0.01 || (y - 18.0).abs() < 0.01, "({x}, {y}) is off the straight sides");
            }
        }
    }

    /// **What a shape here cannot carry is kept as written, and saves back
    /// unchanged.** A file with a masked group, a blurred circle, text and
    /// a dashed line between ordinary shapes opens as shape layers with a
    /// locked layer for each of those in its place, nothing simplified.
    /// Saved after a shape is moved, every kept element is in the new file
    /// as the old one wrote it, the definitions they use with them, and the
    /// picture is the original's wherever the moved shape is not.
    #[test]
    fn parts_a_shape_cannot_carry_are_kept_as_written() {
        let src = r##"<svg xmlns="http://www.w3.org/2000/svg" xmlns:xlink="http://www.w3.org/1999/xlink" xmlns:inkscape="http://www.inkscape.org/namespaces/inkscape" width="80" height="40" viewBox="0 0 40 20">
            <defs>
              <mask id="m"><rect x="0" y="0" width="10" height="20" fill="#fff"/></mask>
              <filter id="blur"><feGaussianBlur stdDeviation="1"/></filter>
            </defs>
            <rect id="bg" x="0" y="0" width="40" height="20" fill="#203040"/>
            <g transform="translate(2 0)" inkscape:label="layer">
              <g mask="url(#m)"><rect x="0" y="2" width="16" height="6" fill="#ff0000"/></g>
              <circle cx="25" cy="5" r="3" fill="#00ff00" filter="url(#blur)"/>
            </g>
            <path d="M30 12 L38 12 L38 18 Z" fill="#ffff00"/>
            <line x1="2" y1="16" x2="20" y2="16" stroke="#ffffff" stroke-width="1" stroke-dasharray="2 1"/>
            <text x="2" y="14" font-size="4">hi</text>
        </svg>"##;
        let a = import(src.as_bytes()).expect("parses");
        assert!(a.simplified.is_empty(), "{:?}", a.simplified);
        assert_eq!(a.kept, 4, "the masked group, the blurred circle, the dashed line and the text");
        let kinds: Vec<String> = a.image.layers.iter().map(|l| if l.svg.is_some() { "kept".into() } else { "shapes".into() }).collect();
        assert_eq!(kinds, ["shapes", "kept", "kept", "shapes", "kept", "kept"], "each in its place in the stack");
        assert!(a.image.layers.iter().filter(|l| l.svg.is_some()).all(|l| l.locked));
        // The masked group shows its left part only, in red, where it was:
        // x 2..12 of 40 at 2x, rows 4..16.
        let px = crate::composite::flatten(&a.image, 0);
        let at = |px: &[u8], x: u32, y: u32| -> [u8; 4] {
            let i = ((y * 80 + x) * 4) as usize;
            [px[i], px[i + 1], px[i + 2], px[i + 3]]
        };
        assert!(at(&px, 10, 8)[0] > 200, "the masked rect is drawn: {:?}", at(&px, 10, 8));
        assert!(at(&px, 30, 8)[0] < 80, "and cut by its mask: {:?}", at(&px, 30, 8));

        // Move the triangle and save.
        let mut img = a.image.clone();
        if let LayerKind::Vector { paths } = &mut img.layers[3].kind {
            for n in &mut paths[0].nodes {
                n.p[1] -= 8.0;
            }
        }
        let out = export(&img, 0);
        for kept in [
            r##"<g mask="url(#m)"><rect x="0" y="2" width="16" height="6" fill="#ff0000"/></g>"##,
            r##"<circle cx="25" cy="5" r="3" fill="#00ff00" filter="url(#blur)"/>"##,
            r##"<line x1="2" y1="16" x2="20" y2="16" stroke="#ffffff" stroke-width="1" stroke-dasharray="2 1"/>"##,
            r##"<text x="2" y="14" font-size="4">hi</text>"##,
            r##"<mask id="m"><rect x="0" y="0" width="10" height="20" fill="#fff"/></mask>"##,
            r##"<filter id="blur"><feGaussianBlur stdDeviation="1"/></filter>"##,
        ] {
            assert!(out.contains(kept), "{kept} is not in the saved file:\n{out}");
        }
        // The saved file opens the same way again, and draws what the
        // original drew away from the moved triangle.
        let b = import(out.as_bytes()).expect("our own output parses");
        assert_eq!(b.kept, 4);
        let again = crate::composite::flatten(&b.image, 0);
        let worst = (0..40u32)
            .flat_map(|y| (0..56u32).map(move |x| (x, y)))
            .map(|(x, y)| at(&px, x, y).iter().zip(at(&again, x, y)).map(|(p, q)| p.abs_diff(q)).max().unwrap_or(0))
            .max()
            .unwrap_or(0);
        assert!(worst <= 3, "saved and reopened, the kept parts moved by {worst} levels");

        // Painted on, a kept part is written as the pixels it now has.
        let mut painted = img.clone();
        if let Some(g) = painted.layers[1].grid_mut(0) {
            g.set(0, 0, [1, 2, 3, 255]);
        }
        let out = export(&painted, 0);
        assert!(!out.contains(r##"<g mask="url(#m)">"##), "a painted kept part was written as it was read");
        assert!(out.contains("data:image/png;base64,"));

        // And a .flimg carries it all.
        let back = crate::io::decode(&crate::io::encode(&img)).expect("decodes");
        assert_eq!(back.svg_defs, img.svg_defs);
        assert_eq!(back.layers.iter().map(|l| l.svg.clone()).collect::<Vec<_>>(), img.layers.iter().map(|l| l.svg.clone()).collect::<Vec<_>>());
        // Byte for byte: saved through a .flimg the file is the same file,
        // and opened and saved again it does not drift.
        let out = export(&img, 0);
        assert_eq!(export(&back, 0), out, "a .flimg round trip changed the saved SVG");
        let reopened = import(out.as_bytes()).expect("parses").image;
        let twice = export(&reopened, 0);
        let kept_text = |svg: &str| -> Vec<String> {
            ["<g mask=", "<circle cx=\"25\"", "<line ", "<text "]
                .iter()
                .map(|k| {
                    let i = svg.find(k).unwrap_or_else(|| panic!("{k} lost:\n{svg}"));
                    svg[i..i + svg[i..].find('>').unwrap() + 1].to_string()
                })
                .collect()
        };
        assert_eq!(kept_text(&twice), kept_text(&out), "kept parts drifted when opened and saved again");
        assert_eq!(export(&import(twice.as_bytes()).unwrap().image, 0), twice, "a third save differs from the second");
    }

    /// A file with nothing to keep opens exactly as before: one layer of
    /// shapes and no definitions carried.
    #[test]
    fn a_plain_svg_keeps_nothing() {
        let a = import(br##"<svg xmlns="http://www.w3.org/2000/svg" width="10" height="10"><rect width="5" height="5" fill="#f00"/></svg>"##).unwrap();
        assert_eq!(a.kept, 0);
        assert_eq!(a.image.layers.len(), 1);
        assert!(a.image.svg_defs.is_empty());
        assert!(!export(&a.image, 0).contains("xlink"));
    }
}
