//! The parts of an SVG the editor cannot carry as shapes, kept as written.
//!
//! [`crate::svg::import`] turns an SVG into editable paths, and a path in this
//! editor has no mask, filter, pattern, dash or marker, and there is no text
//! or embedded picture layer. Before, those were approximated or dropped, and
//! saving rewrote the file without them. Now each element that uses one is
//! found in the source first ([`split`]), cut out of what is read as shapes,
//! and kept whole: its own text, inside the groups it sat in (their
//! transforms, opacity and style, minus their ids) and the root's viewBox
//! mapping, so it lands where it was. The document shows it as a locked pixel
//! layer drawn from that text, and saving writes the text back unchanged
//! ([`crate::doc::Layer::svg`]). The definitions such parts use (`<defs>`,
//! `<style>`, gradients, masks, filters, patterns, symbols and any element a
//! kept part points at) are kept beside them ([`crate::doc::Image::svg_defs`]).
//!
//! A group is kept whole when it is the one that carries the mask or filter,
//! so what it applies to stays inside it. A nested `<svg>` holding any such
//! part is kept whole too: its viewport is not a transform a wrapper can say.

use std::collections::HashSet;

use usvg::roxmltree::{Document, Node};

/// The marker put in place of a kept part in the text read as shapes: a path
/// with this id and the part's index after it.
pub(crate) const MARK: &str = "__floptle_kept_";

/// The attribute on the group a kept part is wrapped in. Read back (the
/// file saved, opened again), that group is the part as it is: wrapping it
/// again would nest one more layer of groups every save.
pub(crate) const WRAPPER: &str = "data-floptle-kept";

/// The prefix of the ids an export gives the definitions it writes itself
/// (gradients). Read back, they are its own, not the file's.
pub(crate) const OWN_IDS: &str = "floptle-";

/// An SVG split into what is read as shapes and what is kept as written.
pub(crate) struct Split {
    /// The source with each kept part replaced by a marker path.
    pub marked: String,
    /// Each kept part, wrapped so it lands where it was (see the module docs).
    pub parts: Vec<String>,
    /// What the kept parts use, as written.
    pub defs: String,
}

const CONTAINERS: &[&str] = &["g", "a"];
/// Elements that never draw on their own: what they hold is drawn where
/// something points at it.
const NON_RENDERING: &[&str] =
    &["defs", "clipPath", "mask", "pattern", "symbol", "marker", "linearGradient", "radialGradient", "filter", "style", "title", "desc", "metadata"];
/// Elements the editor has no shape for.
const ALWAYS_KEPT: &[&str] = &["image", "text", "foreignObject", "switch", "video", "audio"];
/// Definitions copied beside the kept parts when they sit outside `<defs>`.
const DEFINITIONS: &[&str] =
    &["linearGradient", "radialGradient", "pattern", "mask", "clipPath", "filter", "symbol", "marker", "style"];

/// Find the parts of `text` to keep. `None` when there are none (or the text
/// is not XML usvg would read): the file is read as shapes alone, as before.
pub(crate) fn split(text: &str) -> Option<Split> {
    let doc = Document::parse_with_options(text, usvg::roxmltree::ParsingOptions { allow_dtd: true, ..Default::default() }).ok()?;
    let root = doc.root_element();
    if root.tag_name().name() != "svg" {
        return None;
    }
    let mut kept: Vec<Node> = Vec::new();
    for c in root.children().filter(Node::is_element) {
        find(&doc, c, &mut kept);
    }
    if kept.is_empty() {
        return None;
    }
    let ns = namespaces(root);
    let view = root_transform(root);
    let parts: Vec<String> = kept
        .iter()
        .map(|n| {
            // A wrapper this module wrote is the part already; it needs a
            // wrapper of its own only for a viewBox the file has since.
            let ours = n.attribute(WRAPPER).is_some();
            let (mut open, mut close) = if ours && view.is_none() {
                (String::new(), String::new())
            } else {
                (
                    format!(
                        "<g {WRAPPER}=\"1\"{ns}{}>",
                        view.as_deref().map(|t| format!(r#" transform="{t}""#)).unwrap_or_default()
                    ),
                    String::from("</g>"),
                )
            };
            // Groups with nothing on them change nothing, and are left out:
            // the group a save writes round each layer is one.
            let mut chain: Vec<Node> = n
                .ancestors()
                .skip(1)
                .take_while(|a| *a != root)
                .filter(|a| a.is_element() && a.attributes().any(|at| at.name() != "id" && at.namespace().is_none()))
                .collect();
            chain.reverse();
            for a in chain {
                open.push_str("<g");
                for at in a.attributes() {
                    if at.name() == "id" || at.namespace().is_some() {
                        continue;
                    }
                    open.push_str(&format!(r#" {}="{}""#, at.name(), escape(at.value())));
                }
                open.push('>');
                close.push_str("</g>");
            }
            format!("{open}{}{close}", &text[n.range()])
        })
        .collect();
    // The definitions: every <defs> and loose definition outside the kept
    // parts (they travel with their part), then any element a kept part
    // points at that is neither.
    let inside_kept = |n: Node| n.ancestors().any(|a| kept.contains(&a));
    let mut defs = String::new();
    let mut copied: Vec<Node> = Vec::new();
    let own = |n: Node| n.attribute("id").is_some_and(|id| id.starts_with(OWN_IDS));
    for n in root.descendants().filter(Node::is_element) {
        let tag = n.tag_name().name();
        if inside_kept(n) || copied.iter().any(|c| n.ancestors().any(|a| a == *c)) {
            continue;
        }
        // A <defs> is unwrapped to what it holds: the saved file writes them
        // in a <defs> of its own.
        if tag == "defs" {
            copied.push(n);
            for c in n.children().filter(|c| c.is_element() && !own(*c)) {
                defs.push_str(&text[c.range()]);
                defs.push('\n');
            }
        } else if DEFINITIONS.contains(&tag) && !own(n) {
            defs.push_str(&text[n.range()]);
            defs.push('\n');
            copied.push(n);
        }
    }
    let mut wanted: HashSet<String> = HashSet::new();
    for p in &parts {
        refs_in(p, &mut wanted);
    }
    let mut extra = String::new();
    for n in root.descendants().filter(Node::is_element) {
        let Some(id) = n.attribute("id") else { continue };
        if !wanted.contains(id) || inside_kept(n) || copied.iter().any(|c| n.ancestors().any(|a| a == *c)) {
            continue;
        }
        extra.push_str(&text[n.range()]);
    }
    if !extra.is_empty() {
        defs.push_str(&extra);
        defs.push('\n');
    }
    // The text read as shapes: each kept part a marker, last first so the
    // earlier ranges still hold.
    let mut marked = text.to_string();
    for (i, n) in kept.iter().enumerate().rev() {
        let r = n.range();
        marked.replace_range(r, &format!(r##"<rect id="{MARK}{i}" width="1" height="1" fill="#000"/>"##));
    }
    Some(Split { marked, parts, defs })
}

/// Walk `n`: keep it whole, read it as shapes, or look inside.
fn find<'a, 'i>(doc: &'a Document<'i>, n: Node<'a, 'i>, kept: &mut Vec<Node<'a, 'i>>) {
    let tag = n.tag_name().name();
    if NON_RENDERING.contains(&tag) {
        return;
    }
    if n.attribute(WRAPPER).is_some() || keeps(doc, n, 0) {
        kept.push(n);
        return;
    }
    if tag == "svg" {
        if n.descendants().skip(1).filter(Node::is_element).any(|d| keeps(doc, d, 0)) {
            kept.push(n);
        }
        return;
    }
    if CONTAINERS.contains(&tag) {
        for c in n.children().filter(Node::is_element) {
            find(doc, c, kept);
        }
    }
    // A shape, a `use` of shapes, or something unknown that draws nothing.
}

/// Whether element `n` itself uses something a shape here cannot carry.
fn keeps(doc: &Document, n: Node, depth: u32) -> bool {
    let tag = n.tag_name().name();
    if ALWAYS_KEPT.contains(&tag) {
        return true;
    }
    let prop = |name: &str| -> Option<String> {
        if let Some(v) = n.attribute(name) {
            return Some(v.trim().to_string());
        }
        let style = n.attribute("style")?;
        style.split(';').find_map(|d| {
            let (k, v) = d.split_once(':')?;
            (k.trim() == name).then(|| v.trim().to_string())
        })
    };
    let set = |name: &str| prop(name).is_some_and(|v| !v.is_empty() && v != "none");
    if set("mask") || set("filter") || set("marker-start") || set("marker-mid") || set("marker-end") || set("marker") {
        return true;
    }
    if set("stroke-dasharray") {
        return true;
    }
    let target = |v: &str| -> Option<Node> {
        let id = v.trim().strip_prefix("url(")?.trim_start().strip_prefix('#')?.split(')').next()?.trim().trim_matches(['"', '\'']);
        doc.descendants().find(|d| d.attribute("id") == Some(id))
    };
    // A pattern fill, or a gradient or pattern outline: a shape here fills
    // with colour or a gradient and outlines with a colour.
    if let Some(t) = prop("fill").as_deref().and_then(target)
        && t.tag_name().name() == "pattern"
    {
        return true;
    }
    if let Some(t) = prop("stroke").as_deref().and_then(target)
        && matches!(t.tag_name().name(), "pattern" | "linearGradient" | "radialGradient")
    {
        return true;
    }
    // A clip of a clip, or a clip made of text or of a `use`.
    if let Some(c) = prop("clip-path").as_deref().and_then(target)
        && (c.attribute("clip-path").is_some() || c.descendants().any(|d| matches!(d.tag_name().name(), "text" | "use" | "image")))
    {
        return true;
    }
    // A `use` of something that would itself be kept.
    if tag == "use" && depth < 8 {
        let href = n.attributes().find(|a| a.name() == "href").map(|a| a.value().to_string());
        if let Some(t) = href.as_deref().and_then(|h| h.strip_prefix('#')).and_then(|id| doc.descendants().find(|d| d.attribute("id") == Some(id)))
            && t.descendants().filter(Node::is_element).any(|d| keeps(doc, d, depth + 1))
        {
            return true;
        }
    }
    false
}

/// `xmlns:` declarations for every prefix the root declares, so a kept part
/// that uses one (`xlink:href`, an editor's own attributes) still parses.
fn namespaces(root: Node) -> String {
    let mut out = String::new();
    for ns in root.namespaces() {
        if let Some(p) = ns.name()
            && p != "xml"
        {
            out.push_str(&format!(r#" xmlns:{p}="{}""#, escape(ns.uri())));
        }
    }
    out
}

/// The root's viewBox mapping into its width and height, as a transform, when
/// it is not the identity: what usvg folds into every shape's own transform.
fn root_transform(root: Node) -> Option<String> {
    let vb: Vec<f32> = root.attribute("viewBox")?.split(|c: char| c == ',' || c.is_whitespace()).filter(|s| !s.is_empty()).filter_map(|s| s.parse().ok()).collect();
    let [vx, vy, vw, vh] = vb[..] else { return None };
    if vw <= 0.0 || vh <= 0.0 {
        return None;
    }
    let len = |name: &str, fallback: f32| -> f32 {
        root.attribute(name)
            .and_then(|v| {
                let v = v.trim();
                let num = v.trim_end_matches(|c: char| c.is_ascii_alphabetic() || c == '%');
                if v.ends_with('%') {
                    return None;
                }
                num.trim().parse::<f32>().ok().map(|n| match &v[num.len()..] {
                    "pt" => n * 4.0 / 3.0,
                    "pc" => n * 16.0,
                    "mm" => n * 96.0 / 25.4,
                    "cm" => n * 96.0 / 2.54,
                    "in" => n * 96.0,
                    _ => n,
                })
            })
            .unwrap_or(fallback)
    };
    let (w, h) = (len("width", vw), len("height", vh));
    let par = root.attribute("preserveAspectRatio").unwrap_or("xMidYMid meet");
    let (sx, sy, tx, ty) = if par.trim() == "none" {
        (w / vw, h / vh, 0.0, 0.0)
    } else {
        let slice = par.contains("slice");
        let s = if slice { (w / vw).max(h / vh) } else { (w / vw).min(h / vh) };
        let align = par.split_whitespace().next().unwrap_or("xMidYMid");
        let fx = if align.contains("xMin") { 0.0 } else if align.contains("xMax") { 1.0 } else { 0.5 };
        let fy = if align.contains("YMin") { 0.0 } else if align.contains("YMax") { 1.0 } else { 0.5 };
        (s, s, (w - vw * s) * fx, (h - vh * s) * fy)
    };
    let (ex, ey) = (tx - vx * sx, ty - vy * sy);
    if (sx - 1.0).abs() < 1e-6 && (sy - 1.0).abs() < 1e-6 && ex.abs() < 1e-6 && ey.abs() < 1e-6 {
        return None;
    }
    Some(format!("matrix({sx} 0 0 {sy} {ex} {ey})"))
}

/// Every id `text` points at with `url(#id)` or `href="#id"`.
fn refs_in(text: &str, out: &mut HashSet<String>) {
    for (i, _) in text.match_indices("url(#") {
        let rest = &text[i + 5..];
        if let Some(end) = rest.find(')') {
            out.insert(rest[..end].trim().trim_matches(['"', '\'']).to_string());
        }
    }
    for pat in ["href=\"#", "href='#"] {
        for (i, _) in text.match_indices(pat) {
            let rest = &text[i + pat.len()..];
            if let Some(end) = rest.find(['"', '\'']) {
                out.insert(rest[..end].to_string());
            }
        }
    }
}

fn escape(v: &str) -> String {
    v.replace('&', "&amp;").replace('"', "&quot;").replace('<', "&lt;")
}

/// A kept part drawn as the pixels of a `w`×`h` canvas, with the definitions
/// it uses: exactly what the saved SVG draws there.
pub(crate) fn draw(part: &str, defs: &str, w: u32, h: u32) -> Vec<u8> {
    let doc = standalone(part, defs, w, h);
    let (w, h) = (w.max(1), h.max(1));
    let Ok(tree) = usvg::Tree::from_str(&doc, &usvg::Options::default(), &usvg::Resolvers::default()) else {
        return vec![0; (w * h * 4) as usize];
    };
    let Some(mut pixmap) = resvg::tiny_skia::Pixmap::new(w, h) else { return vec![0; (w * h * 4) as usize] };
    resvg::render(&tree, resvg::tiny_skia::Transform::identity(), &mut pixmap.as_mut());
    let mut out = Vec::with_capacity((w * h * 4) as usize);
    for p in pixmap.pixels() {
        let c = p.demultiply();
        out.extend_from_slice(&[c.red(), c.green(), c.blue(), c.alpha()]);
    }
    out
}

/// One kept part as an SVG document of its own.
pub(crate) fn standalone(part: &str, defs: &str, w: u32, h: u32) -> String {
    format!(
        "<svg xmlns=\"http://www.w3.org/2000/svg\" xmlns:xlink=\"http://www.w3.org/1999/xlink\" width=\"{w}\" height=\"{h}\" viewBox=\"0 0 {w} {h}\"><defs>{defs}</defs>{part}</svg>"
    )
}
