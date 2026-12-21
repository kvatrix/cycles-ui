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

#[derive(Clone, Copy)]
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
                self.debug(&i.sampler);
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
                self.debug(&(g.interpolation_cs, g.hue_direction));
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
            if c.blend != BlendMode::default() {
                h.debug(&c.blend);
            }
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
            h.debug(&(c.fill, c.mode));
            h.affine(&c.transform);
            h.path(&c.clip);
        }
        RenderCommand::PopLayer => h = Hash64::new(14),
        RenderCommand::Stroke(c) => {
            h = Hash64::new(15);
            h.debug(&c.style);
            h.affine(&c.transform);
            h.brush(&c.brush);
            brush_at(&mut h, &c.brush_transform);
            h.path(&c.shape);
        }
        RenderCommand::Fill(c) => {
            h = Hash64::new(16);
            h.u(c.fill as u64);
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
            h.debug(&(
                c.pixel_snap,
                &c.normalized_coords,
                c.embolden,
                &c.style,
                c.glyph_transform,
            ));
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
            h.debug(c);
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
#[derive(Clone)]
struct Marked {
    commands: Vec<RenderCommand>,
    marks: Vec<Mark>,
    open: Vec<Rect>,
    /// Opacity of each open layer.
    alphas: Vec<f32>,
}

impl Marked {
    fn new(surface: Rect) -> Self {
        Marked {
            commands: Vec::new(),
            marks: Vec::new(),
            open: vec![surface],
            alphas: Vec::new(),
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
    fn raster(&self, area: Rect) -> Vec<u8> {
        self.raster_into(area, &mut None, Vec::new())
    }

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
            jobs: Some(jobs),
            threads,
        }
    }

    fn recycle(&mut self, buf: Vec<u8>) {
        if self.spare.len() < 8 && buf.capacity() <= 1024 * 1024 {
            self.spare.push(buf);
        }
    }
    fn raster(&mut self, scene: &Arc<Marked>, areas: Vec<Rect>) -> Vec<(Rect, Vec<u8>)> {
        if areas.len() < 2 || self.threads.is_empty() {
            return areas
                .into_iter()
                .map(|a| {
                    (
                        a,
                        scene.raster_into(a, &mut None, self.spare.pop().unwrap_or_default()),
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
            return scene.raster(area);
        }
        let bands = (0..(area.height() / ROWS).ceil() as usize).map(|i| {
            let top = area.y0 + i as f64 * ROWS;
            Rect::new(area.x0, top, area.x1, (top + ROWS).min(area.y1))
        });
        let row = area.width() as usize * 4;
        let mut out = vec![0; row * area.height() as usize];
        for (band, pixels) in self.raster(scene, bands.collect()) {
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

/// Index of the PopLayer closing the layer pushed at `open`.
fn matching_pop(commands: &[RenderCommand], open: usize) -> Option<usize> {
    let mut depth = 0i32;
    for (i, c) in commands.iter().enumerate().skip(open) {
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
    commands: Vec<RenderCommand>,
    width: u32,
    height: u32,
    cache: &mut Cache,
) -> Vec<RenderCommand> {
    let mut out = Vec::with_capacity(commands.len());
    let mut i = 0;
    while i < commands.len() {
        let filtered = matches!(&commands[i], RenderCommand::PushLayer(l) if l.filter.is_some());
        let Some(close) = filtered.then(|| matching_pop(&commands, i)).flatten() else {
            out.push(commands[i].clone());
            i += 1;
            continue;
        };
        let RenderCommand::PushLayer(layer) = commands[i].clone() else {
            unreachable!()
        };
        let filter = layer.filter.clone().unwrap();
        let content = expand_filters(commands[i + 1..close].to_vec(), width, height, cache);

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
        let mut plain = layer;
        plain.filter = None;
        out.push(RenderCommand::PushLayer(plain));
        if area.width() >= 1.0 && area.height() >= 1.0 {
            let (w, h) = (area.width() as usize, area.height() as usize);
            let scale = layer_scale(&commands[i]);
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
        i = close + 1;
    }
    out
}

fn layer_scale(cmd: &RenderCommand) -> f64 {
    match cmd {
        RenderCommand::PushLayer(l) => {
            let [a, b, _, _, _, _] = l.transform.as_coeffs();
            (a * a + b * b).sqrt()
        }
        _ => 1.0,
    }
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
            let alpha = blur_mask(&alpha, w, h, sigma);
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
        let blurred = blur_mask(&channel, w, h, sigma);
        for (i, v) in blurred.iter().enumerate() {
            out[i * 4 + c] = v.round().clamp(0.0, 255.0) as u8;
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
    /// Shadows, filtered layers and blurred backdrops.
    images: std::collections::HashMap<u64, (ImageData, u64)>,
    /// Text runs as drawn (None: left to the vector rasterizer).
    runs: std::collections::HashMap<u64, (Option<RenderCommand>, u64)>,
    frame: u64,
    /// DirectWrite glyphs; created on first use (None inside when unavailable
    /// or turned off with `CYCLES_UI_TEXT=off`).
    text: Option<Option<crate::text::Text>>,
    tiles: Vec<u64>,
    size: (u32, u32),
    /// The last frame, premultiplied RGBA.
    pixels: Vec<u8>,
    pool: Option<Pool>,
    /// The last frame's commands by content, to find a lone changing picture.
    marks: Vec<u64>,
    /// What the rest of the last such frame was, and its two halves.
    still: u64,
    split: Option<Split>,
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
        self.images.retain(|_, (_, used)| frame - *used <= 30);
        self.runs.retain(|_, (_, used)| frame - *used <= 30);
    }

    fn image(&mut self, key: u64, make: impl FnOnce() -> ImageData) -> ImageData {
        let entry = self.images.entry(key).or_insert_with(|| (make(), 0));
        entry.1 = self.frame;
        entry.0.clone()
    }

    /// The last frame, premultiplied RGBA.
    pub fn pixels(&self) -> &[u8] {
        &self.pixels
    }
}
/// [`shadow_image`] of a large box: the blur is the same all along an edge, so
/// a box just large enough for its corners is blurred once, whatever the size,
/// and its middle row and column are repeated.
#[allow(clippy::too_many_arguments)]
fn stretched_shadow(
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
        return shadow_image(shape, area, w, h, sigma, inset, color);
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
    let image = cache.image(key, || {
        shadow_image(&small, small_area, cw, ch, sigma, inset, color)
    });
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

/// The shadow image: coverage of the shape (the hole, for an inset shadow),
/// blurred, times the colour.
fn shadow_image(
    shape: &NonUniformRoundedRect,
    area: Rect,
    w: usize,
    h: usize,
    sigma: f64,
    inset: bool,
    color: peniko::color::PremulRgba8,
) -> ImageData {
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
    let blurred = blur_mask(&mask, w, h, sigma as f32);
    let mut rgba = vec![0u8; w * h * 4];
    for (i, m) in blurred.iter().enumerate() {
        let k = if inset { 1.0 - m } else { *m }.clamp(0.0, 1.0);
        rgba[i * 4] = (color.r as f32 * k).round() as u8;
        rgba[i * 4 + 1] = (color.g as f32 * k).round() as u8;
        rgba[i * 4 + 2] = (color.b as f32 * k).round() as u8;
        rgba[i * 4 + 3] = (color.a as f32 * k).round() as u8;
    }
    ImageData {
        data: Blob::new(Arc::new(rgba)),
        format: ImageFormat::Rgba8,
        alpha_type: ImageAlphaType::AlphaPremultiplied,
        width: w as u32,
        height: h as u32,
    }
}

/// A blurred box shadow drawn the way Skia draws it (a gaussian blur of the
/// shadow shape's coverage mask), as fill commands. None when the transform
/// isn't an axis-aligned uniform scale (then the backend draws it).
fn shadow_commands(cmd: &BoxShadowCommand, cache: &mut Cache) -> Option<Vec<RenderCommand>> {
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
    let ready = cache.images.contains_key(&key);
    let made = (!ready).then(|| stretched_shadow(&shape, area, w, h, sigma, inset, color, cache));
    let image = cache.image(key, || made.unwrap());
    let fill = image_fill(image, area);
    Some(if geometry.needs_clip() {
        vec![
            RenderCommand::PushClipLayer(ClipCommand {
                fill: Fill::NonZero,
                transform: cmd.transform,
                clip: geometry.area,
            }),
            fill,
            RenderCommand::PopLayer,
        ]
    } else {
        vec![fill]
    })
}

/// Gaussian blur of a coverage mask, zero outside, three box blurs per axis.
pub(crate) fn blur_mask(src: &[f32], w: usize, h: usize, sigma: f32) -> Vec<f32> {
    let d =
        ((sigma as f64) * 3.0 * (2.0 * std::f64::consts::PI).sqrt() / 4.0 + 0.5).floor() as usize;
    if d <= 1 {
        return src.to_vec();
    }
    let boxes = box_sizes(d);
    let mut buf = src.to_vec();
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
    cache.next_frame();
    let timing = std::env::var_os("CYCLES_UI_TIMING").is_some();
    let started = std::time::Instant::now();
    let mut commands = Vec::with_capacity(scene.commands.len());
    for cmd in &scene.commands {
        match cmd {
            RenderCommand::BoxShadow(shadow) => match shadow_commands(shadow, cache) {
                Some(replacement) => commands.extend(replacement),
                None => commands.push(cmd.clone()),
            },
            RenderCommand::GlyphRun(run) => {
                let text = cache.text.get_or_insert_with(|| {
                    (std::env::var("CYCLES_UI_TEXT").as_deref() != Ok("off"))
                        .then(crate::text::Text::new)
                        .flatten()
                });
                let drawn = cache
                    .runs
                    .entry(hash_command(cmd))
                    .or_insert_with(|| (text.as_mut().and_then(|t| t.run(run)), 0));
                drawn.1 = cache.frame;
                commands.push(drawn.0.clone().unwrap_or_else(|| cmd.clone()));
            }
            _ => commands.push(cmd.clone()),
        }
    }
    let shadows_done = started.elapsed();
    let commands = expand_filters(commands, width, height, cache);
    let filters_done = started.elapsed();

    let surface = Rect::new(0.0, 0.0, width as f64, height as f64);
    let mut out = Marked::new(surface);
    let mut backdrops = Vec::new();
    for cmd in commands {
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
            if !cache.images.contains_key(&key.0) {
                // On the raster threads, in bands; they let go of the scene
                // before they answer.
                let scene = Arc::new(std::mem::replace(&mut out, Marked::new(surface)));
                let pool = cache.pool.get_or_insert_with(Pool::new);
                let under = pool.whole(&scene, bounds);
                out = Arc::try_unwrap(scene).unwrap_or_else(|kept| (*kept).clone());
                cache.images.insert(
                    key.0,
                    (image_data(gaussian_mirror(&under, w, h, sigma), w, h), 0),
                );
            }
            let image = cache.image(key.0, || unreachable!());
            out.push(RenderCommand::PushLayer(LayerCommand {
                fill: layer.fill,
                blend: BlendMode::new(Mix::Normal, Compose::Copy),
                alpha: 1.0,
                transform: layer.transform,
                clip: layer.clip.clone(),
                filter: None,
                backdrop_filter: None,
            }));
            out.push(image_fill(image, bounds));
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
    let backdrops_done = started.elapsed();

    // Tiles whose content differs from the last frame.
    let (columns, rows) = (
        (width as usize).div_ceil(TILE),
        (height as usize).div_ceil(TILE),
    );
    let mut tiles = vec![Hash64::new(51); columns * rows];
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
    let tiles: Vec<u64> = tiles.into_iter().map(|h| h.0).collect();
    let fresh = cache.size != (width, height);
    let marks: Vec<u64> = out.marks.iter().map(|m| m.hash).collect();
    let lone = if fresh {
        None
    } else {
        lone_picture(&out, &cache.marks, &marks)
    };
    cache.marks = marks;
    if let Some(at) = lone
        && let Some(area) = draw_picture(&out, at, surface, cache)
    {
        cache.tiles = tiles;
        if timing {
            eprintln!("timing: a picture alone, {:?}", started.elapsed());
        }
        return Frame {
            dirty: vec![area],
            backdrops,
        };
    }
    if fresh {
        cache.size = (width, height);
        cache.pixels = vec![0; (width * height * 4) as usize];
    }
    let changed = |x: usize, y: usize| {
        fresh || cache.tiles.get(y * columns + x) != Some(&tiles[y * columns + x])
    };
    let dirty = dirty_areas(columns, rows, changed, surface);
    cache.tiles = tiles;

    if !dirty.is_empty() {
        let out = Arc::new(out);
        let pool = cache.pool.get_or_insert_with(Pool::new);
        for (area, pixels) in pool.raster(&out, dirty.clone()) {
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
fn lone_picture(scene: &Marked, before: &[u64], now: &[u64]) -> Option<usize> {
    if before.len() != now.len() {
        return None;
    }
    let mut changed = before
        .iter()
        .zip(now)
        .enumerate()
        .filter(|(_, (a, b))| a != b)
        .map(|(i, _)| i);
    let at = changed.next()?;
    let picture =
        matches!(&scene.commands[at], RenderCommand::Fill(f) if matches!(f.brush, Paint::Image(_)));
    (picture && changed.next().is_none()).then_some(at)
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
    // Nothing there, nothing to blur.
    if src.iter().all(|&v| v == 0) {
        return src.to_vec();
    }
    // A wide blur has no detail to lose: done on a smaller picture.
    let by = ((sigma / 4.0) as usize).min(4);
    if by >= 2 && w >= 8 * by && h >= 8 * by {
        return smaller_blur(src, w, h, sigma, by);
    }
    blur_mirrored(src, w, h, sigma)
}

/// [`blur_mirrored`] at 1 / `by` of the size.
fn smaller_blur(src: &[u8], w: usize, h: usize, sigma: f32, by: usize) -> Vec<u8> {
    let (sw, sh) = (w.div_ceil(by), h.div_ceil(by));
    let mut small = vec![0u8; sw * sh * 4];
    for y in 0..sh {
        for x in 0..sw {
            let mut sum = [0u32; 4];
            // Past the edge its last pixel counts again.
            for j in 0..by {
                let row = (y * by + j).min(h - 1) * w;
                for i in 0..by {
                    let p = (row + (x * by + i).min(w - 1)) * 4;
                    (0..4).for_each(|c| sum[c] += src[p + c] as u32);
                }
            }
            let n = (by * by) as u32;
            (0..4).for_each(|c| small[(y * sw + x) * 4 + c] = ((sum[c] + n / 2) / n) as u8);
        }
    }
    // Averaging and interpolating blur a little by themselves.
    let own = (by * by) as f32 / 4.0;
    let small = blur_mirrored(
        &small,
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
    let mut out = vec![0u8; w * h * 4];
    let mut line = vec![0u32; sw * 4];
    for (y, out) in out.chunks_exact_mut(w * 4).enumerate() {
        let (a, b, k) = between(y, sh);
        let (a, b) = (
            &small[a * sw * 4..][..sw * 4],
            &small[b * sw * 4..][..sw * 4],
        );
        for ((v, a), b) in line.iter_mut().zip(a).zip(b) {
            *v = *a as u32 * (256 - k) + *b as u32 * k;
        }
        for (px, &(a, b, k)) in out.as_chunks_mut::<4>().0.iter_mut().zip(&columns) {
            for c in 0..4 {
                px[c] =
                    ((line[a * 4 + c] * (256 - k) + line[b * 4 + c] * k + (1 << 15)) >> 16) as u8;
            }
        }
    }
    out
}

fn blur_mirrored(src: &[u8], w: usize, h: usize, sigma: f32) -> Vec<u8> {
    let d =
        ((sigma as f64) * 3.0 * (2.0 * std::f64::consts::PI).sqrt() / 4.0 + 0.5).floor() as usize;
    if d <= 1 {
        return src.to_vec();
    }
    let pad = d * 3 / 2 + 2;
    let (pw, ph) = (w + 2 * pad, h + 2 * pad);
    let mirror = |i: isize, n: usize| -> usize {
        let n = n as isize;
        let period = 2 * n;
        let m = i.rem_euclid(period);
        (if m < n { m } else { period - 1 - m }) as usize
    };
    let mut buf: Vec<f32> = vec![0.0; pw * ph * 4];
    for py in 0..ph {
        let sy = mirror(py as isize - pad as isize, h);
        for px in 0..pw {
            let sx = mirror(px as isize - pad as isize, w);
            let s = (sy * w + sx) * 4;
            let t = (py * pw + px) * 4;
            for c in 0..4 {
                buf[t + c] = src[s + c] as f32;
            }
        }
    }
    // Box sizes and offsets: odd d -> three centred boxes of d;
    // even d -> d shifted left, d shifted right, d+1 centred.
    let boxes: [(usize, isize); 3] = if d % 2 == 1 {
        let r = (d / 2) as isize;
        [(d, r), (d, r), (d, r)]
    } else {
        let r = (d / 2) as isize;
        [(d, r), (d, r - 1), (d + 1, r)]
    };
    let mut tmp = vec![0.0f32; pw * ph * 4];
    for &(size, left) in &boxes {
        box_pass(&buf, &mut tmp, pw, ph, size, left, true);
        std::mem::swap(&mut buf, &mut tmp);
    }
    for &(size, left) in &boxes {
        box_pass(&buf, &mut tmp, pw, ph, size, left, false);
        std::mem::swap(&mut buf, &mut tmp);
    }
    let mut out = vec![0u8; w * h * 4];
    for y in 0..h {
        for x in 0..w {
            let s = ((y + pad) * pw + x + pad) * 4;
            let t = (y * w + x) * 4;
            for c in 0..4 {
                out[t + c] = buf[s + c].round().clamp(0.0, 255.0) as u8;
            }
        }
    }
    out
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
