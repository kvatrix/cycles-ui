//! Optional document worker. A single shared frame accumulates unconsumed damage.
use crate::{Surface, compose::Backdrop};
use std::{
    sync::{Arc, Mutex, mpsc},
    thread,
    time::{Duration, Instant},
};

/// The last drawn frame.
#[derive(Default)]
pub struct Shown {
    pub width: u32,
    pub height: u32,
    /// Premultiplied RGBA, `width * height * 4` bytes. Clone the Arc to
    /// retain a snapshot without holding the worker's frame lock.
    pub pixels: Arc<Vec<u8>>,
    /// Rectangles (x0, y0, x1, y1) changed since the consumer cleared them.
    pub dirty: Vec<[u32; 4]>,
    /// Bounds of all non-transparent pixels before translation. None means unknown.
    pub ink: Option<[u32; 4]>,
    pub backdrops: Vec<Backdrop>,
}

const MAX_AREAS: usize = 128;
const FRAME: Duration = Duration::from_millis(8);

impl Surface {
    fn draw_for(&mut self, out: &mut Shown) -> Vec<kurbo::Rect> {
        let mut frame = self.draw();
        let ink = self.cache.ink();
        if let Some(old) = out.ink
            && self.size() == (out.width, out.height)
        {
            trim_damage(&mut frame.dirty, old, ink);
        }
        out.backdrops = frame.backdrops;
        out.ink = Some(ink);
        frame.dirty
    }

    /// Update the same output each frame. Clear `dirty` after consuming its
    /// pixels, or let `Renderer::upload` do so after a successful transfer.
    pub fn present(&mut self, out: &mut Shown) {
        let areas = self.draw_for(out);
        let (w, h) = self.size();
        if (w, h) != (out.width, out.height) || out.pixels.len() != self.pixels().len() {
            (out.width, out.height) = (w, h);
            Arc::make_mut(&mut out.pixels).clone_from(self.cache.pixel_storage());
            out.dirty.clear();
            out.dirty.push([0, 0, w, h]);
        } else if !areas.is_empty() {
            copy_areas(
                Arc::make_mut(&mut out.pixels).as_mut_slice(),
                self.pixels(),
                w,
                &areas,
            );
            accumulate(
                &mut out.dirty,
                areas
                    .iter()
                    .map(|r| [r.x0, r.y0, r.x1, r.y1].map(|v| v as u32)),
            );
        }
    }

    fn publish(&mut self, spare: &mut Shown, shared: &Mutex<Shown>) {
        let areas = self.draw_for(spare);
        let ink = spare.ink;
        publish_pixels(
            shared,
            spare,
            self.size(),
            self.cache.pixel_storage(),
            &areas,
        );
        // The spare now holds the previous front's metadata.
        spare.ink = ink;
    }
}

fn accumulate(dirty: &mut Vec<[u32; 4]>, changes: impl ExactSizeIterator<Item = [u32; 4]>) {
    if dirty.len() + changes.len() > MAX_AREAS {
        let bounds = dirty
            .iter()
            .copied()
            .chain(changes)
            .reduce(|a, r| {
                [
                    a[0].min(r[0]),
                    a[1].min(r[1]),
                    a[2].max(r[2]),
                    a[3].max(r[3]),
                ]
            })
            .unwrap();
        dirty.clear();
        dirty.push(bounds);
    } else {
        for area in changes {
            add_damage(dirty, area);
        }
    }
}

// Raster workers split a large changed area into bands. The GPU can take
// the same pixels in one upload, including repeats left by skipped frames.
// Merge only when the union is a rectangle; keep gaps between distant edits.
pub(crate) fn add_damage(dirty: &mut Vec<[u32; 4]>, mut r: [u32; 4]) {
    let mut i = 0;
    while i < dirty.len() {
        let a = dirty[i];
        let bounds = [
            a[0].min(r[0]),
            a[1].min(r[1]),
            a[2].max(r[2]),
            a[3].max(r[3]),
        ];
        if bounds == a {
            return;
        }
        let across = a[1] == r[1] && a[3] == r[3] && a[0] <= r[2] && r[0] <= a[2];
        let down = a[0] == r[0] && a[2] == r[2] && a[1] <= r[3] && r[1] <= a[3];
        if bounds == r || across || down {
            dirty.swap_remove(i);
            r = bounds;
            i = 0;
        } else {
            i += 1;
        }
    }
    dirty.push(r);
}

/// Trim only after rasterization, preserving band origins and subpixel rounding.
/// Include the old window so its pixels disappear even if the GPU skips a frame.
fn trim_damage(areas: &mut Vec<kurbo::Rect>, old: [u32; 4], new: [u32; 4]) {
    let rect = |b: [u32; 4]| {
        let [l, t, r, b] = b.map(f64::from);
        kurbo::Rect::new(l, t, r, b)
    };
    let bounds = match (old, new) {
        ([0, 0, 0, 0], _) => rect(new),
        (_, [0, 0, 0, 0]) => rect(old),
        _ => rect(old).union(rect(new)),
    };
    areas.retain_mut(|r| {
        *r = r.intersect(bounds);
        r.width() > 0. && r.height() > 0.
    });
}

fn copy_areas(dst: &mut [u8], src: &[u8], width: u32, areas: &[kurbo::Rect]) {
    let pitch = width as usize * 4;
    for r in areas {
        let [x0, y0, x1, y1] = [r.x0, r.y0, r.x1, r.y1].map(|v| v as usize);
        if x0 == 0 && x1 == width as usize {
            let range = y0 * pitch..y1 * pitch;
            dst[range.clone()].copy_from_slice(&src[range]);
        } else {
            for y in y0..y1 {
                let range = y * pitch + x0 * 4..y * pitch + x1 * 4;
                dst[range.clone()].copy_from_slice(&src[range]);
            }
        }
    }
}

// Only two full-size buffers: the one the rasterizer writes and the immutable
// front. Publish first, then bring the old front up to date off the lock.
fn publish_pixels(
    shared: &Mutex<Shown>,
    shown: &mut Shown,
    (w, h): (u32, u32),
    pixels: &mut Vec<u8>,
    areas: &[kurbo::Rect],
) {
    let full = (shown.width, shown.height) != (w, h);
    (shown.width, shown.height) = (w, h);
    std::mem::swap(pixels, Arc::make_mut(&mut shown.pixels));
    let published = Arc::clone(&shown.pixels);
    shown.dirty.clear();
    if full {
        shown.dirty.push([0, 0, w, h]);
    } else {
        accumulate(
            &mut shown.dirty,
            areas
                .iter()
                .map(|r| [r.x0, r.y0, r.x1, r.y1].map(|v| v as u32)),
        );
    }
    {
        let mut front = shared.lock().unwrap();
        if !full && (front.width, front.height) == (w, h) {
            accumulate(&mut shown.dirty, front.dirty.drain(..));
        }
        std::mem::swap(&mut *front, shown);
    }
    // A snapshot retained outside the frame guard must remain immutable.
    // Normally the Arc is unique and the two Vec allocations just alternate.
    if let Some(old) = Arc::get_mut(&mut shown.pixels) {
        std::mem::swap(pixels, old);
    } else {
        shown.pixels = Arc::default();
    }
    (shown.width, shown.height) = (w, h);
    if full || pixels.len() != published.len() {
        pixels.clone_from(&published);
    } else {
        copy_areas(pixels, &published, w, areas);
    }
}

type Update = Box<dyn FnOnce(&mut Surface) + Send>;
pub struct Live {
    tx: Option<mpsc::SyncSender<Update>>,
    frame: Arc<Mutex<Shown>>,
    thread: Option<thread::JoinHandle<()>>,
}
impl Live {
    pub fn new(html: String, w: u32, h: u32) -> std::io::Result<Self> {
        Self::new_scaled(html, w, h, 1.0)
    }
    /// Start the document at the host's current DPI.
    pub fn new_scaled(html: String, w: u32, h: u32, scale: f64) -> std::io::Result<Self> {
        if !((scale as f32).is_finite() && scale as f32 > 0.) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "invalid device scale",
            ));
        }
        let (tx, rx) = mpsc::sync_channel::<Update>(64);
        let frame = Arc::new(Mutex::new(Shown::default()));
        let buffer = frame.clone();
        let thread = thread::Builder::new()
            .name("ui".into())
            .stack_size(8 << 20)
            .spawn(move || {
                let mut doc = Surface::embedded(&html, w, h, scale);
                let mut spare = Shown::default();
                let start = Instant::now();
                loop {
                    let tick = Instant::now();
                    doc.advance(start.elapsed());
                    doc.publish(&mut spare, &buffer);
                    let job = if doc.is_animating() {
                        match rx.recv_timeout(FRAME.saturating_sub(tick.elapsed())) {
                            Ok(job) => job,
                            Err(mpsc::RecvTimeoutError::Timeout) => continue,
                            Err(_) => break,
                        }
                    } else {
                        match rx.recv() {
                            Ok(job) => job,
                            Err(_) => break,
                        }
                    };
                    job(&mut doc);
                    for job in rx.try_iter().take(63) {
                        job(&mut doc);
                    }
                }
            })?;
        Ok(Self {
            tx: Some(tx),
            frame,
            thread: Some(thread),
        })
    }
    /// False if the queue is full or the worker has stopped.
    pub fn update(&self, f: impl FnOnce(&mut Surface) + Send + 'static) -> bool {
        self.tx
            .as_ref()
            .is_some_and(|tx| tx.try_send(Box::new(f)).is_ok())
    }
    /// Nonblocking. Returns None before the first frame or during publication.
    pub fn try_frame<T>(&self, f: impl FnOnce(&mut Shown) -> T) -> Option<T> {
        let mut frame = self.frame.try_lock().ok()?;
        (!frame.pixels.is_empty()).then(|| f(&mut frame))
    }
}
impl Drop for Live {
    fn drop(&mut self) {
        self.tx.take();
        if let Some(worker) = self.thread.take() {
            let _ = worker.join();
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn upload_bands_cover_only_changed_pixels_in_any_order() {
        let mut dirty = Vec::new();
        for area in [
            [6, 4, 12, 8],
            [0, 0, 6, 4],
            [6, 0, 12, 4],
            [6, 4, 12, 8],
            [0, 4, 6, 8],
        ] {
            add_damage(&mut dirty, area);
        }
        assert_eq!(dirty, [[0, 0, 12, 8]]);
        add_damage(&mut dirty, [0, 0, 13, 9]);
        add_damage(&mut dirty, [2, 1, 5, 6]);
        assert_eq!(dirty, [[0, 0, 13, 9]]);
        let mut seed = 41_u32;
        let mut next = || {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            seed >> 27
        };
        let fill = |mask: &mut [u64; 64], [x, y, right, bottom]: [u32; 4]| {
            for row in &mut mask[y as usize..bottom as usize] {
                *row |= ((1u64 << (right - x)) - 1) << x;
            }
        };
        for _ in 0..256 {
            dirty.clear();
            let mut reference = [0; 64];
            for _ in 0..32 {
                let (x, y) = (next(), next());
                let rect = [x, y, x + 1 + next() % 9, y + 1 + next() % 7];
                fill(&mut reference, rect);
                add_damage(&mut dirty, rect);
            }
            let mut actual = [0; 64];
            for &r in &dirty {
                fill(&mut actual, r);
            }
            assert_eq!(actual, reference);
        }
    }

    #[test]
    fn damage_includes_the_old_bounds_and_omits_empty_bands() {
        use kurbo::Rect;
        let frame = [
            Rect::new(0., 0., 60., 80.),
            Rect::new(60., 0., 120., 80.),
            Rect::new(0., 80., 120., 90.),
        ];
        let a = [3, 5, 58, 65];
        let b = [67, 1, 100, 79];
        for (old, new, expected) in [
            ([0; 4], a, vec![Rect::new(3., 5., 58., 65.)]),
            (
                a,
                b,
                vec![Rect::new(3., 1., 60., 79.), Rect::new(60., 1., 100., 79.)],
            ),
            (b, [0; 4], vec![Rect::new(67., 1., 100., 79.)]),
            ([0; 4], [0; 4], vec![]),
        ] {
            let mut dirty = frame.to_vec();
            trim_damage(&mut dirty, old, new);
            assert_eq!(dirty, expected);
        }
    }

    #[test]
    fn alternating_buffers_preserve_pending_uploads_and_retained_frames() {
        use kurbo::Rect;
        let front = Mutex::new(Shown::default());
        let mut spare = Shown::default();
        let mut pixels = Vec::new();
        let mut texture = Vec::new();
        let mut retained = None;
        // Same byte count, different strides, and back before a GPU upload.
        for (w, h) in [(81u32, 99u32), (99, 81), (81, 99), (109, 128)] {
            let mut reference = vec![0; (w * h * 4) as usize];
            pixels.clone_from(&reference);
            publish_pixels(&front, &mut spare, (w, h), &mut pixels, &[]);
            let mut pointers = [pixels.as_ptr(), front.lock().unwrap().pixels.as_ptr()];
            assert_ne!(pointers[0], pointers[1]);
            for i in 1..=90u32 {
                let (x, y) = (i * 13 % (w - 17), i * 7 % (h - 9));
                let changes = match i % 5 {
                    0 => Vec::new(),
                    1 => vec![[0, y, w, y + 9]],
                    2 => (0..129)
                        .map(|p| [p % 64, p / 64, p % 64 + 1, p / 64 + 1])
                        .collect(),
                    _ => vec![[x, y, x + 17, y + 9], [0, 0, 1, 1]],
                };
                let range = |row: u32, a: u32, b: u32| {
                    ((row * w + a) * 4) as usize..((row * w + b) * 4) as usize
                };
                let mut areas = Vec::new();
                for [l, t, r, b] in changes {
                    areas.push(Rect::new(l.into(), t.into(), r.into(), b.into()));
                    for row in t..b {
                        reference[range(row, l, r)].fill(i as u8);
                        pixels[range(row, l, r)].fill(i as u8);
                    }
                }
                publish_pixels(&front, &mut spare, (w, h), &mut pixels, &areas);
                let mut shown = front.lock().unwrap();
                assert!(pixels == reference && *shown.pixels == reference);
                assert!(spare.pixels.is_empty() && shown.dirty.len() <= 128);
                if i < 80 {
                    pointers.swap(0, 1);
                    assert_eq!([pixels.as_ptr(), shown.pixels.as_ptr()], pointers);
                }
                if i == 80 {
                    retained = Some((Arc::clone(&shown.pixels), reference.clone()));
                }
                if let Some((saved, past)) = &retained {
                    assert!(saved.as_slice() == past);
                }
                if i % 4 == 0 {
                    texture.resize(reference.len(), 0);
                    for [l, t, r, b] in std::mem::take(&mut shown.dirty) {
                        for row in t..b {
                            texture[range(row, l, r)]
                                .copy_from_slice(&shown.pixels[range(row, l, r)]);
                        }
                    }
                    assert!(texture == reference);
                }
            }
        }
    }

    #[test]
    fn skipped_frames_keep_pixels_and_damage() {
        let mut doc = Surface::new(
            "<div id='box' style='width:32px;height:20px;background:red'></div>",
            360,
            120,
        );
        let shared = Mutex::new(Shown::default());
        let mut spare = Shown::default();
        doc.publish(&mut spare, &shared);
        shared.lock().unwrap().dirty.clear();
        let id = doc.dom().q("#box").unwrap();
        for i in 1..=4 {
            doc.dom()
                .set_style(id, "margin-left", &format!("{}px", i * 70));
            doc.advance(Duration::from_millis(i * 16));
            doc.publish(&mut spare, &shared);
            assert!(spare.pixels.is_empty());
            let front = shared.lock().unwrap();
            assert_eq!(front.pixels.as_slice(), doc.pixels());
            assert!(front.dirty.iter().any(|r| r[0] <= 8 && r[2] >= 40));
        }
        doc.resize(180, 90);
        doc.advance(Duration::from_millis(96));
        doc.publish(&mut spare, &shared);
        assert_eq!(shared.lock().unwrap().dirty, [[0, 0, 180, 90]]);
        assert!(spare.pixels.is_empty());
    }
}
