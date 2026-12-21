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
            out.pixels = self.pixels().to_vec();
            out.dirty = vec![[0, 0, w, h]];
            return;
        }
        for r in frame.dirty {
            let [x, y, right, bottom] = [r.x0, r.y0, r.x1, r.y1].map(|v| v as u32);
            for row in y..bottom {
                let start = ((row * w + x) * 4) as usize;
                let end = ((row * w + right) * 4) as usize;
                out.pixels[start..end].copy_from_slice(&self.pixels()[start..end]);
            }
            out.dirty.push([x, y, right, bottom]);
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
            let start = Instant::now();
            loop {
                doc.advance(start.elapsed());
                doc.present(&mut buffer.lock().unwrap());
                let job = if doc.is_animating() {
                    match rx.recv_timeout(Duration::from_millis(16)) {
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
    /// Nonblocking. Returns None before the first frame or while the worker is drawing.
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
