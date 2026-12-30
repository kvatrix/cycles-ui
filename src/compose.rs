//! Rasterization of a painted document, including `backdrop-filter`.
//!
//! The document is painted into a recorded scene first. Every layer with a
//! backdrop filter gets its backdrop the way Chromium computes it: everything
//! painted before the layer is rasterized, the part under the layer's border
//! box is blurred with mirrored edges, and the result replaces the backdrop
//! inside the layer's clip before the layer itself is painted.

use std::sync::Arc;

use anyrender::recording::{
    BoxShadowCommand, ClipCommand, FillCommand, LayerCommand, RenderCommand,
};
use anyrender::{
    AntiAliasing, BoxShadowGeometry, Filter, ImageRenderer, NonUniformRoundedRect, Paint,
    PaintScene, Scene,
};
use anyrender_vello_cpu::VelloCpuImageRenderer;
use image_filters_types::FilterEffect;
use kurbo::{Affine, BezPath, PathEl, Rect, Shape};
use peniko::{
    BlendMode, Blob, Compose, Fill, ImageAlphaType, ImageBrush, ImageData, ImageFormat, Mix,
};

/// A region whose backdrop is blurred (device pixels). The host uses these to
/// blur the host frame under the UI.
#[derive(Clone, Debug, PartialEq)]
pub struct Backdrop {
    pub bounds: Rect,
    /// Corner radius of the region.
    pub radius: f64,
    pub sigma: f32,
    /// Opacity of the element and everything around it.
    pub alpha: f32,
}
/// Draw `commands` (a balanced sequence) into a fresh `width` x `height`
/// buffer whose top left is device point (x, y).
fn raster_at<'a>(
    commands: impl Iterator<Item = &'a RenderCommand>,
    width: u32,
    height: u32,
    x: f64,
    y: f64,
) -> Vec<u8> {
    let mut renderer = VelloCpuImageRenderer::new(width, height);
    let mut buf = Vec::with_capacity((width * height * 4) as usize);
    paint_area(
        &mut renderer,
        commands,
        Rect::new(x, y, x + width as f64, y + height as f64),
        &mut buf,
    );
    buf
}

fn paint_area<'a>(
    renderer: &mut VelloCpuImageRenderer,
    commands: impl Iterator<Item = &'a RenderCommand>,
    bounds: Rect,
    buf: &mut Vec<u8>,
) {
    let by = Affine::translate((-bounds.x0, -bounds.y0));
    let area = Rect::new(0.0, 0.0, bounds.width(), bounds.height());
    let one = |painter: &mut _, c: &RenderCommand| match cut(c, by, area) {
        Some(c) => draw(painter, &RenderCommand::Fill(c), by),
        None => draw(painter, c, by),
    };
    buf.clear();
    renderer.render_to_vec(|painter| commands.for_each(|c| one(painter, c)), buf);
}

/// A picture fill with only the part of the picture `area` shows: the renderer
/// converts every picture it is given whole, for every area anew.
fn cut(cmd: &RenderCommand, by: Affine, area: Rect) -> Option<FillCommand> {
    let RenderCommand::Fill(fill) = cmd else {
        return None;
    };
    let Paint::Image(brush) = &fill.brush else {
        return None;
    };
    let (w, h) = (brush.image.width as f64, brush.image.height as f64);
    let padded = [brush.sampler.x_extend, brush.sampler.y_extend] == [peniko::Extend::Pad; 2];
    if !padded || w * h < 4096.0 || brush.image.data.data().len() != (w * h) as usize * 4 {
        return None;
    }
    let placed = by * fill.transform * fill.brush_transform.unwrap_or_default();
    let [a, b, c, d, _, _] = placed.as_coeffs();
    if b != 0.0 || c != 0.0 || a <= 0.0 || d <= 0.0 {
        return None;
    }
    // What the filters read beyond a pixel stays in.
    let seen = placed.inverse().transform_rect_bbox(
        area.intersect((by * fill.transform).transform_rect_bbox(fill.shape.bounding_box())),
    );
    let grown = |v: f64, by: f64, n: f64| (v + by).clamp(0.0, n);
    let (x0, y0) = (
        grown(seen.x0.floor(), -3.0, w - 1.0),
        grown(seen.y0.floor(), -3.0, h - 1.0),
    );
    let (x1, y1) = (
        grown(seen.x1.ceil(), 3.0, w).max(x0 + 1.0),
        grown(seen.y1.ceil(), 3.0, h).max(y0 + 1.0),
    );
    if (x1 - x0) * (y1 - y0) > w * h * 0.7 {
        return None;
    }
    let src = brush.image.data.data();
    let row = (x1 - x0) as usize * 4;
    let mut part = Vec::with_capacity(row * (y1 - y0) as usize);
    for y in y0 as usize..y1 as usize {
        part.extend_from_slice(&src[(y * w as usize + x0 as usize) * 4..][..row]);
    }
    let image = ImageData {
        data: Blob::new(Arc::new(part)),
        format: brush.image.format,
        alpha_type: brush.image.alpha_type,
        width: (x1 - x0) as u32,
        height: (y1 - y0) as u32,
    };
    Some(FillCommand {
        fill: fill.fill,
        transform: fill.transform,
        brush: Paint::Image(ImageBrush {
            image,
            sampler: brush.sampler,
        }),
        brush_transform: Some(
            fill.brush_transform.unwrap_or_default() * Affine::translate((x0, y0)),
        ),
        shape: fill.shape.clone(),
        anti_aliasing: fill.anti_aliasing,
    })
}

/// A whole scene, premultiplied, without the caches and the text engine.
pub fn raster(scene: &Scene, width: u32, height: u32) -> Vec<u8> {
    raster_at(scene.commands.iter(), width, height, 0.0, 0.0)
}

/// `Scene::replay` for one command by reference.
fn draw<S: PaintScene>(painter: &mut S, cmd: &RenderCommand, by: Affine) {
    match cmd {
        RenderCommand::PushLayer(c) => painter.push_layer(
            c.fill,
            c.blend,
            c.alpha,
            by * c.transform,
            &c.clip,
            c.filter.clone(),
            c.backdrop_filter.clone(),
        ),
        RenderCommand::PushClipLayer(c) => {
            painter.push_clip_layer(c.fill, by * c.transform, &c.clip)
        }
        RenderCommand::PushMaskLayer(c) => {
            painter.push_mask_layer(c.fill, c.mode, by * c.transform, &c.clip)
        }
        RenderCommand::PopLayer => painter.pop_layer(),
        RenderCommand::Stroke(c) => painter.stroke(
            &c.style,
            by * c.transform,
            c.brush.as_ref(),
            c.brush_transform,
            &c.shape,
            c.anti_aliasing,
        ),
        RenderCommand::Fill(c) => painter.fill(
            c.fill,
            by * c.transform,
            c.brush.as_ref(),
            c.brush_transform,
            &c.shape,
            c.anti_aliasing,
        ),
        RenderCommand::GlyphRun(c) => painter.draw_glyphs(
            &c.font_data,
            c.font_size,
            c.pixel_snap,
            &c.normalized_coords,
            c.embolden,
            &c.style,
            c.brush.as_ref(),
            c.brush_alpha,
            by * c.transform,
            c.glyph_transform,
            c.glyphs.iter().copied(),
            c.anti_aliasing,
        ),
        RenderCommand::BoxShadow(c) => painter.draw_box_shadow(
            by * c.transform,
            &c.box_shape,
            c.offset,
            c.spread,
            c.std_dev,
            c.color,
            c.kind,
        ),
    }
}

// ---- content hashes: what a region shows, without drawing it ----

const MIX: u64 = 0x9E37_79B9_7F4A_7C15;

#[derive(Clone, Copy, PartialEq, Eq)]
struct Hash64(u64);

impl Hash64 {
    fn new(tag: u64) -> Self {
        Hash64(tag.wrapping_mul(MIX))
    }
    fn u(&mut self, v: u64) {
        self.0 = (self.0.rotate_left(23) ^ v).wrapping_mul(MIX);
        self.0 ^= self.0 >> 29;
    }
    fn f(&mut self, v: f64) {
        self.u(v.to_bits());
    }
    fn affine(&mut self, a: &Affine) {
        a.as_coeffs().into_iter().for_each(|v| self.f(v));
    }
    fn stroke(&mut self, s: &kurbo::Stroke) {
        self.f(s.width);
        self.u(s.join as u64 | (s.start_cap as u64) << 8 | (s.end_cap as u64) << 16);
        self.f(s.miter_limit);
        self.f(s.dash_offset);
        self.u(s.dash_pattern.len() as u64);
        for &dash in &s.dash_pattern {
            self.f(dash);
        }
    }
    fn path(&mut self, p: &BezPath) {
        let pt = |h: &mut Self, p: &kurbo::Point| {
            h.f(p.x);
            h.f(p.y);
        };
        for el in p.elements() {
            match el {
                PathEl::MoveTo(a) => {
                    self.u(1);
                    pt(self, a);
                }
                PathEl::LineTo(a) => {
                    self.u(2);
                    pt(self, a);
                }
                PathEl::QuadTo(a, b) => {
                    self.u(3);
                    pt(self, a);
                    pt(self, b);
                }
                PathEl::CurveTo(a, b, c) => {
                    self.u(4);
                    pt(self, a);
                    pt(self, b);
                    pt(self, c);
                }
                PathEl::ClosePath => self.u(5),
            }
        }
    }
    /// Anything rarely met: its debug text.
    fn debug(&mut self, v: &impl std::fmt::Debug) {
        use std::fmt::Write;
        let _ = write!(self, "{v:?}");
    }
    fn brush(&mut self, b: &Paint) {
        match b {
            Paint::Solid(c) => {
                self.u(1);
                c.components
                    .into_iter()
                    .for_each(|v| self.u(v.to_bits() as u64));
            }
            Paint::Image(i) => {
                self.u(2);
                self.u(i.image.data.id());
                self.u((i.image.width as u64) << 32 | i.image.height as u64);
                self.u(i.image.format as u64 | (i.image.alpha_type as u64) << 8);
                let s = i.sampler;
                self.u(s.x_extend as u64
                    | (s.y_extend as u64) << 8
                    | (s.quality as u64) << 16
                    | (s.alpha.to_bits() as u64) << 32);
            }
            Paint::Gradient(g) => {
                self.u(3);
                let (tag, at) = match &g.kind {
                    peniko::GradientKind::Linear(p) => {
                        (1, [p.start.x, p.start.y, p.end.x, p.end.y, 0.0, 0.0])
                    }
                    peniko::GradientKind::Radial(p) => (
                        2,
                        [
                            p.start_center.x,
                            p.start_center.y,
                            p.end_center.x,
                            p.end_center.y,
                            p.start_radius as f64,
                            p.end_radius as f64,
                        ],
                    ),
                    peniko::GradientKind::Sweep(p) => (
                        3,
                        [
                            p.center.x,
                            p.center.y,
                            p.start_angle as f64,
                            p.end_angle as f64,
                            0.0,
                            0.0,
                        ],
                    ),
                };
                self.u(tag);
                at.into_iter().for_each(|v| self.f(v));
                self.u(g.extend as u64);
                self.u(g.interpolation_cs as u64 | (g.hue_direction as u64) << 16);
                self.u(g.interpolation_alpha_space as u64);
                for s in g.stops.iter() {
                    let [a, b, c, d] = s.color.components.map(|v| v.to_bits() as u64);
                    self.u((s.offset.to_bits() as u64) << 32 | a);
                    self.u(b << 32 | c);
                    self.u(d << 32 | s.color.cs as u64);
                }
            }
            other => self.debug(other),
        }
    }
}

impl std::fmt::Write for Hash64 {
    fn write_str(&mut self, s: &str) -> std::fmt::Result {
        for chunk in s.as_bytes().chunks(8) {
            let mut b = [0u8; 8];
            b[..chunk.len()].copy_from_slice(chunk);
            self.u(u64::from_le_bytes(b));
        }
        Ok(())
    }
}

fn hash_command(cmd: &RenderCommand) -> u64 {
    let mut h;
    let brush_at = |h: &mut Hash64, t: &Option<Affine>| match t {
        Some(t) => h.affine(t),
        None => h.u(0),
    };
    match cmd {
        RenderCommand::PushLayer(c) => {
            h = Hash64::new(11);
            h.u(c.fill as u64);
            h.u(c.blend.mix as u64 | (c.blend.compose as u64) << 16);
            h.u(c.alpha.to_bits() as u64);
            h.affine(&c.transform);
            h.path(&c.clip);
            for filter in [&c.filter, &c.backdrop_filter] {
                h.u(filter.is_some() as u64);
                if filter.is_some() {
                    h.debug(filter);
                }
            }
        }
        RenderCommand::PushClipLayer(c) => {
            h = Hash64::new(12);
            h.u(c.fill as u64);
            h.affine(&c.transform);
            h.path(&c.clip);
        }
        RenderCommand::PushMaskLayer(c) => {
            h = Hash64::new(13);
            h.u(c.fill as u64 | (c.mode as u64) << 8);
            h.affine(&c.transform);
            h.path(&c.clip);
        }
        RenderCommand::PopLayer => h = Hash64::new(14),
        RenderCommand::Stroke(c) => {
            h = Hash64::new(15);
            h.stroke(&c.style);
            h.u(c.anti_aliasing as u64);
            h.affine(&c.transform);
            h.brush(&c.brush);
            brush_at(&mut h, &c.brush_transform);
            h.path(&c.shape);
        }
        RenderCommand::Fill(c) => {
            h = Hash64::new(16);
            h.u(c.fill as u64 | (c.anti_aliasing as u64) << 8);
            h.affine(&c.transform);
            h.brush(&c.brush);
            brush_at(&mut h, &c.brush_transform);
            h.path(&c.shape);
        }
        RenderCommand::GlyphRun(c) => {
            h = Hash64::new(17);
            h.u(c.font_data.data.id());
            h.u(c.font_data.index as u64);
            h.u(c.font_size.to_bits() as u64);
            h.u(c.pixel_snap as u64 | (c.anti_aliasing as u64) << 8);
            h.u(c.normalized_coords.len() as u64);
            for &coord in &c.normalized_coords {
                h.u(coord as u16 as u64);
            }
            h.f(c.embolden.x);
            h.f(c.embolden.y);
            match &c.style {
                peniko::Style::Fill(fill) => h.u(*fill as u64),
                peniko::Style::Stroke(stroke) => {
                    h.u(2);
                    h.stroke(stroke);
                }
            }
            h.u(c.glyph_transform.is_some() as u64);
            if let Some(t) = &c.glyph_transform {
                h.affine(t);
            }
            h.brush(&c.brush);
            h.u(c.brush_alpha.to_bits() as u64);
            h.affine(&c.transform);
            for g in &c.glyphs {
                h.u((g.id as u64) << 32 | g.x.to_bits() as u64);
                h.u(g.y.to_bits() as u64);
            }
        }
        RenderCommand::BoxShadow(c) => {
            h = Hash64::new(18);
            h.affine(&c.transform);
            h.u(c.kind as u64);
            let b = c.box_shape.rect;
            for v in [
                b.x0, b.y0, b.x1, b.y1, c.offset.x, c.offset.y, c.spread, c.std_dev,
            ] {
                h.f(v);
            }
            let r = c.box_shape.radii;
            for corner in [r.top_left, r.top_right, r.bottom_right, r.bottom_left] {
                h.f(corner.x);
                h.f(corner.y);
            }
            c.color
                .components
                .into_iter()
                .for_each(|v| h.u(v.to_bits() as u64));
        }
    }
    h.0
}

/// A command's content hash and the device box it can touch.
#[derive(Clone, Copy)]
struct Mark {
    hash: u64,
    bounds: Rect,
}

/// A command list with marks, built in order: bounds are clipped by the
/// layers open at each command, so a layer that misses a region takes its
/// whole content with it.
#[derive(Clone, Default)]
struct Marked {
    commands: Vec<RenderCommand>,
    marks: Vec<Mark>,
    open: Vec<Rect>,
    /// Opacity of each open layer.
    alphas: Vec<f32>,
    /// Bounds of commands that can leave non-transparent pixels. Kept apart
    /// from the tile hashes: moving a band origin changes subpixel rounding.
    ink: Option<Rect>,
}

impl Marked {
    fn new(surface: Rect) -> Self {
        Marked {
            open: vec![surface],
            ..Default::default()
        }
    }

    fn push(&mut self, cmd: RenderCommand) {
        let clip = *self.open.last().unwrap();
        let within = |r: Rect| {
            let r = r.intersect(clip);
            if r.width() <= 0.0 || r.height() <= 0.0 {
                Rect::ZERO
            } else {
                r
            }
        };
        let shape = |t: &Affine, p: &BezPath, grow: f64| {
            if p.elements().is_empty() {
                Rect::ZERO
            } else {
                within(t.transform_rect_bbox(p.bounding_box()).inflate(grow, grow))
            }
        };
        let bounds = match &cmd {
            RenderCommand::PushLayer(c) => shape(&c.transform, &c.clip, 1.0),
            RenderCommand::PushClipLayer(c) => shape(&c.transform, &c.clip, 1.0),
            RenderCommand::PushMaskLayer(_)
            | RenderCommand::GlyphRun(_)
            | RenderCommand::BoxShadow(_) => clip,
            RenderCommand::PopLayer => clip,
            RenderCommand::Stroke(c) => {
                let scale = c.transform.determinant().abs().sqrt().max(1.0);
                shape(
                    &c.transform,
                    &c.shape,
                    c.style.width * scale * c.style.miter_limit.max(1.0) + 1.0,
                )
            }
            RenderCommand::Fill(c) => shape(&c.transform, &c.shape, 1.0),
        };
        let ink = match &cmd {
            RenderCommand::BoxShadow(c) if c.std_dev == 0.0 => {
                // The backend clips an inset to the box. An outer shadow is a
                // fill of the spread box translated by its offset. A changing
                // window rim should not invalidate the entire desktop.
                let area = if c.kind == anyrender::BoxShadowKind::Inset {
                    c.box_shape.rect
                } else {
                    c.box_shape.spread(c.spread).rect + c.offset
                };
                within(c.transform.transform_rect_bbox(area).inflate(1.0, 1.0))
            }
            RenderCommand::Fill(c) if matches!(&c.brush, Paint::Solid(s) if s.components[3] == 0.) => {
                Rect::ZERO
            }
            RenderCommand::PushLayer(_)
            | RenderCommand::PushClipLayer(_)
            | RenderCommand::PushMaskLayer(_)
            | RenderCommand::PopLayer => Rect::ZERO,
            RenderCommand::Stroke(c) => {
                // The tile estimate uses a uniform scale. Be conservative for
                // skew and nonuniform transforms when bounding the full frame.
                let [a, b, x, d, _, _] = c.transform.as_coeffs();
                if a == d && b == -x { bounds } else { clip }
            }
            _ => bounds,
        };
        if ink.width() > 0. && ink.height() > 0. {
            self.ink = Some(self.ink.map_or(ink, |r| r.union(ink)));
        }
        if is_push(&cmd) {
            self.open.push(bounds);
            self.alphas.push(if let RenderCommand::PushLayer(c) = &cmd {
                c.alpha
            } else {
                1.0
            });
        } else if matches!(cmd, RenderCommand::PopLayer) && self.open.len() > 1 {
            self.open.pop();
            self.alphas.pop();
        }
        self.marks.push(Mark {
            hash: hash_command(&cmd),
            bounds,
        });
        self.commands.push(cmd);
    }

    /// The commands that can touch `area`.
    fn touching(&self, area: Rect) -> impl Iterator<Item = (&RenderCommand, &Mark)> {
        self.commands
            .iter()
            .zip(&self.marks)
            .filter(move |(_, m)| touches(m.bounds, area))
    }

    /// Opacity of the open layers together.
    fn alpha(&self) -> f32 {
        self.alphas.iter().product()
    }

    /// Whether anything was drawn in `area` (layers alone draw nothing).
    fn draws_in(&self, area: Rect) -> bool {
        self.touching(area)
            .any(|(c, _)| !is_push(c) && !matches!(c, RenderCommand::PopLayer))
    }

    fn hash_of(&self, area: Rect) -> Hash64 {
        let mut h = Hash64::new(21);
        self.touching(area).for_each(|(_, m)| h.u(m.hash));
        h
    }

    /// What `area` shows so far; open layers are closed.
    fn raster_into(
        &self,
        area: Rect,
        previous: &mut Option<VelloCpuImageRenderer>,
        mut pixels: Vec<u8>,
    ) -> Vec<u8> {
        let w = area.width() as u32;
        let h = area.height() as u32;
        // Take ownership until successful completion: don't reuse a painter
        // with an unbalanced layer stack if a worker unwinds mid-command.
        let mut renderer = if let Some(mut r) = previous.take() {
            r.resize(w, h);
            r
        } else {
            VelloCpuImageRenderer::with_image_cache_config(
                w,
                h,
                anyrender_vello_cpu::ImageCacheConfig {
                    max_bytes: 2 * 1024 * 1024,
                    max_age: 8,
                    ..Default::default()
                },
            )
        };
        // All completed layers have matching push/pop bounds. Only currently
        // open clips intersecting this region need a synthetic closing command.
        let depth = self
            .open
            .iter()
            .skip(1)
            .filter(|&&b| touches(b, area))
            .count();
        let closing = std::iter::repeat_n(&RenderCommand::PopLayer, depth);
        paint_area(
            &mut renderer,
            self.touching(area).map(|(c, _)| c).chain(closing),
            area,
            &mut pixels,
        );
        if w as u64 * h as u64 <= 512 * 1024 {
            *previous = Some(renderer);
        }
        pixels
    }
}

/// The corner radius of a layer's (rounded) box: where its path meets the top edge.
fn corner_radius(layer: &LayerCommand) -> f64 {
    let path = layer.transform * layer.clip.clone();
    let b = path.bounding_box();
    let start = path
        .elements()
        .iter()
        .filter_map(|el| el.end_point())
        .filter(|p| (p.y - b.y0).abs() < 0.01)
        .map(|p| p.x - b.x0)
        .fold(f64::INFINITY, f64::min);
    if start.is_finite() {
        start.min(b.width() / 2.0).min(b.height() / 2.0)
    } else {
        0.0
    }
}

fn touches(a: Rect, b: Rect) -> bool {
    a.x0 < b.x1 && b.x0 < a.x1 && a.y0 < b.y1 && b.y0 < a.y1
}

// ---- raster threads ----

type Job = (
    Arc<Marked>,
    Rect,
    Vec<u8>,
    std::sync::mpsc::Sender<(Rect, Vec<u8>)>,
);

/// A few threads that live as long as the compositor: a full redraw is split
/// into bands.
pub(crate) const RASTER: &str = "cycles-ui raster";

struct Pool {
    spare: Vec<Vec<u8>>,
    // A single dirty band is cheaper to paint locally. Reuse its bounded
    // image cache just as the band workers do.
    local: Option<VelloCpuImageRenderer>,
    jobs: Option<std::sync::mpsc::Sender<Job>>,
    threads: Vec<std::thread::JoinHandle<()>>,
}

impl Pool {
    fn new() -> Self {
        let (jobs, queue) = std::sync::mpsc::channel::<Job>();
        let queue = Arc::new(std::sync::Mutex::new(queue));
        let cores = std::thread::available_parallelism().map_or(2, |n| n.get());
        let threads = (0..(cores / 2).clamp(1, 6))
            .filter_map(|_| {
                let queue = queue.clone();
                std::thread::Builder::new()
                    .name(RASTER.into())
                    .spawn(move || {
                        let mut renderer = None;
                        loop {
                            let job = queue.lock().ok().and_then(|q| q.recv().ok());
                            let Some((scene, area, buffer, done)) = job else {
                                break;
                            };
                            // A panic costs this area, not the thread: the others
                            // would wait for it (`live` keeps its text).
                            let drawn =
                                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                                    scene.raster_into(area, &mut renderer, buffer)
                                }));
                            let pixels = drawn.unwrap_or_else(|_| {
                                vec![0; (area.width() * area.height()) as usize * 4]
                            });
                            drop(scene);
                            let _ = done.send((area, pixels));
                        }
                    })
                    .ok()
            })
            .collect();
        Pool {
            spare: Vec::new(),
            local: None,
            jobs: Some(jobs),
            threads,
        }
    }

    fn recycle(&mut self, buf: Vec<u8>) {
        if self.spare.len() < 8 && buf.capacity() <= 1024 * 1024 {
            self.spare.push(buf);
        }
    }

    fn raster(
        &mut self,
        scene: &Arc<Marked>,
        areas: impl ExactSizeIterator<Item = Rect>,
    ) -> Vec<(Rect, Vec<u8>)> {
        if areas.len() < 2 || self.threads.is_empty() {
            return areas
                .map(|a| {
                    (
                        a,
                        scene.raster_into(a, &mut self.local, self.spare.pop().unwrap_or_default()),
                    )
                })
                .collect();
        }
        let (done, results) = std::sync::mpsc::channel();
        let count = areas.len();
        for area in areas {
            let _ = self.jobs.as_ref().unwrap().send((
                scene.clone(),
                area,
                self.spare.pop().unwrap_or_default(),
                done.clone(),
            ));
        }
        drop(done);
        results.iter().take(count).collect()
    }

    /// One area, however large, as one picture.
    fn whole(&mut self, scene: &Arc<Marked>, area: Rect) -> Vec<u8> {
        const ROWS: f64 = 128.0;
        if area.width() * area.height() < 65536.0 {
            return scene.raster_into(area, &mut self.local, Vec::new());
        }
        let bands = (0..(area.height() / ROWS).ceil() as usize).map(|i| {
            let top = area.y0 + i as f64 * ROWS;
            Rect::new(area.x0, top, area.x1, (top + ROWS).min(area.y1))
        });
        let row = area.width() as usize * 4;
        let mut out = vec![0; row * area.height() as usize];
        for (band, pixels) in self.raster(scene, bands) {
            let at = (band.y0 - area.y0) as usize * row;
            out[at..at + pixels.len()].copy_from_slice(&pixels);
            self.recycle(pixels);
        }
        out
    }
}

impl Drop for Pool {
    fn drop(&mut self) {
        self.jobs = None;
        for t in self.threads.drain(..) {
            let _ = t.join();
        }
    }
}
fn image_data(rgba: Vec<u8>, w: usize, h: usize) -> ImageData {
    ImageData {
        data: Blob::new(Arc::new(rgba)),
        format: ImageFormat::Rgba8,
        alpha_type: ImageAlphaType::AlphaPremultiplied,
        width: w as u32,
        height: h as u32,
    }
}

/// `image` drawn over `area` (whole device pixels).
fn image_fill(image: ImageData, area: Rect) -> RenderCommand {
    RenderCommand::Fill(FillCommand {
        fill: Fill::NonZero,
        transform: Affine::IDENTITY,
        brush: Paint::Image(ImageBrush::new(image)),
        brush_transform: Some(Affine::translate((area.x0, area.y0))),
        shape: area.to_path(0.1),
        anti_aliasing: AntiAliasing::default(),
    })
}
fn is_push(c: &RenderCommand) -> bool {
    matches!(
        c,
        RenderCommand::PushLayer(_)
            | RenderCommand::PushClipLayer(_)
            | RenderCommand::PushMaskLayer(_)
    )
}

/// Index of the closing PopLayer in the commands following a push.
fn matching_pop(commands: &[RenderCommand]) -> Option<usize> {
    let mut depth = 1;
    for (i, c) in commands.iter().enumerate() {
        if is_push(c) {
            depth += 1;
        } else if matches!(c, RenderCommand::PopLayer) {
            depth -= 1;
            if depth == 0 {
                return Some(i);
            }
        }
    }
    None
}

/// Layer filters (`filter:`) in software, as Chromium applies them: the
/// layer's content is rasterized alone, the effects run on it in sRGB, and the
/// result is drawn in the layer's place. Inner filtered layers go first.
fn expand_filters(
    commands: &mut Vec<RenderCommand>,
    out: &mut Vec<RenderCommand>,
    width: u32,
    height: u32,
    cache: &mut Cache,
) {
    let filtered =
        |cmd: &RenderCommand| matches!(cmd, RenderCommand::PushLayer(l) if l.filter.is_some());
    if !commands.iter().any(filtered) {
        return;
    }
    // Alternate the recording and preparation buffers. A single CSS filter
    // would otherwise allocate a third full-size list on every draw.
    debug_assert!(out.is_empty());
    out.reserve(commands.len());
    let mut input = commands.drain(..);
    while let Some(cmd) = input.next() {
        let Some(close) = filtered(&cmd)
            .then(|| matching_pop(input.as_slice()))
            .flatten()
        else {
            out.push(cmd);
            continue;
        };
        let RenderCommand::PushLayer(mut layer) = cmd else {
            unreachable!()
        };
        let filter = layer.filter.take().unwrap();
        let mut content = input.by_ref().take(close).collect();
        expand_filters(&mut content, &mut Vec::new(), width, height, cache);
        input.next(); // The matching pop; the flattened layer gets its own.

        // The filter region in device space, clamped to the surface.
        let region = filter
            .nodes()
            .iter()
            .map(|n| n.region)
            .reduce(|a, b| a.union(b))
            .unwrap_or_else(|| layer.clip.bounding_box());
        // Blurs and drop shadows reach beyond the region; the layer clip bounds them.
        let grow = filter.expansion_rect();
        let region = Rect::new(
            region.x0 + grow.x0,
            region.y0 + grow.y0,
            region.x1 + grow.x1,
            region.y1 + grow.y1,
        )
        .intersect(layer.clip.bounding_box());
        let device = layer.transform.transform_rect_bbox(region);
        let area = Rect::new(
            device.x0.floor().max(0.0),
            device.y0.floor().max(0.0),
            device.x1.ceil().min(width as f64),
            device.y1.ceil().min(height as f64),
        );
        let [a, b, _, _, _, _] = layer.transform.as_coeffs();
        out.push(RenderCommand::PushLayer(layer));
        if area.width() >= 1.0 && area.height() >= 1.0 {
            let (w, h) = (area.width() as usize, area.height() as usize);
            let scale = (a * a + b * b).sqrt();
            let mut key = Hash64::new(31);
            [area.x0, area.y0, area.x1, area.y1, scale]
                .into_iter()
                .for_each(|v| key.f(v));
            key.debug(&filter);
            content.iter().for_each(|c| key.u(hash_command(c)));
            let image = cache.image(key.0, || {
                let mut rgba = raster_at(content.iter(), w as u32, h as u32, area.x0, area.y0);
                for node in filter.nodes() {
                    apply_effect(&node.effect, &mut rgba, w, h, scale);
                }
                image_data(rgba, w, h)
            });
            out.push(image_fill(image, area));
        }
        out.push(RenderCommand::PopLayer);
    }
    drop(input);
    std::mem::swap(commands, out);
}

/// Run one filter effect on premultiplied RGBA in place (sRGB values).
fn apply_effect<I>(effect: &FilterEffect<I>, rgba: &mut [u8], w: usize, h: usize, scale: f64) {
    match effect {
        FilterEffect::ColorMatrix(m) => {
            let m = &m.0;
            for px in rgba.chunks_exact_mut(4) {
                let a = px[3] as f32 / 255.0;
                if a == 0.0 && m[19] == 0.0 {
                    continue;
                }
                let un = |c: u8| if a > 0.0 { c as f32 / 255.0 / a } else { 0.0 };
                let (r, g, b) = (un(px[0]), un(px[1]), un(px[2]));
                let row = |k: usize| {
                    (m[k] * r + m[k + 1] * g + m[k + 2] * b + m[k + 3] * a + m[k + 4])
                        .clamp(0.0, 1.0)
                };
                let (nr, ng, nb, na) = (row(0), row(5), row(10), row(15));
                px[0] = (nr * na * 255.0).round() as u8;
                px[1] = (ng * na * 255.0).round() as u8;
                px[2] = (nb * na * 255.0).round() as u8;
                px[3] = (na * 255.0).round() as u8;
            }
        }
        FilterEffect::GaussianBlur(b) => {
            let sigma = b.std_deviation_x.max(b.std_deviation_y) * scale as f32;
            let blurred = gaussian_zero(rgba, w, h, sigma);
            rgba.copy_from_slice(&blurred);
        }
        FilterEffect::DropShadow(s) => {
            let sigma = s.std_deviation_x.max(s.std_deviation_y) * scale as f32;
            let (dx, dy) = (
                (s.dx as f64 * scale).round() as isize,
                (s.dy as f64 * scale).round() as isize,
            );
            let mut alpha = vec![0f32; w * h];
            for y in 0..h as isize {
                for x in 0..w as isize {
                    let (sx, sy) = (x - dx, y - dy);
                    if sx >= 0 && sy >= 0 && (sx as usize) < w && (sy as usize) < h {
                        alpha[y as usize * w + x as usize] =
                            rgba[(sy as usize * w + sx as usize) * 4 + 3] as f32 / 255.0;
                    }
                }
            }
            let alpha = blur_owned(alpha, w, h, sigma);
            let c = s.color.premultiply().to_rgba8();
            for (i, k) in alpha.iter().enumerate() {
                let px = &mut rgba[i * 4..i * 4 + 4];
                let src_a = px[3] as f32 / 255.0;
                for (ch, shadow) in [c.r, c.g, c.b, c.a].into_iter().enumerate() {
                    let under = shadow as f32 * k.clamp(0.0, 1.0);
                    px[ch] = (px[ch] as f32 + under * (1.0 - src_a)).round().min(255.0) as u8;
                }
            }
        }
        _ => {}
    }
}

/// Gaussian blur of premultiplied RGBA, transparent beyond the edges.
fn gaussian_zero(src: &[u8], w: usize, h: usize, sigma: f32) -> Vec<u8> {
    let mut out = src.to_vec();
    for c in 0..4 {
        let channel: Vec<f32> = src.chunks_exact(4).map(|p| p[c] as f32).collect();
        let blurred = blur_owned(channel, w, h, sigma);
        for (i, v) in blurred.iter().enumerate() {
            out[i * 4 + c] = rounded_channel(*v);
        }
    }
    out
}

fn blur_sigma(filter: &Filter) -> Option<f32> {
    filter.nodes().iter().find_map(|node| match &node.effect {
        FilterEffect::GaussianBlur(b) => Some(b.std_deviation_x.max(b.std_deviation_y)),
        _ => None,
    })
}

/// Coverage of a rounded rect with elliptical corners at device point (x, y).
fn rrect_inside(r: &NonUniformRoundedRect, x: f64, y: f64) -> bool {
    let b = r.rect;
    if x < b.x0 || x > b.x1 || y < b.y0 || y > b.y1 {
        return false;
    }
    let corner = |cx: f64, cy: f64, rad: kurbo::Vec2| {
        if rad.x <= 0.0 || rad.y <= 0.0 {
            return true;
        }
        let (dx, dy) = ((x - cx) / rad.x, (y - cy) / rad.y);
        dx * dx + dy * dy <= 1.0
    };
    let rr = &r.radii;
    if x < b.x0 + rr.top_left.x && y < b.y0 + rr.top_left.y {
        return corner(b.x0 + rr.top_left.x, b.y0 + rr.top_left.y, rr.top_left);
    }
    if x > b.x1 - rr.top_right.x && y < b.y0 + rr.top_right.y {
        return corner(b.x1 - rr.top_right.x, b.y0 + rr.top_right.y, rr.top_right);
    }
    if x > b.x1 - rr.bottom_right.x && y > b.y1 - rr.bottom_right.y {
        return corner(
            b.x1 - rr.bottom_right.x,
            b.y1 - rr.bottom_right.y,
            rr.bottom_right,
        );
    }
    if x < b.x0 + rr.bottom_left.x && y > b.y1 - rr.bottom_left.y {
        return corner(
            b.x0 + rr.bottom_left.x,
            b.y1 - rr.bottom_left.y,
            rr.bottom_left,
        );
    }
    true
}

fn scaled(r: &NonUniformRoundedRect, s: f64, t: kurbo::Vec2) -> NonUniformRoundedRect {
    let mut out = *r;
    out.rect = Rect::new(
        r.rect.x0 * s + t.x,
        r.rect.y0 * s + t.y,
        r.rect.x1 * s + t.x,
        r.rect.y1 * s + t.y,
    );
    for v in [
        &mut out.radii.top_left,
        &mut out.radii.top_right,
        &mut out.radii.bottom_right,
        &mut out.radii.bottom_left,
    ] {
        *v = *v * s;
    }
    out
}

/// Side of a redraw tile, device pixels.
const TILE: usize = 64;

/// State kept between frames: images by content, the last frame and what its
/// tiles showed.
#[derive(Default)]
pub struct Cache {
    /// Recycle the two command buffers without retaining any scene resources.
    scratch: Marked,
    prepared: Vec<RenderCommand>,
    /// Shadows, filtered layers and blurred backdrops.
    images: std::collections::HashMap<u64, CachedImage>,
    /// A window fade changes the colour but keeps its shadow's geometry.
    shadow: Option<ShadowMask>,
    /// Text runs as drawn (None: left to the vector rasterizer).
    runs: std::collections::HashMap<u64, (Option<RenderCommand>, u64)>,
    frame: u64,
    /// DirectWrite glyphs; created on first use (None inside when unavailable
    /// or turned off with `CYCLES_UI_TEXT=off`).
    text: Option<Option<crate::text::Text>>,
    tiles: Vec<Hash64>,
    next_tiles: Vec<Hash64>,
    size: (u32, u32),
    ink: Rect,
    /// The last frame, premultiplied RGBA.
    pixels: Vec<u8>,
    pool: Option<Pool>,
    /// A changing picture may use the split only if it stayed in the same box.
    marks: Vec<Mark>,
    /// What the rest of the last such frame was, and its two halves.
    still: u64,
    split: Option<Split>,
}

struct CachedImage {
    image: ImageData,
    used: u64,
    steady: bool,
}

impl CachedImage {
    fn transient(&self) -> bool {
        !self.steady && self.image.data.len() >= 256 * 1024
    }
}

/// Everything under and everything over a picture that changes every frame
/// (the live model): such a frame is put together from the three instead of
/// being drawn again.
struct Split {
    key: u64,
    below: Vec<u8>,
    above: Vec<u8>,
}

/// `over`, premultiplied, on top of `dst`.
fn blend(dst: &mut [u8], over: &[u8]) {
    for (d, s) in dst
        .as_chunks_mut::<4>()
        .0
        .iter_mut()
        .zip(over.as_chunks::<4>().0)
    {
        let k = 255 - s[3] as u32;
        for c in 0..4 {
            // Over 255, rounded.
            let v = d[c] as u32 * k + 128;
            d[c] = (s[c] as u32 + ((v + (v >> 8)) >> 8)).min(255) as u8;
        }
    }
}

impl Cache {
    /// Start a frame; drops images unused for a while.
    fn next_frame(&mut self) {
        self.frame += 1;
        let frame = self.frame;
        // A window fade can produce a new multi-megabyte shadow and backdrop
        // at every step. Keep the last frame for incremental painting, but do
        // not leave thirty transient copies resident while the menu sleeps.
        // Stable images (including the fully open window) survive a transition.
        self.images.retain(|_, item| {
            let age = frame - item.used;
            age <= 1 || (age <= 30 && !item.transient())
        });
        self.runs.retain(|_, (_, used)| frame - *used <= 30);
    }

    fn image(&mut self, key: u64, make: impl FnOnce() -> ImageData) -> ImageData {
        let entry = self.images.entry(key).or_insert_with(|| CachedImage {
            image: make(),
            used: self.frame,
            steady: false,
        });
        entry.steady |= entry.used != self.frame;
        entry.used = self.frame;
        entry.image.clone()
    }

    /// The last frame, premultiplied RGBA.
    pub fn pixels(&self) -> &[u8] {
        &self.pixels
    }

    pub(crate) fn ink(&self) -> [u32; 4] {
        let b = self.ink;
        [b.x0.floor(), b.y0.floor(), b.x1.ceil(), b.y1.ceil()].map(|v| v as u32)
    }

    /// Live swaps this allocation with the previous picture, then restores
    /// the changed regions before the next incremental raster.
    pub(crate) fn pixel_storage(&mut self) -> &mut Vec<u8> {
        &mut self.pixels
    }
}
/// The blur is constant along each straight edge. Only shade a box large
/// enough for the four corners, including the complete blur kernel.
#[allow(clippy::too_many_arguments)]
fn compact_shadow(
    shape: &NonUniformRoundedRect,
    area: Rect,
    w: usize,
    h: usize,
    sigma: f64,
    inset: bool,
    color: peniko::color::PremulRgba8,
    cache: &mut Cache,
) -> ImageData {
    let rr = &shape.radii;
    let b = shape.rect;
    let radius = [rr.top_left, rr.top_right, rr.bottom_right, rr.bottom_left]
        .iter()
        .fold((0f64, 0f64), |m, v| (m.0.max(v.x), m.1.max(v.y)));
    let least = |radius: f64, before: f64, after: f64| {
        (2.0 * (before.max(after).max(0.0) + radius + 3.0 * sigma + 4.0)).ceil() as usize + 2
    };
    let cw = least(radius.0, b.x0 - area.x0, area.x1 - b.x1).min(w);
    let ch = least(radius.1, b.y0 - area.y0, area.y1 - b.y1).min(h);
    if (cw, ch) == (w, h) {
        let key = shadow_key(shape, area, w, h, sigma, inset, color);
        return cache.image(key, || shadow_image(shape, area, w, h, sigma, inset, color));
    }
    let (dx, dy) = (w - cw, h - ch);
    let mut small = *shape;
    small.rect = Rect::new(
        b.x0 - area.x0,
        b.y0 - area.y0,
        b.x1 - area.x0 - dx as f64,
        b.y1 - area.y0 - dy as f64,
    );
    let small_area = Rect::new(0.0, 0.0, cw as f64, ch as f64);
    let key = shadow_key(&small, small_area, cw, ch, sigma, inset, color);
    if cache.images.contains_key(&key) || !(65536..=262144).contains(&(cw * ch)) {
        cache.image(key, || {
            shadow_image(&small, small_area, cw, ch, sigma, inset, color)
        })
    } else {
        // Keep only one large, stretched shadow's mask (at most 1 MiB).
        // Compare geometry exactly, including its fractional pixel position.
        if cache
            .shadow
            .as_ref()
            .is_none_or(|m| m.shape != small || m.size != (cw, ch) || m.sigma != sigma)
        {
            let coverage = shadow_coverage(&small, small_area, cw, ch, sigma);
            cache.shadow = Some(ShadowMask {
                shape: small,
                size: (cw, ch),
                sigma,
                coverage,
            });
        }
        let image = tint_shadow(
            &cache.shadow.as_ref().unwrap().coverage,
            cw,
            ch,
            inset,
            color,
        );
        cache.image(key, || image)
    }
}

fn stretch(image: &ImageData, w: usize, h: usize) -> ImageData {
    let (cw, ch) = (image.width as usize, image.height as usize);
    let (dx, dy) = (w - cw, h - ch);
    let (src, mx, my) = (image.data.data(), cw / 2, ch / 2);
    let mut rgba = vec![0u8; w * h * 4];
    for (y, out) in rgba.chunks_exact_mut(w * 4).enumerate() {
        let sy = if y <= my {
            y
        } else {
            my.max(y.saturating_sub(dy))
        };
        let row = &src[sy * cw * 4..][..cw * 4];
        let (left, rest) = out.split_at_mut(mx * 4);
        let (middle, right) = rest.split_at_mut(dx * 4);
        left.copy_from_slice(&row[..mx * 4]);
        middle
            .as_chunks_mut::<4>()
            .0
            .fill(row[mx * 4..][..4].try_into().unwrap());
        right.copy_from_slice(&row[mx * 4..]);
    }
    image_data(rgba, w, h)
}

/// Keep large shadows and backdrops small even during a resize. Each quadrant
/// includes the centre texel. The Pad sampler repeats it to the joins, just
/// like `stretch`, with no scaling or fractional seams between rectangles.
fn quadrants(
    image: &ImageData,
    area: Rect,
    cache: &mut Cache,
    emit: &mut dyn FnMut(RenderCommand),
) {
    let (cw, ch) = (image.width as usize, image.height as usize);
    let halves = |src: usize, dst: usize| {
        if src == dst {
            return [(0, src, 0, dst, 0), (0, 0, 0, 0, 0)];
        }
        let mid = src / 2;
        [
            (0, mid + 1, 0, dst / 2, 0),
            (mid, src, dst / 2, dst, mid + dst - src),
        ]
    };
    let src = image.data.data();
    for (j, (t, b, y0, y1, y)) in halves(ch, area.height() as usize).into_iter().enumerate() {
        if t == b {
            continue;
        }
        for (i, (l, r, x0, x1, x)) in halves(cw, area.width() as usize).into_iter().enumerate() {
            if l == r {
                continue;
            }
            let mut key = Hash64::new(42);
            key.u(image.data.id());
            key.u((j * 2 + i) as u64);
            key.u(((r - l) as u64) << 32 | (b - t) as u64);
            let tile = cache.image(key.0, || {
                let mut pixels = Vec::with_capacity((r - l) * (b - t) * 4);
                for row in t..b {
                    pixels.extend_from_slice(&src[(row * cw + l) * 4..(row * cw + r) * 4]);
                }
                image_data(pixels, r - l, b - t)
            });
            let bounds = Rect::new(
                area.x0 + x0 as f64,
                area.y0 + y0 as f64,
                area.x0 + x1 as f64,
                area.y0 + y1 as f64,
            );
            emit(RenderCommand::Fill(FillCommand {
                fill: Fill::NonZero,
                transform: Affine::IDENTITY,
                brush: Paint::Image(ImageBrush::new(tile)),
                brush_transform: Some(Affine::translate((area.x0 + x as f64, area.y0 + y as f64))),
                shape: bounds.to_path(0.1),
                anti_aliasing: AntiAliasing::default(),
            }));
        }
    }
}

/// The image depends on the shape relative to the area, not on where it is.
fn shadow_key(
    shape: &NonUniformRoundedRect,
    area: Rect,
    w: usize,
    h: usize,
    sigma: f64,
    inset: bool,
    color: peniko::color::PremulRgba8,
) -> u64 {
    let q = |v: f64| (v * 64.0).round() as i64 as u64;
    let mut key = Hash64::new(41);
    for v in [
        w as u64,
        h as u64,
        inset as u64,
        q(sigma),
        u32::from_le_bytes([color.r, color.g, color.b, color.a]) as u64,
    ] {
        key.u(v);
    }
    let r = shape.rect;
    for v in [
        r.x0 - area.x0,
        r.y0 - area.y0,
        r.x1 - area.x0,
        r.y1 - area.y0,
    ] {
        key.u(q(v));
    }
    let rr = &shape.radii;
    for v in [rr.top_left, rr.top_right, rr.bottom_right, rr.bottom_left] {
        key.u(q(v.x));
        key.u(q(v.y));
    }
    key.0
}

struct ShadowMask {
    shape: NonUniformRoundedRect,
    size: (usize, usize),
    sigma: f64,
    coverage: Vec<f32>,
}

/// Rounded and clamped to a byte. Just below 0.5, adding 0.5 can itself
/// round to 1.0; keep that case separate from the saturating cast.
#[inline]
fn rounded_channel(v: f32) -> u8 {
    if v < 0.5 { 0 } else { (v + 0.5) as u8 }
}

fn shadow_image(
    shape: &NonUniformRoundedRect,
    area: Rect,
    w: usize,
    h: usize,
    sigma: f64,
    inset: bool,
    color: peniko::color::PremulRgba8,
) -> ImageData {
    tint_shadow(
        &shadow_coverage(shape, area, w, h, sigma),
        w,
        h,
        inset,
        color,
    )
}

fn shadow_coverage(
    shape: &NonUniformRoundedRect,
    area: Rect,
    w: usize,
    h: usize,
    sigma: f64,
) -> Vec<f32> {
    let b = shape.rect;
    let rr = &shape.radii;
    let rx = rr
        .top_left
        .x
        .max(rr.top_right.x)
        .max(rr.bottom_right.x)
        .max(rr.bottom_left.x);
    let ry = rr
        .top_left
        .y
        .max(rr.top_right.y)
        .max(rr.bottom_right.y)
        .max(rr.bottom_left.y);
    let mut mask = vec![0f32; w * h];
    for y in 0..h {
        let (py0, py1) = (area.y0 + y as f64, area.y0 + y as f64 + 1.0);
        for x in 0..w {
            let (px0, px1) = (area.x0 + x as f64, area.x0 + x as f64 + 1.0);
            if px1 <= b.x0 || px0 >= b.x1 || py1 <= b.y0 || py0 >= b.y1 {
                continue;
            }
            let inside_x = px0 >= b.x0 && px1 <= b.x1;
            let inside_y = py0 >= b.y0 && py1 <= b.y1;
            let clear_of_corners = (inside_x && py0 >= b.y0 + ry && py1 <= b.y1 - ry)
                || (inside_y && px0 >= b.x0 + rx && px1 <= b.x1 - rx);
            if clear_of_corners {
                mask[y * w + x] = 1.0;
                continue;
            }
            // Edge or corner pixel: 4x4 supersampling.
            let mut n = 0;
            for sy in 0..4 {
                for sx in 0..4 {
                    let sxp = px0 + (sx as f64 + 0.5) / 4.0;
                    let syp = py0 + (sy as f64 + 0.5) / 4.0;
                    n += rrect_inside(shape, sxp, syp) as u32;
                }
            }
            mask[y * w + x] = n as f32 / 16.0;
        }
    }
    blur_owned(mask, w, h, sigma as f32)
}

fn tint_shadow(
    blurred: &[f32],
    w: usize,
    h: usize,
    inset: bool,
    color: peniko::color::PremulRgba8,
) -> ImageData {
    let mut rgba = vec![0u8; w * h * 4];
    let channels = [color.r, color.g, color.b, color.a].map(f32::from);
    for (pixel, m) in rgba.as_chunks_mut::<4>().0.iter_mut().zip(blurred) {
        let k = if inset { 1.0 - m } else { *m }.clamp(0.0, 1.0);
        *pixel = channels.map(|v| rounded_channel(v * k));
    }
    image_data(rgba, w, h)
}

/// A blurred box shadow drawn the way Skia draws it (a gaussian blur of the
/// shadow shape's coverage mask), as fill commands. None when the transform
/// isn't an axis-aligned uniform scale (then the backend draws it).
fn shadow_commands(
    cmd: &BoxShadowCommand,
    cache: &mut Cache,
    out: &mut Vec<RenderCommand>,
) -> Option<()> {
    let [a, b, c, d, e, f] = cmd.transform.as_coeffs();
    if b != 0.0 || c != 0.0 || a <= 0.0 || (a - d).abs() > 1e-9 || cmd.std_dev <= 0.0 {
        return None;
    }
    let s = a;
    let geometry = BoxShadowGeometry::new(
        &cmd.box_shape,
        cmd.offset,
        cmd.spread,
        cmd.std_dev,
        cmd.kind,
    );
    let shape = scaled(&geometry.shadow, s, kurbo::Vec2::new(e, f));
    // Half the CSS blur radius, as the spec and Blink say (checked against Edge:
    // Skia's legacy 0.57735*r+0.5 is clearly worse on the stand).
    let sigma = geometry.std_dev * s;
    let inset = geometry.is_inset();
    let bounds = if inset {
        scaled(&geometry.box_shape, s, kurbo::Vec2::new(e, f)).rect
    } else {
        shape.rect.inflate(3.0 * sigma, 3.0 * sigma)
    };
    let pad = (3.0 * sigma).ceil() + 2.0;
    let area = Rect::new(
        (bounds.x0 - if inset { pad } else { 0.0 }).floor(),
        (bounds.y0 - if inset { pad } else { 0.0 }).floor(),
        (bounds.x1 + if inset { pad } else { 0.0 }).ceil(),
        (bounds.y1 + if inset { pad } else { 0.0 }).ceil(),
    );
    let (w, h) = (area.width() as usize, area.height() as usize);
    if w == 0 || h == 0 || w * h > 4_000_000 {
        return None;
    }
    let color = cmd.color.premultiply().to_rgba8();

    let key = shadow_key(&shape, area, w, h, sigma, inset, color);
    let clip = geometry.needs_clip();
    if clip {
        out.push(RenderCommand::PushClipLayer(ClipCommand {
            fill: Fill::NonZero,
            transform: cmd.transform,
            clip: geometry.area,
        }));
    }
    if cache.images.contains_key(&key) {
        out.push(image_fill(cache.image(key, || unreachable!()), area));
    } else {
        let image = compact_shadow(&shape, area, w, h, sigma, inset, color, cache);
        if (image.width as usize, image.height as usize) == (w, h) {
            out.push(image_fill(image, area));
        } else if w * h >= 65536 && image.data.len() <= w * h * 2 {
            quadrants(&image, area, cache, &mut |tile| out.push(tile));
        } else {
            out.push(image_fill(cache.image(key, || stretch(&image, w, h)), area));
        }
    }
    if clip {
        out.push(RenderCommand::PopLayer);
    }
    Some(())
}

/// Gaussian blur of a coverage mask, zero outside, three box blurs per axis.
fn blur_owned(mut buf: Vec<f32>, w: usize, h: usize, sigma: f32) -> Vec<f32> {
    let d =
        ((sigma as f64) * 3.0 * (2.0 * std::f64::consts::PI).sqrt() / 4.0 + 0.5).floor() as usize;
    if d <= 1 {
        return buf;
    }
    let boxes = box_sizes(d);
    let mut tmp = vec![0f32; w * h];
    for horizontal in [true, false] {
        for &(size, left) in &boxes {
            box_pass_1(&buf, &mut tmp, w, h, size, left, horizontal);
            std::mem::swap(&mut buf, &mut tmp);
        }
    }
    buf
}

fn box_sizes(d: usize) -> [(usize, isize); 3] {
    let r = (d / 2) as isize;
    if d % 2 == 1 {
        [(d, r), (d, r), (d, r)]
    } else {
        [(d, r), (d, r - 1), (d + 1, r)]
    }
}

/// One single-channel box blur pass with zeros beyond the edges.
fn box_pass_1(
    src: &[f32],
    dst: &mut [f32],
    w: usize,
    h: usize,
    size: usize,
    left: isize,
    horizontal: bool,
) {
    let inv = 1.0 / size as f32;
    if horizontal {
        for (src, dst) in src.chunks_exact(w).zip(dst.chunks_exact_mut(w)) {
            let at = |i: isize| src.get(i as usize).copied().unwrap_or(0.0);
            let mut sum: f32 = (0..size as isize).map(|k| at(k - left)).sum();
            for (i, out) in dst.iter_mut().enumerate() {
                *out = sum * inv;
                sum += at(i as isize + size as isize - left) - at(i as isize - left);
            }
        }
        return;
    }
    // Vertical: whole rows at a time, so it vectorizes and stays in cache.
    let zero = vec![0f32; w];
    let row = |i: isize| {
        if i < 0 || i >= h as isize {
            &zero[..]
        } else {
            &src[i as usize * w..][..w]
        }
    };
    let mut sum = vec![0f32; w];
    for k in 0..size as isize {
        sum.iter_mut().zip(row(k - left)).for_each(|(s, v)| *s += v);
    }
    for (i, out) in dst.chunks_exact_mut(w).enumerate() {
        let (add, sub) = (
            row(i as isize + size as isize - left),
            row(i as isize - left),
        );
        for (((out, sum), add), sub) in out.iter_mut().zip(&mut sum).zip(add).zip(sub) {
            *out = *sum * inv;
            *sum += add - sub;
        }
    }
}
/// What a frame changed, for uploading it.
#[derive(Clone, Debug, Default)]
pub struct Frame {
    /// Redrawn device rectangles (whole pixels); empty when nothing changed.
    pub dirty: Vec<Rect>,
    pub backdrops: Vec<Backdrop>,
}

/// Draw `scene` into `cache.pixels()`, redrawing only the tiles whose content
/// differs from the last frame.
pub fn rasterize(scene: &Scene, width: u32, height: u32, cache: &mut Cache) -> Frame {
    draw_recorded(width, height, cache, |recording| {
        recording.commands.extend_from_slice(&scene.commands)
    })
}

/// Surface owns the recording, so paths, gradients and glyph lists can move
/// through the compositor. Keep both outer allocations for normal menu pages.
pub(crate) fn draw_recorded(
    width: u32,
    height: u32,
    cache: &mut Cache,
    record: impl FnOnce(&mut Scene),
) -> Frame {
    const KEEP_COMMANDS: usize = 8192;
    let mut out = std::mem::take(&mut cache.scratch);
    let mut scene = Scene {
        commands: std::mem::take(&mut out.commands),
        ..Scene::default()
    };
    record(&mut scene);
    cache.next_frame();
    let timing = std::env::var_os("CYCLES_UI_TIMING").is_some();
    let started = std::time::Instant::now();
    let mut commands = std::mem::take(&mut cache.prepared);
    commands.reserve(scene.commands.len());
    for cmd in scene.commands.drain(..) {
        match &cmd {
            RenderCommand::BoxShadow(shadow) => {
                if shadow_commands(shadow, cache, &mut commands).is_none() {
                    commands.push(cmd);
                }
            }
            RenderCommand::GlyphRun(run) => {
                let text = cache.text.get_or_insert_with(|| {
                    (std::env::var("CYCLES_UI_TEXT").as_deref() != Ok("off"))
                        .then(crate::text::Text::new)
                        .flatten()
                });
                let drawn = cache
                    .runs
                    .entry(hash_command(&cmd))
                    .or_insert_with(|| (text.as_mut().and_then(|t| t.run(run)), 0));
                drawn.1 = cache.frame;
                commands.push(drawn.0.clone().unwrap_or(cmd));
            }
            _ => commands.push(cmd),
        }
    }
    let shadows_done = started.elapsed();
    expand_filters(&mut commands, &mut scene.commands, width, height, cache);
    let filters_done = started.elapsed();

    let surface = Rect::new(0.0, 0.0, width as f64, height as f64);
    out.commands = scene.commands;
    out.commands.reserve(commands.len());
    out.marks.reserve(commands.len());
    out.open.push(surface);
    let mut backdrops = Vec::new();
    for cmd in commands.drain(..) {
        let layer = match cmd {
            RenderCommand::PushLayer(layer) if layer.backdrop_filter.is_some() => layer,
            cmd => {
                out.push(cmd);
                continue;
            }
        };
        let sigma = layer
            .backdrop_filter
            .as_deref()
            .and_then(blur_sigma)
            .unwrap_or(0.0);
        let device = (layer.transform * layer.clip.clone()).bounding_box();
        let bounds = Rect::new(
            device.x0.floor(),
            device.y0.floor(),
            device.x1.ceil(),
            device.y1.ceil(),
        )
        .intersect(surface);
        if sigma > 0.0 && bounds.width() >= 1.0 && bounds.height() >= 1.0 {
            backdrops.push(Backdrop {
                bounds,
                radius: corner_radius(&layer),
                sigma,
                alpha: out.alpha() * layer.alpha,
            });
        }
        if sigma > 0.0 && bounds.width() >= 1.0 && bounds.height() >= 1.0 && out.draws_in(bounds) {
            // Everything drawn so far under the layer, blurred.
            let mut key = out.hash_of(bounds);
            [bounds.x0, bounds.y0, bounds.x1, bounds.y1, sigma as f64]
                .into_iter()
                .for_each(|v| key.f(v));
            let (w, h) = (bounds.width() as usize, bounds.height() as usize);
            let made = if !cache.images.contains_key(&key.0) {
                // On the raster threads, in bands; they let go of the scene
                // before they answer.
                let scene = Arc::new(std::mem::replace(&mut out, Marked::new(surface)));
                let pool = cache.pool.get_or_insert_with(Pool::new);
                let under = pool.whole(&scene, bounds);
                out = Arc::try_unwrap(scene).unwrap_or_else(|kept| (*kept).clone());
                Some(backdrop_image(blur_backdrop(under, w, h, sigma), w, h))
            } else {
                None
            };
            let image = cache.image(key.0, || made.unwrap());
            out.push(RenderCommand::PushLayer(LayerCommand {
                fill: layer.fill,
                blend: BlendMode::new(Mix::Normal, Compose::Copy),
                alpha: 1.0,
                transform: layer.transform,
                clip: layer.clip.clone(),
                filter: None,
                backdrop_filter: None,
            }));
            if (image.width as usize, image.height as usize) == (w, h) {
                out.push(image_fill(image, bounds));
            } else {
                quadrants(&image, bounds, cache, &mut |tile| out.push(tile));
            }
            out.push(RenderCommand::PopLayer);
        }
        let mut plain = layer;
        plain.backdrop_filter = None;
        let unchanged =
            plain.blend == BlendMode::default() && plain.alpha == 1.0 && plain.filter.is_none();
        out.push(if unchanged {
            RenderCommand::PushClipLayer(ClipCommand {
                fill: plain.fill,
                transform: plain.transform,
                clip: plain.clip,
            })
        } else {
            RenderCommand::PushLayer(plain)
        });
    }
    if commands.capacity() <= KEEP_COMMANDS {
        cache.prepared = commands;
    }
    let backdrops_done = started.elapsed();

    // Tiles whose content differs from the last frame.
    let (columns, rows) = (
        (width as usize).div_ceil(TILE),
        (height as usize).div_ceil(TILE),
    );
    let mut tiles = std::mem::take(&mut cache.next_tiles);
    tiles.clear();
    tiles.resize(columns * rows, Hash64::new(51));
    for m in &out.marks {
        if m.bounds.width() <= 0.0 || m.bounds.height() <= 0.0 {
            continue;
        }
        let tile = |v: f64, n: usize| ((v.max(0.0) / TILE as f64) as usize).min(n - 1);
        for y in tile(m.bounds.y0, rows)..=tile(m.bounds.y1, rows) {
            for x in tile(m.bounds.x0, columns)..=tile(m.bounds.x1, columns) {
                tiles[y * columns + x].u(m.hash);
            }
        }
    }
    let fresh = cache.size != (width, height);
    let lone = if fresh {
        None
    } else {
        lone_picture(&out, &cache.marks)
    };
    let picture = lone.and_then(|at| draw_picture(&out, at, surface, cache));
    let previous_ink = cache.ink;
    cache.ink = out.ink.unwrap_or(Rect::ZERO);
    if out.ink.is_none() && previous_ink != Rect::ZERO {
        // Live may sleep on this blank frame. The previous fade's last
        // one-off textures would otherwise survive until the next opening.
        cache.images.retain(|_, item| !item.transient());
        cache.split = None;
        cache.still = 0;
    }
    if fresh {
        cache.size = (width, height);
        cache.pixels = vec![0; (width * height * 4) as usize];
    }
    let dirty = if let Some(area) = picture {
        vec![area]
    } else {
        let changed = |x: usize, y: usize| {
            fresh || cache.tiles.get(y * columns + x) != Some(&tiles[y * columns + x])
        };
        dirty_areas(columns, rows, changed, surface)
    };
    cache.next_tiles = std::mem::replace(&mut cache.tiles, tiles);
    if picture.is_none() && !dirty.is_empty() {
        let drawing = Arc::new(out);
        let pool = cache.pool.get_or_insert_with(Pool::new);
        // Keep the original band grid and omit only whole empty bands. The
        // last frame may still contain pixels there, e.g. after a window drag.
        let mut visible = Vec::with_capacity(dirty.len());
        for &area in &dirty {
            if touches(cache.ink, area) {
                visible.push(area);
            } else if !fresh && touches(previous_ink, area) {
                let (x, w) = (area.x0 as usize, area.width() as usize * 4);
                for y in area.y0 as usize..area.y1 as usize {
                    cache.pixels[(y * width as usize + x) * 4..][..w].fill(0);
                }
            }
        }
        for (area, pixels) in pool.raster(&drawing, visible.into_iter()) {
            let (x, y, w) = (
                area.x0 as usize,
                area.y0 as usize,
                area.width() as usize * 4,
            );
            for (row, line) in pixels.chunks_exact(w).enumerate() {
                let at = ((y + row) * width as usize + x) * 4;
                cache.pixels[at..at + w].copy_from_slice(line);
            }
            pool.recycle(pixels);
        }
        // Workers release the scene before sending their result. If one still
        // has it, discard this reuse opportunity and start fresh next time.
        out = Arc::try_unwrap(drawing).unwrap_or_default();
    }
    std::mem::swap(&mut out.marks, &mut cache.marks);
    if out.commands.capacity() <= KEEP_COMMANDS && out.marks.capacity() <= KEEP_COMMANDS {
        out.commands.clear();
        out.marks.clear();
        out.open.clear();
        out.alphas.clear();
        out.ink = None;
        cache.scratch = out;
    }
    if timing && picture.is_some() {
        eprintln!("timing: a picture alone, {:?}", started.elapsed());
        return Frame { dirty, backdrops };
    }
    if timing {
        let end = started.elapsed();
        eprintln!(
            "timing: shadows+text {shadows_done:?}, filters {:?}, backdrops {:?}, tiles+raster {:?}, {} areas",
            filters_done - shadows_done,
            backdrops_done - filters_done,
            end - backdrops_done,
            dirty.len()
        );
    }
    Frame { dirty, backdrops }
}

/// The command that is all that differs from the last frame, if it draws a
/// picture.
fn lone_picture(scene: &Marked, before: &[Mark]) -> Option<usize> {
    if before.len() != scene.marks.len() {
        return None;
    }
    let mut changed = before
        .iter()
        .zip(&scene.marks)
        .enumerate()
        .filter(|(_, (a, b))| a.hash != b.hash)
        .map(|(i, _)| i);
    let at = changed.next()?;
    let picture =
        matches!(&scene.commands[at], RenderCommand::Fill(f) if matches!(f.brush, Paint::Image(_)));
    (picture && before[at].bounds == scene.marks[at].bounds && changed.next().is_none())
        .then_some(at)
}

/// Put the frame together around the picture `at` alone; None: draw it the
/// usual way (the halves are not worth making yet, or cannot be parted).
fn draw_picture(scene: &Marked, at: usize, surface: Rect, cache: &mut Cache) -> Option<Rect> {
    let b = scene.marks[at].bounds;
    let area = Rect::new(b.x0.floor(), b.y0.floor(), b.x1.ceil(), b.y1.ceil()).intersect(surface);
    if area.width() < 1.0 || area.height() < 1.0 {
        return None;
    }
    let near = |i: usize| touches(scene.marks[i].bounds, area);
    // "Over" may be taken apart anywhere, as long as every layer only clips.
    let plain = |c: &RenderCommand| match c {
        RenderCommand::PushLayer(l) => {
            l.blend == BlendMode::default() && l.alpha > 0.999 && l.filter.is_none()
        }
        RenderCommand::PushMaskLayer(_) => false,
        _ => true,
    };
    let mut open: Vec<usize> = Vec::new();
    let mut key = Hash64::new(61);
    [area.x0, area.y0, area.x1, area.y1]
        .into_iter()
        .for_each(|v| key.f(v));
    for (i, c) in scene.commands.iter().enumerate() {
        if i == at {
            if open.iter().any(|&i| !plain(&scene.commands[i])) {
                return None;
            }
            key.u(0);
            continue;
        }
        if !near(i) {
            continue;
        }
        key.u(scene.marks[i].hash);
        if i < at && is_push(c) {
            open.push(i);
        } else if i < at && matches!(c, RenderCommand::PopLayer) {
            open.pop();
        } else if i > at
            && matches!(c, RenderCommand::PushLayer(l) if l.blend != BlendMode::default())
        {
            return None;
        }
    }
    let key = key.0;
    let (w, h) = (area.width() as u32, area.height() as u32);
    if cache.split.as_ref().is_none_or(|s| s.key != key) {
        if std::mem::replace(&mut cache.still, key) != key {
            return None;
        }
        let below = scene.commands[..at]
            .iter()
            .enumerate()
            .filter(|(i, _)| near(*i))
            .map(|(_, c)| c);
        let closing = std::iter::repeat_n(&RenderCommand::PopLayer, open.len());
        let below = raster_at(below.chain(closing), w, h, area.x0, area.y0);
        let above = scene.commands[at + 1..]
            .iter()
            .enumerate()
            .filter(|(i, _)| near(at + 1 + i))
            .map(|(_, c)| c);
        let above = raster_at(
            open.iter().map(|&i| &scene.commands[i]).chain(above),
            w,
            h,
            area.x0,
            area.y0,
        );
        cache.split = Some(Split { key, below, above });
    }
    let layers = open
        .iter()
        .map(|&i| &scene.commands[i])
        .chain([&scene.commands[at]]);
    let closing = std::iter::repeat_n(&RenderCommand::PopLayer, open.len());
    let picture = raster_at(layers.chain(closing), w, h, area.x0, area.y0);
    let split = cache.split.as_ref()?;
    let (x, y, row, pitch) = (
        area.x0 as usize * 4,
        area.y0 as usize,
        w as usize * 4,
        surface.width() as usize * 4,
    );
    for i in 0..h as usize {
        let line = i * row..(i + 1) * row;
        let out = &mut cache.pixels[(y + i) * pitch + x..][..row];
        out.copy_from_slice(&split.below[line.clone()]);
        blend(out, &picture[line.clone()]);
        blend(out, &split.above[line]);
    }
    Some(area)
}

/// Changed tiles as few rectangles: runs along a row, joined down while equal,
/// tall ones cut into bands for the raster threads.
fn dirty_areas(
    columns: usize,
    rows: usize,
    changed: impl Fn(usize, usize) -> bool,
    surface: Rect,
) -> Vec<Rect> {
    const BAND: usize = 2;
    const WIDE: usize = 9;
    // (first column, end column, first row, end row)
    let mut open: Vec<(usize, usize, usize, usize)> = Vec::new();
    let mut areas = Vec::new();
    for y in 0..=rows {
        let mut runs = Vec::new();
        let mut x = 0;
        while y < rows && x < columns {
            if changed(x, y) {
                let start = x;
                while x < columns && changed(x, y) && x - start < WIDE {
                    x += 1;
                }
                runs.push((start, x));
            } else {
                x += 1;
            }
        }
        let mut next = Vec::new();
        for (a, b, top, bottom) in open {
            match runs.iter().position(|r| *r == (a, b)) {
                Some(i) if bottom - top < BAND => {
                    runs.remove(i);
                    next.push((a, b, top, y + 1));
                }
                _ => areas.push((a, b, top, bottom)),
            }
        }
        next.extend(runs.into_iter().map(|(a, b)| (a, b, y, y + 1)));
        open = next;
    }
    let edge = |v: usize| (v * TILE) as f64;
    areas
        .into_iter()
        .map(|(a, b, top, bottom)| {
            Rect::new(edge(a), edge(top), edge(b), edge(bottom)).intersect(surface)
        })
        .collect()
}
/// Gaussian blur of premultiplied RGBA with mirrored edges, as three box blurs
/// per axis (the SVG / Skia approximation).
pub fn gaussian_mirror(src: &[u8], w: usize, h: usize, sigma: f32) -> Vec<u8> {
    blur_backdrop(src.to_vec(), w, h, sigma)
}

fn all_zero(src: &[u8]) -> bool {
    let (blocks, tail) = src.as_chunks::<64>();
    blocks.iter().all(|b| b == &[0; 64]) && tail.iter().all(|&v| v == 0)
}

/// When the window sits directly over the host frame, only its rounded corners
/// can see its own shadow through the glass. Check the actual blurred bytes
/// before replacing the empty cross by one transparent row and column.
fn backdrop_image(pixels: Vec<u8>, w: usize, h: usize) -> ImageData {
    const SIDE: usize = 64;
    const SIZE: usize = SIDE * 2 + 1;
    let pitch = w * 4;
    let edge = SIDE * pitch;
    if w >= 2 * SIZE && h >= 2 * SIZE && all_zero(&pixels[edge..pixels.len() - edge]) {
        let rows = pixels[..edge]
            .chunks_exact(pitch)
            .chain(pixels[pixels.len() - edge..].chunks_exact(pitch));
        if rows
            .clone()
            .all(|row| all_zero(&row[SIDE * 4..pitch - SIDE * 4]))
        {
            let mut corners = vec![0; SIZE * SIZE * 4];
            for (y, row) in rows.enumerate() {
                let start = (y + usize::from(y >= SIDE)) * SIZE * 4;
                let dst = &mut corners[start..][..SIZE * 4];
                dst[..SIDE * 4].copy_from_slice(&row[..SIDE * 4]);
                dst[(SIDE + 1) * 4..].copy_from_slice(&row[pitch - SIDE * 4..]);
            }
            return image_data(corners, SIZE, SIZE);
        }
    }
    image_data(pixels, w, h)
}

/// Reuse the image of the layers behind the glass for the filtered result.
fn blur_backdrop(mut pixels: Vec<u8>, w: usize, h: usize, sigma: f32) -> Vec<u8> {
    // Nothing there, nothing to blur.
    if all_zero(&pixels) {
        return pixels;
    }
    let by = ((sigma / 4.0) as usize).min(4);
    if by >= 2 && w >= 8 * by && h >= 8 * by {
        smaller_blur(&mut pixels, w, h, sigma, by);
    } else {
        blur_mirrored(&mut pixels, w, h, sigma);
    }
    pixels
}

/// Average full blocks without edge tests. At the two short edges the
/// final pixel counts again, with the same integer rounding as a full block.
fn shrink<const N: usize>(src: &[u8], w: usize, small: &mut [u8]) {
    let count = (N * N) as u32;
    let avg = |sum: [u32; 4]| sum.map(|v| ((v + count / 2) / count) as u8);
    for (rows, out) in src
        .chunks(w * 4 * N)
        .zip(small.chunks_exact_mut(w.div_ceil(N) * 4))
    {
        // Most of the window's backdrop between the shadow edges is clear.
        if all_zero(rows) {
            continue;
        }
        let rows = rows.as_chunks::<4>().0;
        let lines: [_; N] = std::array::from_fn(|j| &rows[(j * w).min(rows.len() - w)..][..w]);
        let out = out.as_chunks_mut::<4>().0;
        for (x, pixel) in out[..w / N].iter_mut().enumerate() {
            let mut sum = [0; 4];
            for line in lines {
                for p in &line[x * N..][..N] {
                    for c in 0..4 {
                        sum[c] += p[c] as u32;
                    }
                }
            }
            *pixel = avg(sum);
        }
        if !w.is_multiple_of(N) {
            let mut sum = [0; 4];
            for line in lines {
                for dx in 0..N {
                    let p = line[(w / N * N + dx).min(w - 1)];
                    for c in 0..4 {
                        sum[c] += p[c] as u32;
                    }
                }
            }
            out[w / N] = avg(sum);
        }
    }
}

/// [`blur_mirrored`] at 1 / `by` of the size.
fn smaller_blur(pixels: &mut [u8], w: usize, h: usize, sigma: f32, by: usize) {
    let (sw, sh) = (w.div_ceil(by), h.div_ceil(by));
    let mut small = vec![0u8; sw * sh * 4];
    match by {
        2 => shrink::<2>(pixels, w, &mut small),
        3 => shrink::<3>(pixels, w, &mut small),
        4 => shrink::<4>(pixels, w, &mut small),
        _ => unreachable!(),
    }
    // Averaging and interpolating blur a little by themselves.
    let own = (by * by) as f32 / 4.0;
    blur_mirrored(
        &mut small,
        sw,
        sh,
        (sigma * sigma - own).max(1.0).sqrt() / by as f32,
    );
    // Which two small pixels a pixel lies between, and how far (of 256).
    let between = |v: usize, n: usize| {
        let at = ((v as f32 + 0.5) / by as f32 - 0.5).max(0.0);
        let first = (at as usize).min(n - 1);
        (
            first,
            (first + 1).min(n - 1),
            ((at - first as f32) * 256.0) as u32,
        )
    };
    let columns: Vec<_> = (0..w).map(|x| between(x, sw)).collect();
    let mut line = vec![[0u32; 4]; sw];
    for (y, out) in pixels.chunks_exact_mut(w * 4).enumerate() {
        let (a, b, k) = between(y, sh);
        let (a, b) = (
            &small[a * sw * 4..][..sw * 4],
            &small[b * sw * 4..][..sw * 4],
        );
        if all_zero(a) && all_zero(b) {
            out.fill(0);
            continue;
        }
        for ((v, a), b) in line.as_flattened_mut().iter_mut().zip(a).zip(b) {
            *v = *a as u32 * (256 - k) + *b as u32 * k;
        }
        for (px, &(a, b, k)) in out.as_chunks_mut::<4>().0.iter_mut().zip(&columns) {
            let (left, right) = (line[a], line[b]);
            for c in 0..4 {
                px[c] = ((left[c] * (256 - k) + right[c] * k + (1 << 15)) >> 16) as u8;
            }
        }
    }
}

fn blur_mirrored(pixels: &mut [u8], w: usize, h: usize, sigma: f32) {
    let d =
        ((sigma as f64) * 3.0 * (2.0 * std::f64::consts::PI).sqrt() / 4.0 + 0.5).floor() as usize;
    if d <= 1 {
        return;
    }
    let pad = d * 3 / 2 + 2;
    // Inside the window the only content under the glass is usually the
    // shadow at its rounded corners. Keep the complete three-box footprint
    // on either side of one repeated row. In the omitted interval each
    // running sum would add and subtract identical values, including in the
    // second and third passes. The two edges still share the same sum.
    let stride = w * 4;
    if h > 4 * pad && w * h >= 8192 {
        let row = |y: usize| &pixels[y * stride..][..stride];
        let mid = h / 2;
        let same = row(mid);
        let mut top = mid;
        let mut end = mid + 1;
        while top > 0 && row(top - 1) == same {
            top -= 1;
        }
        while end < h && row(end) == same {
            end += 1;
        }
        if end - top > 2 * pad + 1 + h / 8 {
            let first = (top + pad + 1) * stride;
            let last = (end - pad) * stride;
            let short = h * stride - (last - first);
            pixels.copy_within(last.., first);
            blur_rows(&mut pixels[..short], w, short / stride, d, pad);
            pixels.copy_within(first..short, last);
            for dest in (first..last).step_by(stride) {
                pixels.copy_within(first - stride..first, dest);
            }
            return;
        }
    }
    blur_rows(pixels, w, h, d, pad);
}

fn blur_rows(pixels: &mut [u8], w: usize, h: usize, d: usize, pad: usize) {
    let (pw, ph) = (w + 2 * pad, h + 2 * pad);
    let mirror = |i: isize, n: usize| -> usize {
        let n = n as isize;
        let period = 2 * n;
        let m = i.rem_euclid(period);
        (if m < n { m } else { period - 1 - m }) as usize
    };
    let columns: Vec<_> = (0..pw)
        .map(|px| mirror(px as isize - pad as isize, w))
        .collect();
    let mut buf = vec![0.0f32; pw * ph * 4];
    for (py, row) in buf.chunks_exact_mut(pw * 4).enumerate() {
        let sy = mirror(py as isize - pad as isize, h);
        let src = pixels[sy * w * 4..][..w * 4].as_chunks::<4>().0;
        for (dst, &x) in row.as_chunks_mut::<4>().0.iter_mut().zip(&columns) {
            *dst = src[x].map(f32::from);
        }
    }
    // Box sizes and offsets: odd d -> three centred boxes of d;
    // even d -> d shifted left, d shifted right, d+1 centred.
    let boxes = box_sizes(d);
    let mut tmp = vec![0.0f32; pw * ph * 4];
    for &(size, left) in &boxes {
        box_pass(&buf, &mut tmp, pw, ph, size, left, true);
        std::mem::swap(&mut buf, &mut tmp);
    }
    for &(size, left) in &boxes {
        box_pass(&buf, &mut tmp, pw, ph, size, left, false);
        std::mem::swap(&mut buf, &mut tmp);
    }
    for (y, dst) in pixels.chunks_exact_mut(w * 4).enumerate() {
        let src = &buf[((y + pad) * pw + pad) * 4..][..w * 4];
        for (out, &v) in dst.iter_mut().zip(src) {
            *out = rounded_channel(v);
        }
    }
}

/// One box blur pass: out[i] = mean(src[i-left .. i-left+size)), clamped at the
/// padded buffer's ends (the padding is wide enough to hide the clamp).
fn box_pass(
    src: &[f32],
    dst: &mut [f32],
    w: usize,
    h: usize,
    size: usize,
    left: isize,
    horizontal: bool,
) {
    let inv = 1.0 / size as f32;
    let clamp = |i: isize, n: usize| i.clamp(0, n as isize - 1) as usize;
    let stride = w * 4;
    if horizontal {
        for (src, dst) in src.chunks_exact(stride).zip(dst.chunks_exact_mut(stride)) {
            let (src, _) = src.as_chunks::<4>();
            let (dst, _) = dst.as_chunks_mut::<4>();
            let mut sum = [0f32; 4];
            for k in 0..size as isize {
                let p = src[clamp(k - left, w)];
                (0..4).for_each(|c| sum[c] += p[c]);
            }
            for (i, out) in dst.iter_mut().enumerate() {
                let (add, sub) = (
                    src[clamp(i as isize + size as isize - left, w)],
                    src[clamp(i as isize - left, w)],
                );
                for c in 0..4 {
                    out[c] = sum[c] * inv;
                    sum[c] += add[c] - sub[c];
                }
            }
        }
        return;
    }
    let row = |i: isize| &src[clamp(i, h) * stride..][..stride];
    let mut sum = vec![0f32; stride];
    for k in 0..size as isize {
        sum.iter_mut().zip(row(k - left)).for_each(|(s, v)| *s += v);
    }
    for (i, out) in dst.chunks_exact_mut(stride).enumerate() {
        let (add, sub) = (
            row(i as isize + size as isize - left),
            row(i as isize - left),
        );
        for (((out, sum), add), sub) in out.iter_mut().zip(&mut sum).zip(add).zip(sub) {
            *out = *sum * inv;
            *sum += add - sub;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyrender::PaintScene;
    use peniko::Color;

    /// Boxes with a blurred panel over them; `at` moves one box.
    fn scene(at: f64) -> Scene {
        let mut s = Scene::new();
        let aa = AntiAliasing::default();
        for i in 0..12 {
            let x = i as f64 * 37.0;
            s.fill(
                Fill::NonZero,
                Affine::IDENTITY,
                Color::from_rgba8(i * 20, 90, 200, 255),
                None,
                &Rect::new(x, 20.0, x + 25.5, 300.0),
                aa,
            );
        }
        s.fill(
            Fill::NonZero,
            Affine::translate((at, 40.3)),
            Color::from_rgba8(250, 60, 20, 180),
            None,
            &Rect::new(0.0, 0.0, 60.0, 60.0),
            aa,
        );
        let blur = Arc::new(Filter::single(
            FilterEffect::blur(6.0),
            Rect::new(200.0, 80.0, 420.0, 260.0),
        ));
        s.push_layer(
            Fill::NonZero,
            BlendMode::default(),
            1.0,
            Affine::IDENTITY,
            &Rect::new(200.0, 80.0, 420.0, 260.0).to_rounded_rect(14.0),
            None,
            Some(blur),
        );
        s.fill(
            Fill::NonZero,
            Affine::IDENTITY,
            Color::from_rgba8(255, 255, 255, 90),
            None,
            &Rect::new(200.0, 80.0, 420.0, 260.0),
            aa,
        );
        s.pop_layer();
        s
    }

    #[test]
    fn a_partial_redraw_equals_a_full_one() {
        let (w, h) = (450, 330);
        let mut kept = Cache::default();
        for at in [10.0, 10.5, 90.0, 210.0, 300.25, 300.25, 10.0] {
            let frame = rasterize(&scene(at), w, h, &mut kept);
            let mut fresh = Cache::default();
            rasterize(&scene(at), w, h, &mut fresh);
            let worst = kept
                .pixels()
                .iter()
                .zip(fresh.pixels())
                .map(|(a, b)| a.abs_diff(*b))
                .max()
                .unwrap();
            // One level of rounding: the areas are split differently.
            assert!(worst <= 1, "{worst} at {at}");
            assert_eq!(frame.backdrops.len(), 1);
            assert_eq!(frame.backdrops[0].radius.round(), 14.0);
        }
        assert!(rasterize(&scene(10.0), w, h, &mut kept).dirty.is_empty());
    }

    #[test]
    fn recorded_commands_are_reused_without_retaining_the_picture() {
        let mut cache = Cache::default();
        let mut addresses = None;
        for i in 0..8 {
            let frame = draw_recorded(128, 96, &mut cache, |s| {
                assert!(s.commands.is_empty());
                for x in 0..16 {
                    let rect = Rect::new(x as f64 * 8., 0., x as f64 * 8. + 8., 96.);
                    s.fill(
                        Fill::NonZero,
                        Affine::IDENTITY,
                        Color::from_rgba8(x, i / 2, 25, 255),
                        None,
                        &rect,
                        AntiAliasing::Enabled,
                    );
                }
            });
            let ptrs = (cache.scratch.commands.as_ptr(), cache.prepared.as_ptr());
            assert_eq!(frame.dirty.is_empty(), i % 2 == 1);
            assert!(cache.scratch.commands.is_empty() && cache.prepared.is_empty());
            assert_eq!(*addresses.get_or_insert(ptrs), ptrs);
            assert_eq!(&cache.pixels()[0..4], &[0, i / 2, 25, 255]);
        }
    }

    #[test]
    fn nested_filters_keep_clips_and_sibling_commands() {
        let mut scene = Scene::new();
        let area = Rect::new(0., 0., 96., 96.);
        let filter = || Some(Arc::new(Filter::single(FilterEffect::blur(1.0), area)));
        let paint = |s: &mut Scene, x: f64, red| {
            s.fill(
                Fill::NonZero,
                Affine::IDENTITY,
                Color::from_rgba8(red, 70, 40, 255),
                None,
                &Rect::new(x, 20., x + 20., 60.),
                AntiAliasing::Enabled,
            )
        };
        paint(&mut scene, 0., 25);
        scene.push_layer(
            Fill::NonZero,
            BlendMode::default(),
            1.,
            Affine::IDENTITY,
            &area,
            filter(),
            None,
        );
        scene.push_clip_layer(Fill::NonZero, Affine::IDENTITY, &area);
        scene.push_layer(
            Fill::NonZero,
            BlendMode::default(),
            1.,
            Affine::IDENTITY,
            &area,
            filter(),
            None,
        );
        paint(&mut scene, 30., 180);
        scene.pop_layer();
        scene.pop_layer();
        scene.pop_layer();
        paint(&mut scene, 70., 215);
        let mut cache = Cache::default();
        let original = scene.clone();
        assert!(!rasterize(&scene, 96, 96, &mut cache).dirty.is_empty());
        for (x, red) in [(10, 25), (40, 180), (80, 215)] {
            let pos = (96 * 40 + x) * 4;
            assert_eq!(&cache.pixels()[pos..pos + 4], &[red, 70, 40, 255]);
        }
        assert_eq!(scene, original);
        assert!(rasterize(&scene, 96, 96, &mut cache).dirty.is_empty());
        assert_eq!(cache.images.len(), 2);
    }

    #[test]
    fn cached_draws_distinguish_sampler_stroke_and_edge_changes() {
        let image = image_data(vec![40; 4 * 4 * 4], 4, 4);
        let base = image_fill(image, Rect::new(2., 4., 6., 8.));
        let key = hash_command(&base);
        for i in 0..7 {
            let mut cmd = base.clone();
            let RenderCommand::Fill(fill) = &mut cmd else {
                unreachable!()
            };
            let Paint::Image(img) = &mut fill.brush else {
                unreachable!()
            };
            match i {
                0 => img.sampler.alpha = 0.75,
                1 => img.sampler.x_extend = peniko::Extend::Repeat,
                2 => img.sampler.y_extend = peniko::Extend::Repeat,
                3 => img.sampler.quality = peniko::ImageQuality::Low,
                4 => img.image.alpha_type = ImageAlphaType::Alpha,
                5 => img.image.format = ImageFormat::Bgra8,
                _ => fill.anti_aliasing = AntiAliasing::Disabled,
            }
            assert_ne!(hash_command(&cmd), key, "image property {i}");
        }
        let hash = |style: &kurbo::Stroke| {
            let mut h = Hash64::new(15);
            h.stroke(style);
            h.0
        };
        let mut stroke = kurbo::Stroke::new(2.);
        let old = hash(&stroke);
        stroke.dash_pattern.extend([1., 2.]);
        assert_ne!(hash(&stroke), old);
        let dashed = hash(&stroke);
        stroke.dash_offset = 1.;
        assert_ne!(hash(&stroke), dashed);
    }

    #[test]
    fn byte_rounding_includes_values_adjacent_to_half_steps() {
        let check = |v: f32| {
            assert_eq!(
                rounded_channel(v),
                v.round().clamp(0., 255.) as u8,
                "value {v:?}"
            )
        };
        for i in 0..=255 {
            let mid = i as f32 + 0.5;
            for v in [mid.next_down(), mid, mid.next_up(), -mid] {
                check(v);
            }
        }
        for v in [0., f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
            check(v);
        }
    }

    #[test]
    fn reduced_backdrops_repeat_short_edges_and_keep_clear_rows() {
        let mut seed = 420u32;
        for n in 2..=4 {
            for w in 8 * n..=9 * n {
                for h in 8 * n..=9 * n {
                    let mut pixels = vec![0u8; w * h * 4];
                    for (i, v) in pixels.iter_mut().enumerate() {
                        seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                        if !(2 * n..6 * n).contains(&(i / (4 * w))) {
                            *v = (seed >> 24) as u8;
                        }
                    }
                    let (sw, sh) = (w.div_ceil(n), h.div_ceil(n));
                    let mut small = vec![0u8; sw * sh * 4];
                    match n {
                        2 => shrink::<2>(&pixels, w, &mut small),
                        3 => shrink::<3>(&pixels, w, &mut small),
                        _ => shrink::<4>(&pixels, w, &mut small),
                    }
                    for y in 0..sh {
                        for x in 0..sw {
                            let mut sum = [0usize; 4];
                            for j in 0..n {
                                for i in 0..n {
                                    let at =
                                        ((y * n + j).min(h - 1) * w + (x * n + i).min(w - 1)) * 4;
                                    for c in 0..4 {
                                        sum[c] += pixels[at + c] as usize;
                                    }
                                }
                            }
                            let expected = sum.map(|v| ((v + n * n / 2) / (n * n)) as u8);
                            assert_eq!(&small[(y * sw + x) * 4..][..4], &expected);
                        }
                    }
                    let input = pixels.as_ptr();
                    let blurred = blur_backdrop(pixels, w, h, 4.0 * n as f32);
                    assert_eq!(blurred.as_ptr(), input);
                }
            }
        }
    }

    #[test]
    fn repeated_backdrop_rows_match_the_full_six_passes() {
        let (w, h) = (101, 193);
        let mut seed = 41_u32;
        for d in [2, 3, 8, 9, 14, 23] {
            let sigma = (d as f64 * 4.0 / (3.0 * (2.0 * std::f64::consts::PI).sqrt())) as f32;
            for (top, end, clear) in [
                (0, h, false),
                (0, 144, true),
                (50, h, false),
                (35, 162, true),
                (7, 139, false),
                (72, 131, false),
            ] {
                let mut pixels = vec![0_u8; w * h * 4];
                for (y, row) in pixels.chunks_exact_mut(w * 4).enumerate() {
                    if (top..end).contains(&y) {
                        if !clear {
                            for (i, c) in row.iter_mut().enumerate() {
                                *c = (i * 97) as u8;
                            }
                        }
                    } else {
                        for c in row {
                            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                            *c = (seed >> 24) as u8;
                        }
                    }
                }
                let mut expected = pixels.clone();
                blur_rows(&mut expected, w, h, d, d * 3 / 2 + 2);
                blur_mirrored(&mut pixels, w, h, sigma);
                assert!(
                    pixels == expected,
                    "d={d}, repeated={top}..{end}, clear={clear}"
                );
            }
        }
    }

    #[test]
    fn fading_shadows_reuse_coverage_only_for_matching_geometry() {
        let mut cache = Cache::default();
        let area = Rect::new(0., 0., 600., 490.);
        let mut shape =
            NonUniformRoundedRect::new(Rect::new(66.25, 66.5, 533.75, 423.5), Default::default());
        let mut reused = None;
        for (x, alpha, sigma, inset) in [
            (66.25, 115, 22., false),
            (66.25, 70, 22., false),
            (66.5, 15, 22., true),
            (66.5, 55, 22.25, false),
        ] {
            shape.rect.x0 = x;
            let color = Color::from_rgba8(20, 50, 90, alpha)
                .premultiply()
                .to_rgba8();
            let got = compact_shadow(&shape, area, 600, 490, sigma, inset, color, &mut cache);
            let expected = compact_shadow(
                &shape,
                area,
                600,
                490,
                sigma,
                inset,
                color,
                &mut Cache::default(),
            );
            assert!(got.data.data() == expected.data.data());
            let mask = cache.shadow.as_ref().unwrap();
            assert_eq!(mask.shape.rect.x0, x);
            assert_eq!(mask.sigma, sigma);
            if x == 66.25 {
                let address = mask.coverage.as_ptr();
                assert_eq!(*reused.get_or_insert(address), address);
            }
        }
    }

    #[test]
    fn a_fade_releases_large_one_off_images_but_keeps_steady_ones() {
        let mut cache = Cache::default();
        let image = || image_data(vec![1; 256 * 256 * 4], 256, 256);
        cache.next_frame();
        let steady = cache.image(1, image);
        cache.image(2, || image_data(vec![8; 100], 5, 5));
        cache.next_frame();
        assert_eq!(cache.image(1, || unreachable!()), steady);
        for i in 0..15 {
            cache.next_frame();
            let key = 100 + i;
            let transient = cache.image(key, image);
            assert_eq!(cache.image(key, || unreachable!()), transient);
            assert!(cache.images.len() <= 4);
        }
        assert_eq!(cache.image(1, || unreachable!()), steady);
        assert_eq!(cache.image(2, || unreachable!()).width, 5);
        for _ in 0..31 {
            cache.next_frame();
        }
        assert!(cache.images.is_empty());
    }

    #[test]
    fn the_first_empty_frame_releases_the_fade_before_sleep() {
        let mut cache = Cache::default();
        let mut scene = Scene::new();
        let make = || image_data(vec![90; 256 * 256 * 4], 256, 256);
        let steady = cache.image(1, make);
        scene
            .commands
            .push(image_fill(steady.clone(), Rect::new(0., 0., 256., 256.)));
        rasterize(&scene, 256, 256, &mut cache);
        assert_eq!(cache.image(1, || unreachable!()), steady);
        cache.image(2, make);
        cache.image(3, || image_data(vec![0; 16], 2, 2));
        cache.split = Some(Split {
            key: 42,
            below: vec![],
            above: vec![],
        });
        cache.still = 42;
        let open = cache.pixels.clone();
        assert!(open.iter().any(|&v| v != 0));
        rasterize(&Scene::new(), 256, 256, &mut cache);
        assert!(cache.pixels.iter().all(|&v| v == 0));
        assert!(cache.split.is_none() && cache.still == 0);
        assert!(!cache.images.contains_key(&2));
        assert_eq!(cache.image(1, || unreachable!()), steady);
        assert_eq!(cache.image(3, || unreachable!()).width, 2);
        rasterize(&scene, 256, 256, &mut cache);
        assert!(cache.pixels == open);
    }

    #[test]
    fn sharp_shadow_bounds_include_the_transformed_rim_and_clear_the_old_one() {
        use anyrender::BoxShadowKind::{Inset, Outset, OutsetUnclipped};
        let mut cache = Cache::default();
        let (w, h) = (600, 450);
        let mut scene = Scene::new();
        rasterize(&scene, w, h, &mut cache);
        let mut prev = cache.pixels.clone();
        for (i, kind) in [Outset, OutsetUnclipped, Inset, Outset]
            .into_iter()
            .enumerate()
        {
            let shift = i as f64 * 32.;
            let radius = kurbo::Vec2::new(9., 7.);
            let shape = NonUniformRoundedRect::new(
                Rect::new(25., 35., 125., 135.),
                anyrender::NonUniformRoundedRectRadii {
                    top_left: radius,
                    bottom_right: radius,
                    ..Default::default()
                },
            );
            let t = Affine::translate((160.25 + shift, 90.75)) * Affine::rotate(0.1);
            scene.commands.clear();
            scene.draw_box_shadow(
                t,
                &shape,
                kurbo::Vec2::new(-10., 4.),
                if i == 1 { -4. } else { 6. },
                0.,
                Color::from_rgba8(75, 96, 142, 170),
                kind,
            );
            let frame = rasterize(&scene, w, h, &mut cache);
            assert!(!frame.dirty.is_empty());
            let [l, t, r, b] = cache.ink();
            assert!(l > 0 && t > 0 && r < w && b < h);
            for rect in frame.dirty {
                for y in rect.y0 as usize..rect.y1 as usize {
                    let a = (w as usize * y + rect.x0 as usize) * 4;
                    let b = (w as usize * y + rect.x1 as usize) * 4;
                    prev[a..b].copy_from_slice(&cache.pixels[a..b]);
                }
            }
            assert!(prev == cache.pixels);
            let mut fresh = Cache::default();
            rasterize(&scene, w, h, &mut fresh);
            assert_eq!(prev, fresh.pixels());
            let raw = raster(&scene, w, h);
            assert!(
                raw.chunks_exact(4).enumerate().all(|(at, px)| {
                    px == [0; 4]
                        || ((l..r).contains(&(at as u32 % w)) && (t..b).contains(&(at as u32 / w)))
                }),
                "{kind:?}"
            );
        }
    }

    /// A picture that changes alone is put together from what is under and over
    /// it: the same frame as drawn anew.
    #[test]
    fn a_lone_picture_equals_a_full_redraw() {
        let (w, h) = (300u32, 260u32);
        let aa = AntiAliasing::default();
        let scene = |n: u8, x: f64| {
            let mut s = Scene::new();
            s.push_layer(
                Fill::NonZero,
                BlendMode::default(),
                1.0,
                Affine::IDENTITY,
                &Rect::new(10.0, 10.0, 290.0, 250.0).to_rounded_rect(12.0),
                None,
                None,
            );
            s.fill(
                Fill::NonZero,
                Affine::IDENTITY,
                Color::from_rgba8(20, 60, 90, 200),
                None,
                &Rect::new(0.0, 0.0, 300.0, 260.0),
                aa,
            );
            let rgba: Vec<u8> = (0..120 * 100)
                .flat_map(|i| {
                    if i % 120 < 60 {
                        [n, 40, 90, 255]
                    } else {
                        [n / 4, 10, 20, 60]
                    }
                })
                .collect();
            let image = image_data(rgba, 120, 100);
            let at = Affine::translate((x, 30.0)) * Affine::scale_non_uniform(1.5, 1.25);
            s.fill(
                Fill::NonZero,
                at,
                Paint::Image(ImageBrush::new(image).as_ref()),
                None,
                &Rect::new(0.0, 0.0, 120.0, 100.0),
                aa,
            );
            s.fill(
                Fill::NonZero,
                Affine::IDENTITY,
                Color::from_rgba8(255, 255, 255, 120),
                None,
                &Rect::new(60.5, 50.5, 160.0, 90.0).to_rounded_rect(6.0),
                aa,
            );
            s.pop_layer();
            s.fill(
                Fill::NonZero,
                Affine::IDENTITY,
                Color::from_rgba8(200, 30, 30, 255),
                None,
                &Rect::new(150.0, 100.0, 180.0, 120.0),
                aa,
            );
            s
        };
        let mut kept = Cache::default();
        // Moving away and back must also clear the old image, even if the
        // original split is still cached and only one command changed.
        for (n, x) in [
            (10u8, 40.),
            (60, 40.),
            (110, 40.),
            (160, 40.),
            (210, 40.),
            (30, 95.),
            (55, 40.),
        ] {
            rasterize(&scene(n, x), w, h, &mut kept);
            let mut fresh = Cache::default();
            rasterize(&scene(n, x), w, h, &mut fresh);
            let worst = kept
                .pixels()
                .iter()
                .zip(fresh.pixels())
                .map(|(a, b)| a.abs_diff(*b))
                .max()
                .unwrap();
            assert!(worst <= 2, "{worst} at {n}");
        }
        assert!(kept.split.is_some(), "drawn the short way");
    }

    /// A shadow made by repeating its middle is the shadow.
    #[test]
    fn stretched_shadows() {
        let color = Color::from_rgba8(10, 40, 90, 200).premultiply().to_rgba8();
        for (inset, sigma) in [(false, 6.0), (true, 3.0), (false, 20.0)] {
            let pad: f64 = if inset { 12.0 } else { 3.0 * sigma };
            let r = kurbo::Vec2::new(14.0, 14.0);
            let shape = NonUniformRoundedRect::new(
                Rect::new(
                    pad + 0.25,
                    pad + 0.5,
                    500.0 - pad + 0.25,
                    400.0 - pad - 0.25,
                ),
                anyrender::NonUniformRoundedRectRadii {
                    top_left: r,
                    top_right: r,
                    bottom_right: r,
                    bottom_left: r,
                },
            );
            let area = Rect::new(0.0, 0.0, 500.0, 400.0);
            let whole = shadow_image(&shape, area, 500, 400, sigma, inset, color);
            let compact = compact_shadow(
                &shape,
                area,
                500,
                400,
                sigma,
                inset,
                color,
                &mut Cache::default(),
            );
            let quick = stretch(&compact, 500, 400);
            let worst = whole
                .data
                .data()
                .iter()
                .zip(quick.data.data())
                .map(|(a, b)| a.abs_diff(*b))
                .max()
                .unwrap();
            assert!(worst <= 1, "{worst}: inset {inset}, sigma {sigma}");
        }
    }

    #[test]
    fn padded_shadow_quadrants_repeat_only_the_centre_row_and_column() {
        let mut cache = Cache::default();
        for (cw, ch) in [(25, 16), (90, 81), (101, 100)] {
            // Deliberately change every texel, including adjacent centre rows.
            let src = image_data(
                (0..cw * ch)
                    .flat_map(|i| [i as u8, (i / cw) as u8, 41, 255])
                    .collect(),
                cw,
                ch,
            );
            for (w, h) in [
                (cw, 345),
                (634, ch),
                (641, 347),
                (838, 406),
                (cw + 1, ch + 1),
            ] {
                let area = Rect::new(-7., 8., w as f64 - 7., h as f64 + 8.);
                let mut tiles = Vec::new();
                quadrants(&src, area, &mut cache, &mut |tile| tiles.push(tile));
                let whole = image_fill(stretch(&src, w, h), area);
                for (x, y, width, height) in [
                    (-7., 8., w as u32, h as u32),
                    (187., 125., 227, 128),
                    (0., 0., 192, 87),
                ] {
                    let a = raster_at(tiles.iter(), width, height, x, y);
                    let b = raster_at(std::iter::once(&whole), width, height, x, y);
                    let mismatch = a.iter().zip(&b).position(|(a, b)| a != b);
                    assert!(
                        mismatch.is_none(),
                        "{cw}x{ch} to {w}x{h} at {x},{y}: {mismatch:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn a_backdrop_is_compact_only_when_the_entire_cross_is_clear() {
        for (w, h) in [(640, 415), (345, 342), (258, 258)] {
            let mut pixels = vec![0u8; w * h * 4];
            for y in (0..64).chain(h - 64..h) {
                for x in (0..64).chain(w - 64..w) {
                    pixels[(y * w + x) * 4..][..4].copy_from_slice(&[x as u8, y as u8, 77, 255]);
                }
            }
            let compact = backdrop_image(pixels.clone(), w, h);
            assert_eq!((compact.width, compact.height), (129, 129));
            assert!(stretch(&compact, w, h).data.data() == pixels);
            for (x, y) in [
                (64, 0),
                (0, 64),
                (w / 2, h / 2),
                (w - 65, h - 1),
                (w - 1, h - 65),
            ] {
                let i = (w * y + x) * 4 + 3;
                pixels[i] = 1;
                let full = backdrop_image(pixels.clone(), w, h);
                assert!(full.data.data() == pixels);
                pixels[i] = 0;
            }
        }
    }

    /// On a transparent surface, a blurred panel may not
    /// change what is outside its rounded corners.
    #[test]
    fn a_backdrop_stays_inside_its_corners() {
        let (w, h) = (300u32, 300u32);
        let plain = |s: &mut Scene| {
            let aa = AntiAliasing::default();
            // The menu's page is an isolated layer.
            s.push_layer(
                Fill::NonZero,
                BlendMode::default(),
                0.9999999,
                Affine::IDENTITY,
                &Rect::new(0.0, 0.0, 300.0, 300.0),
                None,
                None,
            );
            s.fill(
                Fill::NonZero,
                Affine::IDENTITY,
                Color::from_rgba8(8, 46, 80, 90),
                None,
                &Rect::new(0.0, 0.0, 300.0, 300.0),
                aa,
            );
            s.fill(
                Fill::NonZero,
                Affine::IDENTITY,
                Color::from_rgba8(255, 255, 255, 140),
                None,
                &Rect::new(52.0, 52.0, 248.0, 248.0).to_rounded_rect(48.0),
                aa,
            );
        };
        let mut before = Scene::new();
        plain(&mut before);
        before.pop_layer();
        let mut after = Scene::new();
        plain(&mut after);
        let area = Rect::new(60.0, 60.0, 240.0, 240.0);
        let blur = Arc::new(Filter::single(FilterEffect::blur(6.0), area));
        after.push_layer(
            Fill::NonZero,
            BlendMode::default(),
            1.0,
            Affine::IDENTITY,
            &area.to_rounded_rect(40.0),
            None,
            Some(blur),
        );
        after.pop_layer();
        after.pop_layer();
        let (mut a, mut b) = (Cache::default(), Cache::default());
        rasterize(&before, w, h, &mut a);
        rasterize(&after, w, h, &mut b);
        let px = |c: &Cache, x: usize, y: usize| -> [u8; 4] {
            std::array::from_fn(|i| c.pixels()[(y * w as usize + x) * 4 + i])
        };
        for at in [60, 63, 66, 69] {
            assert_eq!(px(&a, at, at), px(&b, at, at), "corner {at}");
        }
        // On the edge and inside nothing is added or lost: the blur of an even area is that area.
        for (x, y) in [(150, 150), (60, 150), (150, 239)] {
            let (a, b) = (px(&a, x, y), px(&b, x, y));
            assert!(
                (0..4).all(|i| a[i].abs_diff(b[i]) <= 3),
                "{x},{y}: {a:?} {b:?}"
            );
        }
    }
}
