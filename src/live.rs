//! Optional document worker. A single shared frame accumulates unconsumed damage.
use crate::{Surface, compose::Backdrop};
use std::{
    sync::{Arc, Mutex, mpsc},
    thread,
    time::{Duration, Instant},
};

#[derive(Default)]
pub struct Shown {
    pub width: u32,
    pub height: u32,
    pub pixels: Vec<u8>,
    pub dirty: Vec<[u32; 4]>,
    pub backdrops: Vec<Backdrop>,
}

impl Surface {
    pub fn present(&mut self, out: &mut Shown) {
        let frame = self.draw();
        let (w, h) = (self.width, self.height);
        out.backdrops = frame.backdrops;
        if (w, h) != (out.width, out.height)
            || out.pixels.len() != self.pixels().len()
            || out.dirty.len() + frame.dirty.len() > 128
        {
            out.width = w;
            out.height = h;
            out.pixels.clear();
            out.pixels.extend_from_slice(self.pixels());
            out.dirty = vec![[0, 0, w, h]];
            return;
        }
        for r in frame.dirty {
            let [x, y, right, bottom] = [r.x0, r.y0, r.x1, r.y1].map(|v| v as u32);
            self.copy_patch(out, [x, y, right, bottom]);
            out.dirty.push([x, y, right, bottom]);
        }
    }
    fn copy_patch(&self, out: &mut Shown, [x, y, right, bottom]: [u32; 4]) {
        for row in y..bottom {
            let start = ((row * self.width + x) * 4) as usize;
            let end = ((row * self.width + right) * 4) as usize;
            out.pixels[start..end].copy_from_slice(&self.pixels()[start..end]);
        }
    }

    // Both buffers begin each frame with the same pixels. Only swap ownership
    // and merge the consumer's pending damage under the publication lock.
    fn publish(&mut self, back: &mut Shown, shared: &Mutex<Shown>) {
        self.present(back);
        let changed = back.dirty.clone();
        {
            let mut front = shared.lock().unwrap();
            if (front.width, front.height) == (back.width, back.height) {
                if front.dirty.len() + back.dirty.len() > 128 {
                    back.dirty.clear();
                    back.dirty.push([0, 0, self.width, self.height]);
                } else if !front.dirty.is_empty() {
                    back.dirty.append(&mut front.dirty);
                }
            }
            std::mem::swap(&mut *front, back);
        }
        back.dirty.clear();
        back.width = self.width;
        back.height = self.height;
        back.pixels.resize(self.pixels().len(), 0);
        for rect in changed {
            self.copy_patch(back, rect);
        }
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
        let (tx, rx) = mpsc::sync_channel::<Update>(64);
        let frame = Arc::new(Mutex::new(Shown::default()));
        let buffer = frame.clone();
        let thread = thread::Builder::new().name("ui".into()).spawn(move || {
            let mut doc = Surface::new(&html, w, h);
            let mut spare = Shown::default();
            let start = Instant::now();
            loop {
                let tick = Instant::now();
                doc.advance(start.elapsed());
                doc.publish(&mut spare, &buffer);
                let job = if doc.is_animating() {
                    match rx.recv_timeout(Duration::from_millis(16).saturating_sub(tick.elapsed()))
                    {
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
            assert_eq!(spare.pixels, doc.pixels());
            let front = shared.lock().unwrap();
            assert_eq!(front.pixels, doc.pixels());
            assert!(front.dirty.iter().any(|r| r[0] == 0));
        }
        doc.resize(180, 90);
        doc.advance(Duration::from_millis(96));
        doc.publish(&mut spare, &shared);
        assert_eq!(shared.lock().unwrap().dirty, [[0, 0, 180, 90]]);
        assert_eq!(spare.pixels, doc.pixels());
    }
}
