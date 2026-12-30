//! DOM operations over a Blitz document: queries, markup,
//! attributes, classes and inline custom properties. New markup gets the form
//! control parts (see `shim`) as soon as it is inserted.
//!
//! Check `alive` when holding a node ID across markup changes.

use blitz_dom::{BaseDocument, LocalName, NodeId, QualName, ns};

use crate::shim;

pub struct Dom<'a> {
    pub doc: &'a mut BaseDocument,
}

fn qual(name: &str) -> QualName {
    QualName::new(None, ns!(), LocalName::from(name))
}

impl<'a> Dom<'a> {
    pub fn new(doc: &'a mut BaseDocument) -> Self {
        Dom { doc }
    }

    /// Whether `id` still exists (attached or not).
    pub fn alive(&self, id: NodeId) -> bool {
        self.doc.get_node(id).is_some()
    }

    pub fn q(&self, selector: &str) -> Option<NodeId> {
        // The document maintains an index in tree order, including duplicate
        // IDs. Leave compound, escaped and non-identifier selectors to Stylo.
        if let Some(id) = selector.strip_prefix('#')
            && id.as_bytes().first().is_some_and(u8::is_ascii_alphabetic)
            && id
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-'))
            && let Some(node) = self.doc.get_element_by_id(id)
        {
            return Some(node);
        }
        self.doc.query_selector(selector).ok().flatten()
    }

    pub fn qa(&self, selector: &str) -> Vec<NodeId> {
        self.doc
            .query_selector_all(selector)
            .map(|v| v.into_vec())
            .unwrap_or_default()
    }

    pub fn q_in(&self, root: NodeId, selector: &str) -> Option<NodeId> {
        self.doc.get_node(root)?;
        self.doc.query_selector_in(root, selector).ok().flatten()
    }

    pub fn qa_in(&self, root: NodeId, selector: &str) -> Vec<NodeId> {
        if !self.alive(root) {
            return Vec::new();
        }
        self.doc
            .query_selector_all_in(root, selector)
            .map(|v| v.into_vec())
            .unwrap_or_default()
    }

    /// `el.closest(selector)`.
    pub fn closest(&self, id: NodeId, selector: &str) -> Option<NodeId> {
        self.doc.get_node(id)?;
        self.doc.closest(id, selector).ok().flatten()
    }

    pub fn matches(&self, id: NodeId, selector: &str) -> bool {
        self.closest(id, selector) == Some(id)
    }

    pub fn attr_ref(&self, id: NodeId, name: &str) -> Option<&str> {
        self.doc.get_node(id)?.attr(LocalName::from(name))
    }

    pub fn attr(&self, id: NodeId, name: &str) -> Option<String> {
        self.attr_ref(id, name).map(str::to_string)
    }

    pub fn has_attr(&self, id: NodeId, name: &str) -> bool {
        self.attr_ref(id, name).is_some()
    }

    pub fn set_attr(&mut self, id: NodeId, name: &str, value: &str) {
        if self.alive(id) && self.attr_ref(id, name) != Some(value) {
            self.doc.mutate().set_attribute(id, qual(name), value);
        }
    }

    pub fn remove_attr(&mut self, id: NodeId, name: &str) {
        if self.has_attr(id, name) {
            self.doc.mutate().clear_attribute(id, qual(name));
        }
    }

    pub fn set_hidden(&mut self, id: NodeId, hidden: bool) {
        if hidden {
            self.set_attr(id, "hidden", "");
        } else {
            self.remove_attr(id, "hidden");
        }
    }

    pub fn is_hidden(&self, id: NodeId) -> bool {
        self.has_attr(id, "hidden")
    }

    /// `input.value = v`, keeping the placeholder shim (see `shim::apply`).
    pub fn set_value(&mut self, id: NodeId, value: &str) {
        let placeholder = self.attr(id, "placeholder").filter(|p| !p.is_empty());
        match placeholder {
            Some(p) if value.is_empty() => {
                self.set_attr(id, "value", &p);
                self.set_attr(id, "data-cy-placeholder", "");
            }
            _ => {
                self.remove_attr(id, "data-cy-placeholder");
                self.set_attr(id, "value", value);
            }
        }
    }

    /// `input.select()`: select all the text of the focused field.
    pub fn select_all(&mut self, id: NodeId) {
        self.doc.resolve_at_frame_time();
        if self.focused() != Some(id)
            || self.has_attr(id, "data-cy-placeholder")
            || !crate::text_input::is_text_field(self.doc, id)
        {
            return;
        }
        let all = crate::KeyEvent {
            key: "a".into(),
            code: "KeyA".into(),
            ctrl: true,
            ..Default::default()
        };
        crate::text_input::key(self.doc, &all, true);
    }

    /// `input.value`: the edited text of a text control, else its attribute.
    pub fn input_value(&self, id: NodeId) -> String {
        let Some(node) = self.doc.get_node(id) else {
            return String::new();
        };
        if self.has_attr(id, "data-cy-placeholder") {
            return String::new();
        }
        if let Some(data) = node.element_data().and_then(|e| e.text_input_data()) {
            return data.editor.raw_text().to_string();
        }
        self.attr(id, "value").unwrap_or_default()
    }

    pub fn tag(&self, id: NodeId) -> String {
        self.doc
            .get_node(id)
            .and_then(|n| n.element_data())
            .map(|e| e.name.local.to_string())
            .unwrap_or_default()
    }

    /// The `<option>` elements of a select, in order.
    pub fn options(&self, select: NodeId) -> Vec<NodeId> {
        self.qa_in(select, "option")
    }

    /// `select.selectedIndex`.
    pub fn select_index(&self, select: NodeId) -> usize {
        self.selected_index(&self.options(select))
    }

    fn selected_index(&self, options: &[NodeId]) -> usize {
        options
            .iter()
            .rposition(|&o| self.has_attr(o, "selected"))
            .unwrap_or(0)
    }

    /// `option.value`: its value attribute, else its text.
    pub fn option_value(&self, option: NodeId) -> String {
        self.attr(option, "value")
            .unwrap_or_else(|| self.text(option).trim().to_string())
    }

    /// `select.value`.
    pub fn select_value(&self, select: NodeId) -> String {
        let options = self.options(select);
        options
            .get(self.selected_index(&options))
            .map(|&o| self.option_value(o))
            .unwrap_or_default()
    }

    /// `select.selectedIndex = i`, with the shim's value box.
    pub fn set_select_index(&mut self, select: NodeId, index: usize) {
        let options = self.options(select);
        for (i, &o) in options.iter().enumerate() {
            if i == index {
                self.set_attr(o, "selected", "");
            } else {
                self.remove_attr(o, "selected");
            }
        }
        if let (Some(&o), Some(value_box)) = (options.get(index), self.q_in(select, "cy-value")) {
            let text = self.text(o);
            self.set_text(value_box, &text);
        }
    }

    /// min, max, step of a range input (HTML defaults 0, 100, 1).
    pub fn range_params(&self, range: NodeId) -> (f64, f64, f64) {
        let num = |k: &str, d: f64| {
            self.attr(range, k)
                .and_then(|v| v.trim().parse::<f64>().ok())
                .unwrap_or(d)
        };
        let step = num("step", 1.0);
        (
            num("min", 0.0),
            num("max", 100.0),
            if step > 0.0 { step } else { 1.0 },
        )
    }

    /// The value a range input takes for `v`: clamped and on a step from min.
    pub fn sanitize_range(&self, range: NodeId, v: f64) -> f64 {
        let (min, max, step) = self.range_params(range);
        if !v.is_finite() {
            return min;
        }
        let max = max.max(min);
        let mut n = min + ((v - min) / step).round() * step;
        if n > max {
            n = min + ((max - min) / step).floor() * step;
        }
        let n = n.max(min);
        // Step arithmetic noise (0.1 + 0.2): keep the step's decimals.
        let decimals = self
            .attr(range, "step")
            .and_then(|s| s.split('.').nth(1).map(str::len))
            .unwrap_or(0) as i32;
        let scale = 10f64.powi(decimals.max(0) + 6);
        (n * scale).round() / scale
    }

    /// `range.value = v` (sanitized), with the shim's thumb position.
    pub fn set_range_value(&mut self, range: NodeId, v: f64) -> f64 {
        let v = self.sanitize_range(range, v);
        let (min, max, _) = self.range_params(range);
        self.set_attr(
            range,
            "value",
            &if v == 0.0 { "0".into() } else { v.to_string() },
        );
        let frac = if max > min {
            (v - min) / (max - min)
        } else {
            0.0
        };
        self.set_style(range, "--cy-frac", &format!("{frac}"));
        v
    }

    pub fn range_value(&self, range: NodeId) -> f64 {
        let (min, max, _) = self.range_params(range);
        self.attr(range, "value")
            .and_then(|v| v.trim().parse().ok())
            .unwrap_or((min + max) / 2.0)
    }

    pub fn set_disabled(&mut self, id: NodeId, disabled: bool) {
        if disabled {
            self.set_attr(id, "disabled", "");
        } else {
            self.remove_attr(id, "disabled");
        }
    }

    /// `el.nextElementSibling`.
    pub fn next_element(&self, id: NodeId) -> Option<NodeId> {
        let parent = self.parent(id)?;
        let siblings = self.children(parent);
        let at = siblings.iter().position(|&s| s == id)?;
        siblings.get(at + 1).copied()
    }

    /// `el.outerHTML = html`.
    pub fn replace_outer(&mut self, id: NodeId, html: &str) {
        self.insert_after(id, html);
        self.remove(id);
    }

    pub fn focus(&mut self, id: NodeId) {
        self.doc.set_focus_to(id);
    }

    pub fn blur(&mut self) {
        self.doc.clear_focus();
    }

    pub fn focused(&self) -> Option<NodeId> {
        self.doc.get_focussed_node_id()
    }

    /// Whether `id` is `root` or inside it.
    pub fn contains(&self, root: NodeId, id: NodeId) -> bool {
        let mut n = Some(id);
        while let Some(x) = n {
            if x == root {
                return true;
            }
            n = self.parent(x);
        }
        false
    }

    /// Scroll metrics of a box: (scrollTop, scrollHeight, clientHeight).
    pub fn scroll_metrics(&self, id: NodeId) -> Option<(f64, f64, f64)> {
        let n = self.doc.get_node(id)?;
        Some((
            n.scroll_offset().y,
            n.scroll_height() as f64,
            n.client_height() as f64,
        ))
    }

    /// `el.scrollTop = y`.
    pub fn scroll_to(&mut self, id: NodeId, y: f64) {
        let x = self.doc.get_node(id).map_or(0.0, |n| n.scroll_offset().x);
        self.doc
            .scroll_to(id, x, y, blitz_dom::ScrollBehavior::Instant);
    }

    /// `document.elementFromPoint` (laid out as of the last flush).
    pub fn hit(&self, x: f64, y: f64) -> Option<NodeId> {
        self.doc.element_from_point(x as f32, y as f32)
    }

    /// `scrollTop += by` (or `scrollLeft`); whether it moved.
    pub fn scroll_by(&mut self, id: NodeId, by: f64, horizontal: bool) -> bool {
        let at = |dom: &Dom| {
            dom.doc
                .get_node(id)
                .map(|n| (n.scroll_offset().x, n.scroll_offset().y))
        };
        let before = at(self);
        let (x, y) = if horizontal { (by, 0.0) } else { (0.0, by) };
        self.doc
            .scroll_by(id, x, y, blitz_dom::ScrollBehavior::Instant);
        at(self) != before
    }

    /// `el.scrollIntoView({block:'nearest'})`: every scrollable box around it.
    pub fn reveal(&mut self, id: NodeId) {
        self.reveal_with_margin(id, 0.0);
    }

    pub fn reveal_with_margin(&mut self, id: NodeId, margin: f64) {
        self.flush();
        let mut node = self.parent(id);
        while let Some(pane) = node {
            node = self.parent(pane);
            if !matches!(
                self.doc.resolved_style_value(pane, "overflow-y").as_str(),
                "auto" | "scroll"
            ) {
                continue;
            }
            let (Some(el), Some(p), Some((top, height, client))) =
                (self.rect(id), self.rect(pane), self.scroll_metrics(pane))
            else {
                continue;
            };
            let inset = margin.min(((client - el.height) / 2.0).max(0.0));
            let (above, below) = (el.y - p.y - inset, el.y + el.height - p.y - client + inset);
            // As the browser: the smaller move that shows the near edge.
            let by = if above < 0.0 && below < 0.0 {
                above.max(below)
            } else if above > 0.0 && below > 0.0 {
                above.min(below)
            } else {
                0.0
            };
            if by.abs() >= 0.5 {
                self.scroll_to(pane, (top + by).clamp(0.0, (height - client).max(0.0)));
                self.flush();
            }
        }
    }

    /// `parent.insertBefore(node, before)`; at the end without `before`.
    pub fn move_before(&mut self, parent: NodeId, node: NodeId, before: Option<NodeId>) {
        if !self.alive(parent) || !self.alive(node) || before == Some(node) {
            return;
        }
        let before = before.filter(|&b| self.parent(b).is_some());
        let mut m = self.doc.mutate();
        if m.node_has_parent(node) {
            m.remove_node(node);
        }
        match before {
            Some(b) => m.insert_nodes_before(b, &[node]),
            None => m.append_children(parent, &[node]),
        }
    }

    /// `el.previousElementSibling`.
    pub fn prev_element(&self, id: NodeId) -> Option<NodeId> {
        let siblings = self.children(self.parent(id)?);
        let at = siblings.iter().position(|&s| s == id)?;
        at.checked_sub(1).map(|i| siblings[i])
    }

    pub fn has_class(&self, id: NodeId, class: &str) -> bool {
        self.attr_ref(id, "class")
            .is_some_and(|c| c.split_ascii_whitespace().any(|x| x == class))
    }

    /// `classList.toggle(class, on)`.
    pub fn toggle_class(&mut self, id: NodeId, class: &str, on: bool) {
        if !self.alive(id) {
            return;
        }
        let current = self.attr_ref(id, "class").unwrap_or_default();
        if current.split_ascii_whitespace().any(|x| x == class) == on {
            return;
        }
        let mut joined =
            String::with_capacity(current.len() + if on { class.len() + 1 } else { 0 });
        for token in current
            .split_ascii_whitespace()
            .filter(|&x| x != class)
            .chain(on.then_some(class))
        {
            if !joined.is_empty() {
                joined.push(' ');
            }
            joined.push_str(token);
        }
        self.doc.mutate().set_attribute(id, qual("class"), &joined);
    }

    pub fn add_class(&mut self, id: NodeId, class: &str) {
        self.toggle_class(id, class, true);
    }

    pub fn remove_class(&mut self, id: NodeId, class: &str) {
        self.toggle_class(id, class, false);
    }

    pub fn set_style(&mut self, id: NodeId, name: &str, value: &str) {
        if self.doc.get_node(id).is_some_and(|n| n.is_element()) {
            self.doc.mutate().set_style_property(id, name, value);
        }
    }

    pub fn remove_style(&mut self, id: NodeId, name: &str) {
        if self.doc.get_node(id).is_some_and(|n| n.is_element()) {
            self.doc.mutate().remove_style_property(id, name);
        }
    }

    pub fn text(&self, id: NodeId) -> String {
        self.doc
            .get_node(id)
            .map(|n| n.text_content())
            .unwrap_or_default()
    }

    pub fn set_text(&mut self, id: NodeId, text: &str) {
        let Some(node) = self.doc.get_node(id) else {
            return;
        };
        // Updating a plain label need not tear down and rebuild its subtree.
        if let &[child] = &node.children[..]
            && let Some(old) = self.doc.get_node(child).and_then(|n| n.text_data())
        {
            if old.content != text {
                self.doc.mutate().set_node_text(child, text);
            }
            return;
        }
        let mut m = self.doc.mutate();
        m.remove_and_drop_all_children(id);
        let t = m.create_text_node(text);
        m.append_children(id, &[t]);
    }

    /// `el.innerHTML = html`.
    pub fn set_html(&mut self, id: NodeId, html: &str) {
        if !self.alive(id) {
            return;
        }
        self.doc.mutate().set_inner_html(id, html);
        shim::apply(self.doc, id);
    }

    /// Parse `html` into detached nodes.
    fn fragment(&mut self, html: &str) -> Vec<NodeId> {
        let mut m = self.doc.mutate();
        let holder = m.create_element(
            QualName::new(None, ns!(html), LocalName::from("div")),
            vec![],
        );
        m.set_inner_html(holder, html);
        drop(m);
        shim::apply(self.doc, holder);
        let mut m = self.doc.mutate();
        let children = m.child_ids(holder).to_vec();
        for &c in &children {
            m.remove_node(c);
        }
        m.remove_and_drop_node(holder);
        children
    }

    /// `el.insertAdjacentHTML('afterend', html)`.
    pub fn insert_after(&mut self, anchor: NodeId, html: &str) {
        if self.parent(anchor).is_none() {
            return;
        }
        let nodes = self.fragment(html);
        self.doc.mutate().after_node(anchor, &nodes);
    }

    /// `parent.append(...)` of markup.
    pub fn append_html(&mut self, parent: NodeId, html: &str) {
        if !self.alive(parent) {
            return;
        }
        let nodes = self.fragment(html);
        self.doc.mutate().append_children(parent, &nodes);
    }

    /// Move an existing node after `anchor` (`anchor.after(node)`).
    pub fn move_after(&mut self, anchor: NodeId, node: NodeId) {
        if anchor == node || !self.alive(node) || self.parent(anchor).is_none() {
            return;
        }
        let mut m = self.doc.mutate();
        if m.node_has_parent(node) {
            m.remove_node(node);
        }
        m.after_node(anchor, &[node]);
    }

    /// Append an existing node to `parent` (`parent.append(node)`).
    pub fn move_into(&mut self, parent: NodeId, node: NodeId) {
        if !self.alive(parent) || !self.alive(node) {
            return;
        }
        let mut m = self.doc.mutate();
        if m.node_has_parent(node) {
            m.remove_node(node);
        }
        m.append_children(parent, &[node]);
    }

    /// `node.remove()`: detach, keeping the node for later reuse.
    pub fn detach(&mut self, node: NodeId) {
        if !self.alive(node) {
            return;
        }
        let mut m = self.doc.mutate();
        if m.node_has_parent(node) {
            m.remove_node(node);
        }
    }

    pub fn remove(&mut self, node: NodeId) {
        if self.alive(node) {
            self.doc.mutate().remove_and_drop_node(node);
        }
    }

    pub fn parent(&self, id: NodeId) -> Option<NodeId> {
        self.doc.get_node(id)?.parent
    }

    pub fn children(&self, id: NodeId) -> Vec<NodeId> {
        self.doc
            .get_node(id)
            .map(|n| {
                n.children
                    .iter()
                    .copied()
                    .filter(|&c| self.doc.get_node(c).is_some_and(|c| c.is_element()))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Show a picture (straight RGBA) in a `<canvas>`.
    pub fn set_picture(
        &mut self,
        id: NodeId,
        width: u32,
        height: u32,
        rgba: impl Into<std::sync::Arc<Vec<u8>>>,
    ) {
        let rgba: std::sync::Arc<Vec<u8>> = rgba.into();
        let image = blitz_dom::node::RasterImageData::new(width, height, rgba);
        self.doc.set_canvas_picture(id, image);
    }

    /// Remove the previous image while a replacement for this canvas is pending.
    pub fn clear_picture(&mut self, id: NodeId) {
        self.doc.clear_canvas_picture(id);
    }

    /// Restyle and relayout now, at the current frame time (what reading
    /// `offsetWidth` forces in a browser).
    pub fn flush(&mut self) {
        self.doc.resolve_at_frame_time();
    }

    /// Restart a class-driven animation.
    pub fn ping(&mut self, id: NodeId, class: &str) {
        self.remove_class(id, class);
        self.flush();
        self.add_class(id, class);
    }

    /// `getBoundingClientRect()`: the border box with the CSS transforms of
    /// the element and its ancestors applied (blitz's own rect has none),
    /// mapped the way hit testing maps points. Coordinates are in CSS pixels.
    pub fn rect(&self, id: NodeId) -> Option<blitz_dom::BoundingRect> {
        client_rect(self.doc, id)
    }

    /// Clip to the viewport and each ancestor's scrollport, in hit-test coordinates.
    pub fn clipped_rect(
        &self,
        id: NodeId,
        viewport: (f64, f64),
    ) -> Option<blitz_dom::BoundingRect> {
        let r = self.rect(id)?;
        let (mut left, mut top) = (r.x.max(0.0), r.y.max(0.0));
        let (mut right, mut bottom) = (
            (r.x + r.width).min(viewport.0),
            (r.y + r.height).min(viewport.1),
        );
        let mut parent = self.parent(id);
        while let Some(pane) = parent {
            if right <= left || bottom <= top {
                return None;
            }
            parent = self.parent(pane);
            let node = self.doc.get_node(pane)?;
            if !node.is_element() {
                continue;
            }
            let clips = |axis| {
                matches!(
                    self.doc.resolved_style_value(pane, axis).as_str(),
                    "auto" | "scroll" | "hidden" | "clip"
                )
            };
            let (clip_x, clip_y) = (clips("overflow-x"), clips("overflow-y"));
            if !clip_x && !clip_y {
                continue;
            }
            let p = self.rect(pane)?;
            let layout = node.final_layout();
            if clip_x {
                let scale = p.width / f64::from(layout.size.width.max(1.0));
                let x = p.x + scale * f64::from(layout.border.left);
                left = left.max(x);
                right = right.min(x + scale * node.client_width() as f64);
            }
            if clip_y {
                let scale = p.height / f64::from(layout.size.height.max(1.0));
                let y = p.y + scale * f64::from(layout.border.top);
                top = top.max(y);
                bottom = bottom.min(y + scale * node.client_height() as f64);
            }
        }
        (right > left && bottom > top).then_some(blitz_dom::BoundingRect {
            x: left,
            y: top,
            width: right - left,
            height: bottom - top,
        })
    }

    /// `offsetWidth`, `offsetHeight`: the border box without transforms.
    pub fn layout_size(&self, id: NodeId) -> (f64, f64) {
        self.doc
            .get_node(id)
            .map(|n| n.final_layout().size)
            .map(|s| (s.width as f64, s.height as f64))
            .unwrap_or_default()
    }
}

/// The border box without transforms. Blitz takes the element's own scroll
/// offset off too, which moves only what is inside it.
fn border_box(doc: &BaseDocument, id: NodeId) -> Option<blitz_dom::BoundingRect> {
    let mut b = doc.get_client_bounding_rect(id)?;
    let s = doc.get_node(id)?.scroll_offset();
    (b.x, b.y) = (b.x + s.x, b.y + s.y);
    Some(b)
}

/// [Dom::rect] on a document.
pub fn client_rect(doc: &BaseDocument, id: NodeId) -> Option<blitz_dom::BoundingRect> {
    {
        let base = border_box(doc, id)?;
        let (x0, y0, x1, y1) = (base.x, base.y, base.x + base.width, base.y + base.height);
        let mut pts = [(x0, y0), (x1, y0), (x0, y1), (x1, y1)];
        let mut n = Some(id);
        while let Some(e) = n {
            let node = doc.get_node(e)?;
            if let Some(t) = node.transform().as_deref()
                && let Some(o) = border_box(doc, e)
            {
                let [a, b, c, d, tx, ty] = t.as_coeffs();
                for p in &mut pts {
                    let (qx, qy) = (p.0 - o.x, p.1 - o.y);
                    *p = (o.x + a * qx + c * qy + tx, o.y + b * qx + d * qy + ty);
                }
            }
            n = node.parent;
        }
        let min_x = pts.iter().map(|p| p.0).fold(f64::INFINITY, f64::min);
        let min_y = pts.iter().map(|p| p.1).fold(f64::INFINITY, f64::min);
        let max_x = pts.iter().map(|p| p.0).fold(f64::NEG_INFINITY, f64::max);
        let max_y = pts.iter().map(|p| p.1).fold(f64::NEG_INFINITY, f64::max);
        Some(blitz_dom::BoundingRect {
            x: min_x,
            y: min_y,
            width: max_x - min_x,
            height: max_y - min_y,
        })
    }
}
