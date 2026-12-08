//! FCPXML `<title>` elements as a caption track (ySquad).
//!
//! `craft-timeline` skips titles with a warning. This pass runs after it on the same document:
//! every title with text (on a storyline or connected to a clip) becomes a caption block on a
//! "Titles" caption track of its sequence, so it burns in on export. Times go through the parent
//! clip's start; overlaps are cut at the next title. The style comes from the first text style.

use filmcraft_project::{Caption, CaptionAlign, CaptionAnchor, CaptionFormat, CaptionStyle, CaptionTrack, ClipId, TrackId};
use filmcraft_time::{TICKS_PER_SECOND, Tick};
use roxmltree::Node;

/// The warning `craft-timeline` gives for the titles this pass imports.
const SKIPPED_TITLES: &str = "FCPXML <title> elements are not supported and were skipped";

struct Cue {
    start: Tick,
    duration: Tick,
    text: String,
    style: Option<CaptionStyle>,
}

pub(crate) fn apply(text: &str, imported: &mut crate::Imported, report: &mut crate::Report) {
    let opts = roxmltree::ParsingOptions { allow_dtd: true, ..roxmltree::ParsingOptions::default() };
    let Ok(doc) = roxmltree::Document::parse_with_options(text, opts) else {
        return;
    };
    let total = doc.descendants().filter(|n| n.has_tag_name("title")).count();
    if total == 0 {
        return;
    }
    let sequences: Vec<_> = doc.descendants().filter(|n| n.has_tag_name("sequence") && n.ancestors().any(|a| a.has_tag_name("project"))).collect();
    let mut imported_n = 0;
    for (seq_id, seq_node) in imported.sequences.clone().into_iter().zip(sequences) {
        let Some(spine) = elements(seq_node).find(|c| c.has_tag_name("spine")) else {
            continue;
        };
        let frame = imported.project.sequence(seq_id).map(|s| (s.settings.width, s.settings.height)).unwrap_or((1920, 1080));
        let mut cues = Vec::new();
        storyline(spine, Tick::ZERO, frame, 0, &mut cues);
        if cues.is_empty() {
            continue;
        }
        let n = cues.len();
        let track = title_track(&mut imported.project, cues);
        if let Some(seq) = imported.project.sequence_mut(seq_id) {
            seq.caption_tracks.push(track);
            imported_n += n;
        }
    }
    if imported_n == 0 {
        return;
    }
    if imported_n == total {
        report.entries.retain(|e| e.message != SKIPPED_TITLES);
    }
    report.info(format!("{imported_n} FCPXML titles were imported as captions on the \"Titles\" caption track"));
}

/// Walk a storyline whose children's offsets map to timeline time `origin + offset`.
fn storyline(spine: Node, origin: Tick, frame: (u32, u32), depth: u32, out: &mut Vec<Cue>) {
    if depth > 64 {
        return;
    }
    for el in elements(spine).filter(|e| !e.has_tag_name("transition")) {
        let t0 = origin + attr_time(el, "offset").unwrap_or(Tick::ZERO);
        element(el, t0, frame, depth + 1, out);
    }
}

/// One element at timeline time `t0`: a title, or a clip whose connected children may hold titles.
fn element(el: Node, t0: Tick, frame: (u32, u32), depth: u32, out: &mut Vec<Cue>) {
    if depth > 64 {
        return;
    }
    let dur = attr_time(el, "duration").unwrap_or(Tick::ZERO);
    if el.has_tag_name("title") {
        if let Some(cue) = cue(el, t0, dur, frame) {
            out.push(cue);
        }
        return;
    }
    let local_start = attr_time(el, "start").unwrap_or(Tick::ZERO);
    for c in elements(el) {
        if c.attribute("lane").and_then(|l| l.trim().parse::<i32>().ok()).is_none() {
            continue;
        }
        let ct0 = t0 + (attr_time(c, "offset").unwrap_or(Tick::ZERO) - local_start);
        if c.has_tag_name("spine") {
            let first = elements(c).filter(|x| !x.has_tag_name("transition")).find_map(|x| attr_time(x, "offset")).unwrap_or(Tick::ZERO);
            storyline(c, ct0 - first, frame, depth + 1, out);
        } else {
            element(c, ct0, frame, depth + 1, out);
        }
    }
}

/// The sequence's titles as one caption track. Titles that overlap are cut at the next one's
/// start, as caption blocks never overlap.
fn title_track(project: &mut filmcraft_project::Project, mut cues: Vec<Cue>) -> CaptionTrack {
    cues.sort_by_key(|c| c.start);
    let mut t = CaptionTrack::new(TrackId(project.alloc_id()), "Titles".into(), CaptionFormat::Subtitle);
    t.language = String::new();
    if let Some(style) = cues.iter().find_map(|c| c.style.clone()) {
        t.style = style;
    }
    for i in 0..cues.len() {
        let start = cues[i].start.max(Tick::ZERO);
        let mut end = cues[i].start + cues[i].duration;
        if let Some(next) = cues.get(i + 1) {
            end = end.min(next.start);
        }
        if end > start {
            let id = ClipId(project.alloc_id());
            let text = std::mem::take(&mut cues[i].text);
            t.captions.push(Caption { id, start, duration: end - start, text, speaker: None, cue_id: None, settings: String::new() });
        }
    }
    t
}

/// A `<title>` with text, as a caption block starting at `t0`.
fn cue(el: Node, t0: Tick, dur: Tick, frame: (u32, u32)) -> Option<Cue> {
    let text: String = child(el, "text")?.descendants().filter(|n| n.is_text()).filter_map(|n| n.text()).collect();
    let text = text.trim().to_string();
    if text.is_empty() || dur <= Tick::ZERO {
        return None;
    }
    Some(Cue { start: t0, duration: dur, text, style: style(el, frame) })
}

/// The caption style closest to a title's first text style: font, size, colour, stroke as outline
/// (no background box, titles have none) and the vertical position as anchor + margin.
///
/// FCP sizes text against the shorter side of the frame; caption sizes are per 1080 lines of
/// height, so sizes scale by short / height.
fn style(el: Node, frame: (u32, u32)) -> Option<CaptionStyle> {
    let ts = child(el, "text-style-def").and_then(|d| child(d, "text-style"))?;
    let k = if frame.1 > 0 { frame.0.min(frame.1) as f32 / frame.1 as f32 } else { 1.0 };
    let f32_attr = |name: &str| ts.attribute(name).and_then(|v| v.trim().parse::<f32>().ok());
    let mut s = CaptionStyle { background: false, ..CaptionStyle::default() };
    if let Some(font) = ts.attribute("font").filter(|f| !f.is_empty()) {
        s.font = font.to_string();
    }
    if let Some(size) = f32_attr("fontSize").filter(|v| *v > 0.0) {
        s.size = size * k;
    }
    if let Some(c) = ts.attribute("fontColor").and_then(rgba) {
        s.color = c;
    }
    // FCP draws a negative stroke width outside the glyphs; the outline is always outside.
    if let Some(w) = f32_attr("strokeWidth").filter(|w| *w != 0.0) {
        s.outline = w.abs() * k;
        if let Some(c) = ts.attribute("strokeColor").and_then(rgba) {
            s.outline_color = c;
        }
    }
    s.align = match ts.attribute("alignment") {
        Some("left") => CaptionAlign::Left,
        Some("right") => CaptionAlign::Right,
        _ => CaptionAlign::Center,
    };
    // Position is in % of the frame height from the centre, y up.
    let y = child(el, "adjust-transform").and_then(|a| a.attribute("position")).map_or(0.0, |p| pair(p).1);
    (s.anchor, s.margin) = if y < -1e-9 {
        (CaptionAnchor::Bottom, (0.5 + y / 100.0) as f32)
    } else if y > 1e-9 {
        (CaptionAnchor::Top, (0.5 - y / 100.0) as f32)
    } else {
        (CaptionAnchor::Middle, 0.0)
    };
    s.margin = s.margin.clamp(0.0, 0.45);
    Some(s)
}

fn elements<'a, 'i>(n: Node<'a, 'i>) -> impl Iterator<Item = Node<'a, 'i>> {
    n.children().filter(|c| c.is_element())
}

fn child<'a, 'i>(n: Node<'a, 'i>, name: &str) -> Option<Node<'a, 'i>> {
    elements(n).find(|c| c.has_tag_name(name))
}

fn attr_time(n: Node, name: &str) -> Option<Tick> {
    n.attribute(name).and_then(parse_time)
}

/// FCPXML rational time (`"21s"`, `"1001/30000s"`) in ticks.
fn parse_time(s: &str) -> Option<Tick> {
    let s = s.trim().strip_suffix('s').unwrap_or(s.trim());
    if s.is_empty() {
        return None;
    }
    if let Some((a, b)) = s.split_once('/') {
        let a: i128 = a.trim().parse().ok()?;
        let b: i128 = b.trim().parse().ok()?;
        if b == 0 {
            return None;
        }
        let n = a * TICKS_PER_SECOND as i128;
        let q = n.div_euclid(b);
        let r = n.rem_euclid(b);
        return Some(Tick((if 2 * r >= b.abs() { q + 1 } else { q }) as i64));
    }
    if let Ok(i) = s.parse::<i64>() {
        return Some(Tick(i * TICKS_PER_SECOND));
    }
    s.parse::<f64>().ok().map(Tick::from_seconds_f64)
}

/// FCPXML colour `"r g b a"` (0..1) as sRGB bytes.
fn rgba(v: &str) -> Option<[u8; 4]> {
    let c: Vec<f64> = v.split_whitespace().map(|x| x.parse::<f64>()).collect::<std::result::Result<_, _>>().ok()?;
    let b = |x: f64| (x.clamp(0.0, 1.0) * 255.0).round() as u8;
    match c[..] {
        [r, g, bl] => Some([b(r), b(g), b(bl), 255]),
        [r, g, bl, a] => Some([b(r), b(g), b(bl), b(a)]),
        _ => None,
    }
}

fn pair(v: &str) -> (f64, f64) {
    let mut it = v.split_whitespace().filter_map(|s| s.parse::<f64>().ok());
    let x = it.next().unwrap_or(0.0);
    (x, it.next().unwrap_or(x))
}
