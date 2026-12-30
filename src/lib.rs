//! HTML/CSS surfaces for Windows.
pub mod audio;
pub mod clipboard;
pub mod compose;
pub mod d3d;
pub mod dom;
pub mod keys;
pub mod live;
pub use blitz_dom::NodeId;
pub use live::Shown;
pub mod scroll;
pub mod shim;
pub mod sound;
pub mod text;
pub mod text_input;
use std::{fs, io::BufWriter, path::Path};

use blitz_dom::{BaseDocument, DocumentConfig};
use blitz_html::HtmlDocument;
use blitz_traits::net::DataUriNetProvider;
use blitz_traits::shell::{ColorScheme, Viewport};
#[derive(Clone, Debug, Default)]
pub struct KeyEvent {
    pub key: String,
    pub code: String,
    pub ctrl: bool,
    pub shift: bool,
    pub alt: bool,
    pub repeat: bool,
}
/// Inline `<svg><use href="#id"></use></svg>` sprite references: copy the
/// symbol's children into the `<svg>` and its viewBox onto the `<svg>` tag.
/// The native DOM builder emits icons inline; this is for captured DOMs.
pub fn expand_svg_uses(html: &str) -> String {
    use std::collections::HashMap;
    let mut symbols: HashMap<&str, (&str, &str)> = HashMap::new();
    let mut at = 0;
    while let Some(start) = html[at..].find("<symbol ").map(|i| i + at) {
        let tag_end = html[start..]
            .find('>')
            .map(|i| i + start)
            .unwrap_or(html.len());
        let tag = &html[start..tag_end];
        let close = html[tag_end..]
            .find("</symbol>")
            .map(|i| i + tag_end)
            .unwrap_or(html.len());
        if let Some(id) = attr_value(tag, "id") {
            if let Some(content) = html.get(tag_end + 1..close) {
                symbols.insert(id, (attr_value(tag, "viewBox").unwrap_or(""), content));
            }
        }
        at = close;
    }

    let mut out = String::with_capacity(html.len() * 2);
    let mut copied = 0;
    let mut at = 0;
    while let Some(use_start) = html[at..].find("<use ").map(|i| i + at) {
        let use_tag_end = html[use_start..]
            .find('>')
            .map(|i| i + use_start + 1)
            .unwrap_or(html.len());
        let mut use_end = use_tag_end;
        if html[use_end..].starts_with("</use>") {
            use_end += "</use>".len();
        }
        at = use_end;
        let Some(id) =
            attr_value(&html[use_start..use_tag_end], "href").and_then(|h| h.strip_prefix('#'))
        else {
            continue;
        };
        let Some(&(view_box, body)) = symbols.get(id) else {
            continue;
        };
        // The enclosing <svg ...> start tag: add a viewBox when it has none.
        let svg_start = html[..use_start].rfind("<svg").unwrap_or(use_start);
        let svg_tag_end = html[svg_start..]
            .find('>')
            .map(|i| i + svg_start)
            .unwrap_or(use_start);
        if svg_start >= copied
            && svg_tag_end < use_start
            && !html[svg_start..svg_tag_end].contains("viewBox")
        {
            out.push_str(&html[copied..svg_tag_end]);
            out.push_str(" viewBox=\"");
            out.push_str(view_box);
            out.push('"');
            copied = svg_tag_end;
        }
        out.push_str(&html[copied..use_start]);
        out.push_str(body);
        copied = use_end;
    }
    out.push_str(&html[copied..]);
    out
}

fn attr_value<'a>(tag: &'a str, name: &str) -> Option<&'a str> {
    let mut at = 0;
    while let Some(i) = tag[at..].find(name).map(|i| i + at) {
        let before_ok = i > 0 && tag.as_bytes()[i - 1].is_ascii_whitespace();
        let rest = &tag[i + name.len()..];
        if before_ok && rest.starts_with("=\"") {
            let value = &rest[2..];
            return value.find('"').map(|end| &value[..end]);
        }
        at = i + name.len();
    }
    None
}

/// A live HTML document. Surface dimensions and output pixels are physical;
/// layout, hit testing and pointer coordinates use CSS pixels.
pub struct Surface {
    pub clipboard: std::sync::Arc<clipboard::Clipboard>,
    wheel: scroll::Wheel,
    pressed: Option<NodeId>,
    doc: HtmlDocument,
    width: u32,
    height: u32,
    scale: f32,
    now: std::time::Duration,
    cache: compose::Cache,
}

impl Surface {
    pub fn new(html: &str, width: u32, height: u32) -> Self {
        Self::embedded(html, width, height, 1.0)
    }

    /// Resolve the first layout at the host's device pixels per CSS pixel.
    pub fn embedded(html: &str, width: u32, height: u32, scale: f64) -> Self {
        let scale = scale as f32;
        assert!(scale.is_finite() && scale > 0.0);
        let clipboard = std::sync::Arc::new(clipboard::Clipboard::default());
        let mut doc = load(html, width, height, scale);
        doc.set_shell_provider(clipboard.clone());
        let mut surface = Self {
            doc,
            clipboard,
            wheel: Default::default(),
            pressed: None,
            width,
            height,
            scale,
            now: std::time::Duration::ZERO,
            cache: compose::Cache::default(),
        };
        // The document appears at t = 0: entry animations start here.
        surface.advance(std::time::Duration::ZERO);
        surface
    }

    pub fn document(&mut self) -> &mut BaseDocument {
        &mut self.doc
    }

    /// Advance the clock to `t` (since creation) and restyle / relayout.
    pub fn advance(&mut self, t: std::time::Duration) {
        self.now = t;
        self.wheel.tick(&mut dom::Dom::new(&mut self.doc), t);
        let origin = self.doc.time_origin();
        self.doc.handle_messages();
        self.doc.resolve_frame(origin + t);
    }

    pub fn now(&self) -> std::time::Duration {
        self.now
    }

    /// Border box (x, y, w, h) of the first element matching `selector`.
    pub fn rect_of(&self, selector: &str) -> Option<(f32, f32, f32, f32)> {
        let id = self.doc.query_selector(selector).ok()??;
        let r = dom::client_rect(&self.doc, id)?;
        Some((r.x as f32, r.y as f32, r.width as f32, r.height as f32))
    }

    /// Centre of the first element matching `selector`, in CSS pixels.
    pub fn center_of(&self, selector: &str) -> Option<(f32, f32)> {
        let id = self.doc.query_selector(selector).ok()??;
        let r = dom::client_rect(&self.doc, id)?;
        Some(((r.x + r.width / 2.0) as f32, (r.y + r.height / 2.0) as f32))
    }

    /// Give the document another viewport (the window was resized).
    pub fn resize(&mut self, width: u32, height: u32) {
        self.resize_scaled(width, height, self.scale());
    }

    /// Update physical dimensions and device scale in one layout change.
    pub fn resize_scaled(&mut self, width: u32, height: u32, scale: f64) {
        let scale = scale as f32;
        assert!(scale.is_finite() && scale > 0.0);
        (self.width, self.height) = (width, height);
        self.scale = scale;
        self.doc
            .set_viewport(Viewport::new(width, height, scale, ColorScheme::Light));
    }

    /// Width and height in device pixels.
    pub fn size(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    /// Device pixels per CSS pixel.
    pub fn scale(&self) -> f64 {
        f64::from(self.scale)
    }

    /// Draw the current frame into `pixels()`, redrawing what changed.
    pub fn draw(&mut self) -> compose::Frame {
        let (w, h) = self.size();
        compose::draw_recorded(w, h, &mut self.cache, |scene| {
            blitz_paint::paint_scene(scene, &mut self.doc, 1.0, w, h, 0, 0);
        })
    }

    /// The last drawn frame, premultiplied RGBA.
    pub fn pixels(&self) -> &[u8] {
        self.cache.pixels()
    }

    /// Whether CSS animations, transitions or scrolls still run.
    pub fn is_animating(&self) -> bool {
        self.wheel.active() || self.doc.is_animating()
    }

    /// Pointer moved to (x, y) in CSS pixels; true if hover changed.
    pub fn hover(&mut self, x: f32, y: f32) -> bool {
        self.doc.set_hover_to(x, y)
    }
    /// Call on mouse motion. Returns the changed range control while dragging.
    pub fn pointer_move(&mut self, x: f32, y: f32) -> Option<NodeId> {
        self.hover(x, y);
        let id = self.pressed?;
        let mut dom = self.dom();
        if !dom.alive(id) || !dom.matches(id, "input[type=range]") {
            return None;
        }
        let bounds = dom.rect(id)?;
        if bounds.width <= 0. {
            return None;
        }
        let (min, max, _) = dom.range_params(id);
        let old = dom.range_value(id);
        let next = dom.set_range_value(
            id,
            min + (max - min) * ((x as f64 - bounds.x) / bounds.width).clamp(0., 1.),
        );
        (next != old).then_some(id)
    }

    pub fn dom(&mut self) -> dom::Dom<'_> {
        dom::Dom::new(&mut self.doc)
    }
    pub fn cursor(&self) -> cursor_icon::CursorIcon {
        self.doc.get_cursor().unwrap_or_default()
    }
    pub fn wheel(&mut self, x: f32, y: f32, notches: f64) {
        self.doc.resolve_at_frame_time();
        if let Some(id) = self.doc.element_from_point(x, y) {
            self.wheel.turn(
                &mut dom::Dom::new(&mut self.doc),
                id,
                notches,
                self.now,
                true,
            );
        }
    }

    fn target(&mut self, x: f32, y: f32) -> Option<NodeId> {
        self.doc.resolve_at_frame_time();
        let hit = self.doc.element_from_point(x, y)?;
        let dom = self.dom();
        let id = dom.closest(
            hit,
            "button,input,textarea,select,a,[data-action],[tabindex]",
        )?;
        (!dom.has_attr(id, "disabled") && dom.closest(id, "[inert]").is_none()).then_some(id)
    }
    pub fn blur(&mut self) {
        self.pressed = None;
        self.dom().blur();
    }
    pub fn pointer_down(&mut self, x: f32, y: f32) {
        self.pressed = self.target(x, y);
        if let Some(id) = self.pressed {
            self.dom().focus(id);
            self.doc.set_focus_visible(false);
            self.pointer_move(x, y);
        } else {
            self.dom().blur();
        }
    }
    /// Returns the activated control. The host can read `data-action` from it.
    pub fn pointer_up(&mut self, x: f32, y: f32) -> Option<NodeId> {
        let id = self.pressed.take()?;
        if self.target(x, y)? != id {
            return None;
        }
        self.activate(id);
        Some(id)
    }
    fn activate(&mut self, id: NodeId) {
        let mut dom = self.dom();
        if dom.matches(id, "input[type=checkbox]") {
            if dom.has_attr(id, "checked") {
                dom.remove_attr(id, "checked");
            } else {
                dom.set_attr(id, "checked", "");
            }
        }
    }
    /// Returns an edited or activated control. Use DOM names such as `Tab` or `Enter`.
    pub fn key(&mut self, e: &KeyEvent, down: bool) -> Option<NodeId> {
        self.doc.resolve_at_frame_time();
        let mut dom = dom::Dom::new(&mut self.doc);
        if down && e.key == "Tab" {
            let mut ids = dom.qa("button,input,textarea,select,a[href],[tabindex]");
            ids.retain(|&id| {
                dom.closest(id, "[disabled],[hidden],[inert],[tabindex='-1']")
                    .is_none()
                    && dom.rect(id).is_some_and(|r| r.width > 0. && r.height > 0.)
            });
            if e.shift {
                ids.reverse();
            }
            if !ids.is_empty() {
                let i = ids
                    .iter()
                    .position(|&id| Some(id) == dom.focused())
                    .map_or(0, |i| (i + 1) % ids.len());
                dom.focus(ids[i]);
                dom.doc.set_focus_visible(true);
                dom.reveal(ids[i]);
            }
            return None;
        }
        let id = dom.focused()?;
        if down
            && matches!(
                e.key.as_str(),
                "ArrowLeft" | "ArrowRight" | "ArrowDown" | "ArrowUp"
            )
        {
            let forward = matches!(e.key.as_str(), "ArrowRight" | "ArrowUp");
            if dom.matches(id, "input[type=range]") {
                let (_, _, step) = dom.range_params(id);
                dom.set_range_value(id, dom.range_value(id) + if forward { step } else { -step });
                return Some(id);
            }
            if dom.tag(id) == "select" {
                let len = dom.options(id).len();
                if len == 0 {
                    return None;
                }
                let i = dom.select_index(id);
                let next = if matches!(e.key.as_str(), "ArrowDown" | "ArrowRight") {
                    (i + 1).min(len - 1)
                } else {
                    i.saturating_sub(1)
                };
                dom.set_select_index(id, next);
                return Some(id);
            }
        }
        if !text_input::is_text_field(dom.doc, id) {
            if down && !e.repeat && matches!(e.key.as_str(), "Enter" | " ") {
                self.activate(id);
                return Some(id);
            }
            return None;
        }
        let paste =
            down && ((e.ctrl && e.key.eq_ignore_ascii_case("v")) || (e.shift && e.key == "Insert"));
        if dom.has_attr(id, "data-cy-placeholder") {
            if !(paste || down && !e.ctrl && !e.alt && e.key.chars().count() == 1) {
                return None;
            }
            dom.remove_attr(id, "data-cy-placeholder");
            dom.set_attr(id, "value", "");
        }
        let edits = if paste {
            let mut s = self.clipboard.get().replace("\r\n", "\n");
            if dom.tag(id) == "input" {
                s = s.replace('\n', " ");
            }
            text_input::paste(dom.doc, s)
        } else {
            text_input::key(dom.doc, e, down)
        };
        if dom.input_value(id).is_empty() && dom.has_attr(id, "placeholder") {
            dom.set_value(id, "");
        }
        edits.input.first().copied()
    }

    /// The current frame's drawing commands: cheap, and they can be drawn on
    /// another thread (`compose::rasterize`).
    pub fn record(&mut self) -> anyrender::Scene {
        let mut scene = anyrender::Scene::new();
        blitz_paint::paint_scene(
            &mut scene,
            &mut self.doc,
            1.0,
            self.width,
            self.height,
            0,
            0,
        );
        scene
    }

    /// Paint the current frame: straight RGBA and the backdrop regions.
    pub fn paint(&mut self) -> (Vec<u8>, Vec<compose::Backdrop>) {
        let frame = self.draw();
        let mut buf = self.cache.pixels().to_vec();
        unpremultiply(&mut buf);
        (buf, frame.backdrops)
    }
}
/// What the pointer should look like (`cursor`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(u32)]
pub enum Pointer {
    #[default]
    Arrow,
    Hand,
    Text,
    Move,
    ResizeNwse,
    ResizeEw,
    ResizeNs,
    Forbidden,
}
/// Style, lay out and paint an HTML document with its entry animations
/// finished (like the browser reference); returns straight RGBA.
pub fn render_html(html: &str, width: u32, height: u32) -> Vec<u8> {
    let mut surface = Surface::new(html, width, height);
    for step in 0..4u64 {
        surface.advance(std::time::Duration::from_secs(step * 2));
    }
    surface.paint().0
}

fn load(html: &str, width: u32, height: u32, scale: f32) -> HtmlDocument {
    let mut html = shim::shim_css(&expand_svg_uses(html));
    let head = html.find("<head>").map(|i| i + "<head>".len()).unwrap_or(0);
    html.insert_str(head, &format!("<style>{}</style>", shim::SHIM_CSS));
    let html = html.as_str();
    let config = DocumentConfig {
        viewport: Some(Viewport::new(width, height, scale, ColorScheme::Light)),
        net_provider: Some(DataUriNetProvider::shared(None)),
        // innerHTML for the app's markup.
        html_parser_provider: Some(std::sync::Arc::new(blitz_html::HtmlProvider)),
        ..Default::default()
    };
    let mut doc = HtmlDocument::from_html(html, config);
    let root = doc.root_node().id;
    shim::apply(&mut doc, root);
    doc
}
fn unpremultiply(buf: &mut [u8]) {
    for px in buf.chunks_exact_mut(4) {
        let a = px[3] as u32;
        if a != 0 && a != 255 {
            for c in &mut px[..3] {
                *c = ((*c as u32 * 255 + a / 2) / a).min(255) as u8;
            }
        }
    }
}

pub fn write_png(path: &Path, width: u32, height: u32, rgba: &[u8]) {
    let file = fs::File::create(path).expect("create png");
    let mut enc = png::Encoder::new(BufWriter::new(file), width, height);
    enc.set_color(png::ColorType::Rgba);
    enc.set_depth(png::BitDepth::Eight);
    enc.write_header()
        .expect("png header")
        .write_image_data(rgba)
        .expect("png data");
}
