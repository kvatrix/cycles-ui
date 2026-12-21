//! Glyphs rasterized by DirectWrite, the way Chromium draws text on Windows
//! (Skia's `SkScalerContext_DW` for grayscale text): the rendering mode comes
//! from the font's `gasp` table and hints, the 3x1 alpha texture is averaged
//! to one coverage value, and the coverage goes through Skia's gamma/contrast
//! "preblend" table for the text colour before it is blended.
//!
//! Glyph runs in the recorded scene are replaced by image fills; anything
//! this module does not handle (gradient text, strokes, rotations, variable
//! font coordinates) stays a glyph run for the vector rasterizer.

use std::collections::HashMap;
use std::sync::Arc;

use anyrender::recording::{FillCommand, GlyphRunCommand, RenderCommand};
use anyrender::{AntiAliasing, Paint};
use kurbo::{Affine, Rect, Shape};
use peniko::{Blob, Fill, ImageAlphaType, ImageBrush, ImageData, ImageFormat};
use windows::Win32::Graphics::DirectWrite::*;
use windows::core::BOOL;

/// Gamma and contrast of the preblend. Chromium takes them from the
/// DirectWrite rendering parameters; `CYCLES_UI_TEXT=gamma,contrast` overrides
/// them for tuning against browser screenshots.
#[derive(Clone, Copy)]
struct Tuning {
    gamma: f32,
    contrast: f32,
}

impl Tuning {
    fn get() -> Self {
        // Fitted to Edge screenshots of the mockup (stand --batch): the error is flat
        // along a gamma/contrast ridge; 1.8/0.5 sits on it.
        let mut t = Tuning {
            gamma: 1.8,
            contrast: 0.5,
        };
        if let Ok(v) = std::env::var("CYCLES_UI_TEXT") {
            let mut it = v.split(',').filter_map(|s| s.trim().parse::<f32>().ok());
            if let Some(g) = it.next() {
                t.gamma = g;
            }
            if let Some(c) = it.next() {
                t.contrast = c;
            }
        }
        t
    }
}

struct Face {
    face: IDWriteFontFace,
    /// gasp ranges: (max ppem, flags), and the table version.
    gasp: Vec<(u16, u16)>,
    gasp_version: u16,
    hinted: bool,
}

/// One glyph's coverage at one size and subpixel offset.
struct Mask {
    left: i32,
    top: i32,
    width: usize,
    height: usize,
    alpha: Vec<u8>,
}

pub struct Text {
    factory: IDWriteFactory5,
    loader: IDWriteInMemoryFontFileLoader,
    faces: HashMap<(u64, u32, bool), Option<Face>>,
    glyphs: HashMap<(u64, u32, bool, u32, u16, u8), Option<Arc<Mask>>>,
    tables: HashMap<u8, [u8; 256]>,
    tuning: Tuning,
    /// Horizontal glyph positions per pixel (1 = whole pixels, 4 = Skia's subpixel).
    subpixel_steps: u8,
}

impl Text {
    pub fn new() -> Option<Self> {
        unsafe {
            let factory: IDWriteFactory5 =
                DWriteCreateFactory(DWRITE_FACTORY_TYPE_ISOLATED).ok()?;
            let loader = factory.CreateInMemoryFontFileLoader().ok()?;
            factory.RegisterFontFileLoader(&loader).ok()?;
            Some(Text {
                factory,
                loader,
                faces: HashMap::new(),
                glyphs: HashMap::new(),
                tables: HashMap::new(),
                tuning: Tuning::get(),
                subpixel_steps: match std::env::var("CYCLES_UI_SUBPX").as_deref() {
                    Ok("1") => 1,
                    Ok("2") => 2,
                    _ => 4,
                },
            })
        }
    }

    fn face(&mut self, font: &peniko::FontData, bold: bool) -> Option<&Face> {
        let key = (font.data.id(), font.index, bold);
        if !self.faces.contains_key(&key) {
            let face = unsafe { self.load_face(font, bold) };
            self.faces.insert(key, face);
        }
        self.faces.get(&key).and_then(Option::as_ref)
    }

    unsafe fn load_face(&self, font: &peniko::FontData, bold: bool) -> Option<Face> {
        unsafe {
            let data = font.data.data();
            // No owner object: DirectWrite copies the data.
            let file = self
                .loader
                .CreateInMemoryFontFileReference(
                    &self.factory,
                    data.as_ptr().cast(),
                    data.len() as u32,
                    None,
                )
                .ok()?;
            let (mut supported, mut file_type, mut face_type, mut faces) = (
                BOOL(0),
                DWRITE_FONT_FILE_TYPE_UNKNOWN,
                DWRITE_FONT_FACE_TYPE_UNKNOWN,
                0u32,
            );
            file.Analyze(
                &mut supported,
                &mut file_type,
                Some(&mut face_type),
                &mut faces,
            )
            .ok()?;
            if !supported.as_bool() {
                return None;
            }
            let simulations = if bold {
                DWRITE_FONT_SIMULATIONS_BOLD
            } else {
                DWRITE_FONT_SIMULATIONS_NONE
            };
            let face = self
                .factory
                .CreateFontFace(face_type, &[Some(file)], font.index, simulations)
                .ok()?;
            let gasp_table = table(&face, *b"gasp");
            let (mut gasp, mut gasp_version) = (Vec::new(), 0);
            if let Some(t) = &gasp_table {
                if t.len() >= 4 {
                    gasp_version = u16::from_be_bytes([t[0], t[1]]);
                    let n = u16::from_be_bytes([t[2], t[3]]) as usize;
                    for i in 0..n {
                        let at = 4 + i * 4;
                        if at + 4 <= t.len() {
                            gasp.push((
                                u16::from_be_bytes([t[at], t[at + 1]]),
                                u16::from_be_bytes([t[at + 2], t[at + 3]]),
                            ));
                        }
                    }
                }
            }
            // Skia's is_hinted: maxp version 1.0 with instructions.
            let hinted = table(&face, *b"maxp")
                .filter(|t| t.len() >= 32 && t[0..4] == [0, 1, 0, 0])
                .is_some_and(|t| u16::from_be_bytes([t[26], t[27]]) > 0);
            Some(Face {
                face,
                gasp,
                gasp_version,
                hinted,
            })
        }
    }

    /// The mode Skia picks for horizontal grayscale text (no embedded bitmaps):
    /// (render size, rendering mode, measuring mode).
    fn mode(face: &Face, real_size: f32) -> (f32, DWRITE_RENDERING_MODE, DWRITE_MEASURING_MODE) {
        let gdi_size = real_size.round();
        let ppem = gdi_size as u16;
        let range = face
            .gasp
            .iter()
            .find(|(max, _)| ppem <= *max)
            .map(|(_, flags)| *flags);
        if let (Some(flags), true) = (range, face.gasp_version >= 1) {
            let symmetric = flags & 0x8 != 0;
            let mode = if symmetric {
                DWRITE_RENDERING_MODE_NATURAL_SYMMETRIC
            } else {
                DWRITE_RENDERING_MODE_NATURAL
            };
            (real_size, mode, DWRITE_MEASURING_MODE_NATURAL)
        } else if real_size > 20.0 || !face.hinted {
            (
                real_size,
                DWRITE_RENDERING_MODE_CLEARTYPE_NATURAL_SYMMETRIC,
                DWRITE_MEASURING_MODE_NATURAL,
            )
        } else {
            (
                gdi_size,
                DWRITE_RENDERING_MODE_NATURAL,
                DWRITE_MEASURING_MODE_NATURAL,
            )
        }
    }

    fn glyph(
        &mut self,
        font: &peniko::FontData,
        bold: bool,
        size: f32,
        id: u16,
        subpixel: u8,
    ) -> Option<Arc<Mask>> {
        let key = (
            font.data.id(),
            font.index,
            bold,
            size.to_bits(),
            id,
            subpixel,
        );
        if let Some(mask) = self.glyphs.get(&key) {
            return mask.clone();
        }
        let factory = self.factory.clone();
        let mask = self
            .face(font, bold)
            .and_then(|face| unsafe { rasterize_glyph(&factory, face, size, id, subpixel) });
        let mask = mask.map(Arc::new);
        self.glyphs.insert(key, mask.clone());
        mask
    }

    /// Skia's preblend table for a text colour luminance (3 bits, as for A8 masks).
    fn table(&mut self, luminance: u8) -> &[u8; 256] {
        let bucket = luminance >> 5;
        let tuning = self.tuning;
        self.tables.entry(bucket).or_insert_with(|| {
            let src_i = (bucket as u32 * 255 / 7) as f32 / 255.0;
            correcting_lut(src_i, tuning.contrast, tuning.gamma)
        })
    }

    /// Replace a glyph run with an image fill, or None to leave it alone.
    pub fn run(&mut self, cmd: &GlyphRunCommand) -> Option<RenderCommand> {
        let Paint::Solid(color) = &cmd.brush else {
            return None;
        };
        if !matches!(cmd.style, peniko::Style::Fill(_))
            || cmd.glyph_transform.is_some()
            || !cmd.normalized_coords.is_empty()
            || cmd.embolden != kurbo::Vec2::ZERO
        {
            return None;
        }
        let [a, b, c, d, e, f] = cmd.transform.as_coeffs();
        if b != 0.0 || c != 0.0 || a <= 0.0 || (a - d).abs() > 1e-9 {
            return None;
        }
        let size = cmd.font_size * a as f32;
        if !(1.0..=200.0).contains(&size) {
            return None;
        }

        // Place every glyph: x on a quarter-pixel grid, y on whole pixels.
        let mut placed = Vec::with_capacity(cmd.glyphs.len());
        let mut bounds: Option<(i32, i32, i32, i32)> = None;
        for glyph in &cmd.glyphs {
            let x = glyph.x as f64 * a + e;
            let y = glyph.y as f64 * a + f;
            let steps = self.subpixel_steps as f64;
            let xs = x + 0.5 / steps;
            let ix = xs.floor();
            let subpixel = (((xs - ix) * steps).floor() as u8).min(self.subpixel_steps - 1)
                * (4 / self.subpixel_steps);
            let iy = (y + 0.5).floor() as i32;
            let mask = self.glyph(&cmd.font_data, false, size, glyph.id as u16, subpixel)?;
            if mask.width == 0 || mask.height == 0 {
                continue;
            }
            let (gx, gy) = (ix as i32 + mask.left, iy + mask.top);
            let r = (gx, gy, gx + mask.width as i32, gy + mask.height as i32);
            bounds = Some(match bounds {
                None => r,
                Some(o) => (o.0.min(r.0), o.1.min(r.1), o.2.max(r.2), o.3.max(r.3)),
            });
            placed.push((gx, gy, mask));
        }
        let Some((x0, y0, x1, y1)) = bounds else {
            return Some(empty());
        };
        let (w, h) = ((x1 - x0) as usize, (y1 - y0) as usize);

        // Glyphs are drawn one over another (source-over of coverage).
        let mut coverage = vec![0f32; w * h];
        for (gx, gy, mask) in &placed {
            for row in 0..mask.height {
                let dst = (gy - y0) as usize + row;
                for col in 0..mask.width {
                    let m = mask.alpha[row * mask.width + col];
                    if m == 0 {
                        continue;
                    }
                    let i = dst * w + (gx - x0) as usize + col;
                    let src = m as f32 / 255.0;
                    coverage[i] = src + coverage[i] * (1.0 - src);
                }
            }
        }

        let rgba8 = color.to_rgba8();
        let luminance =
            ((rgba8.r as u32 * 54 + rgba8.g as u32 * 183 + rgba8.b as u32 * 19) >> 8) as u8;
        let table = *self.table(luminance);
        let alpha = color.components[3] * cmd.brush_alpha;
        let mut rgba = vec![0u8; w * h * 4];
        for (i, cov) in coverage.iter().enumerate() {
            if *cov <= 0.0 {
                continue;
            }
            let k = table[(cov * 255.0).round() as usize] as f32 / 255.0 * alpha;
            rgba[i * 4] = (rgba8.r as f32 * k).round() as u8;
            rgba[i * 4 + 1] = (rgba8.g as f32 * k).round() as u8;
            rgba[i * 4 + 2] = (rgba8.b as f32 * k).round() as u8;
            rgba[i * 4 + 3] = (255.0 * k).round() as u8;
        }
        let area = Rect::new(x0 as f64, y0 as f64, x1 as f64, y1 as f64);
        Some(RenderCommand::Fill(FillCommand {
            fill: Fill::NonZero,
            transform: Affine::IDENTITY,
            brush: Paint::Image(ImageBrush::new(ImageData {
                data: Blob::new(Arc::new(rgba)),
                format: ImageFormat::Rgba8,
                alpha_type: ImageAlphaType::AlphaPremultiplied,
                width: w as u32,
                height: h as u32,
            })),
            brush_transform: Some(Affine::translate((area.x0, area.y0))),
            shape: area.to_path(0.1),
            anti_aliasing: AntiAliasing::default(),
        }))
    }
}

/// A command that draws nothing (a run of blank glyphs).
fn empty() -> RenderCommand {
    RenderCommand::Fill(FillCommand {
        fill: Fill::NonZero,
        transform: Affine::IDENTITY,
        brush: Paint::Solid(peniko::Color::TRANSPARENT),
        shape: kurbo::BezPath::new(),
        brush_transform: None,
        anti_aliasing: AntiAliasing::default(),
    })
}

unsafe fn table(face: &IDWriteFontFace, tag: [u8; 4]) -> Option<Vec<u8>> {
    unsafe {
        let (mut data, mut size, mut context, mut exists) =
            (std::ptr::null_mut(), 0u32, std::ptr::null_mut(), BOOL(0));
        face.TryGetFontTable(
            u32::from_le_bytes(tag),
            &mut data,
            &mut size,
            &mut context,
            &mut exists,
        )
        .ok()?;
        if !exists.as_bool() {
            return None;
        }
        let out = std::slice::from_raw_parts(data as *const u8, size as usize).to_vec();
        face.ReleaseFontTable(context);
        Some(out)
    }
}

unsafe fn rasterize_glyph(
    factory: &IDWriteFactory5,
    face: &Face,
    real_size: f32,
    id: u16,
    subpixel: u8,
) -> Option<Mask> {
    unsafe {
        let (render_size, mode, measuring) = Text::mode(face, real_size);
        let scale = real_size / render_size;
        let advance = 0f32;
        let offset = DWRITE_GLYPH_OFFSET::default();
        let run = DWRITE_GLYPH_RUN {
            fontFace: std::mem::transmute_copy(&face.face),
            fontEmSize: render_size,
            glyphCount: 1,
            glyphIndices: &id,
            glyphAdvances: &advance,
            glyphOffsets: &offset,
            isSideways: BOOL(0),
            bidiLevel: 0,
        };
        let matrix = DWRITE_MATRIX {
            m11: scale,
            m12: 0.0,
            m21: 0.0,
            m22: scale,
            dx: 0.0,
            dy: 0.0,
        };
        let transform = (scale != 1.0).then_some(&matrix as *const DWRITE_MATRIX);
        let analysis = factory
            .CreateGlyphRunAnalysis(
                &run,
                transform,
                DWRITE_RENDERING_MODE1(mode.0),
                measuring,
                DWRITE_GRID_FIT_MODE_ENABLED,
                DWRITE_TEXT_ANTIALIAS_MODE_GRAYSCALE,
                subpixel as f32 / 4.0,
                0.0,
            )
            .ok()?;
        // Grayscale antialiasing yields an 8-bit texture under the "aliased" type;
        // ClearType yields 3 bytes per pixel, averaged as Skia does.
        for (texture, bytes) in [
            (DWRITE_TEXTURE_ALIASED_1x1, 1usize),
            (DWRITE_TEXTURE_CLEARTYPE_3x1, 3),
        ] {
            let Ok(bounds) = analysis.GetAlphaTextureBounds(texture) else {
                continue;
            };
            let (width, height) = (
                (bounds.right - bounds.left).max(0) as usize,
                (bounds.bottom - bounds.top).max(0) as usize,
            );
            if width == 0 || height == 0 {
                continue;
            }
            let mut raw = vec![0u8; width * height * bytes];
            analysis
                .CreateAlphaTexture(texture, &bounds, &mut raw)
                .ok()?;
            let alpha = raw
                .chunks_exact(bytes)
                .map(|p| (p.iter().map(|&v| v as u32).sum::<u32>() / bytes as u32) as u8)
                .collect();
            return Some(Mask {
                left: bounds.left,
                top: bounds.top,
                width,
                height,
                alpha,
            });
        }
        Some(Mask {
            left: 0,
            top: 0,
            width: 0,
            height: 0,
            alpha: Vec::new(),
        })
    }
}

/// Skia's SkTMaskGamma_build_correcting_lut with power-law luminance
/// conversion: maps coverage so that blending in sRGB looks like blending
/// in the gamma space, plus contrast that fades out towards white text.
fn correcting_lut(src: f32, contrast: f32, gamma: f32) -> [u8; 256] {
    let to_luma = |v: f32| v.max(0.0).powf(gamma);
    let from_luma = |v: f32| v.max(0.0).powf(1.0 / gamma);
    let apply_contrast = |a: f32, c: f32| a + (1.0 - a) * c * a;
    let lin_src = to_luma(src);
    let dst = 1.0 - src;
    let lin_dst = to_luma(dst);
    let adjusted = contrast * lin_dst;
    let mut table = [0u8; 256];
    for (i, out) in table.iter_mut().enumerate() {
        let raw = i as f32 / 255.0;
        let srca = apply_contrast(raw, adjusted);
        let v = if (src - dst).abs() < 1.0 / 256.0 {
            srca
        } else {
            let lin_out = lin_src * srca + (1.0 - srca) * lin_dst;
            (from_luma(lin_out) - dst) / (src - dst)
        };
        *out = (v * 255.0).round().clamp(0.0, 255.0) as u8;
    }
    table
}
