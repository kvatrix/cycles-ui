//! Private clipboard by default. Windows clipboard access is opt-in.

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use blitz_traits::shell::{ClipboardError, ShellProvider};

#[derive(Default)]
pub struct Clipboard {
    system: AtomicBool,
    own: Mutex<String>,
}

impl Clipboard {
    /// Use the Windows clipboard from now on.
    pub fn use_system(&self) {
        self.system.store(true, Ordering::Relaxed);
    }

    pub fn get(&self) -> String {
        if self.system.load(Ordering::Relaxed) {
            return system::get().unwrap_or_default();
        }
        self.own.lock().map(|t| t.clone()).unwrap_or_default()
    }

    pub fn set(&self, text: &str) -> bool {
        if self.system.load(Ordering::Relaxed) {
            return system::set(text).is_some();
        }
        self.own.lock().map(|mut t| *t = text.to_string()).is_ok()
    }
}

impl ShellProvider for Clipboard {
    fn set_clipboard_text(&self, text: String) -> Result<(), ClipboardError> {
        if self.set(&text) {
            Ok(())
        } else {
            Err(ClipboardError)
        }
    }
}

mod system {
    use windows::Win32::Foundation::{GlobalFree, HANDLE, HGLOBAL};
    use windows::Win32::System::DataExchange::{
        CloseClipboard, EmptyClipboard, GetClipboardData, OpenClipboard, SetClipboardData,
    };
    use windows::Win32::System::Memory::{
        GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock,
    };

    const UNICODE: u32 = 13;

    /// Closes the clipboard again.
    struct Open;

    impl Open {
        fn new() -> Option<Open> {
            // Another program may hold it for a moment.
            for _ in 0..5 {
                // SAFETY: no window owns the clipboard data this way.
                if unsafe { OpenClipboard(None) }.is_ok() {
                    return Some(Open);
                }
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            None
        }
    }

    impl Drop for Open {
        fn drop(&mut self) {
            // SAFETY: opened by `new`.
            let _ = unsafe { CloseClipboard() };
        }
    }

    pub fn get() -> Option<String> {
        let _open = Open::new()?;
        // SAFETY: the handle stays valid while the clipboard is open; the text
        // is read within the size of its block.
        unsafe {
            let data = HGLOBAL(GetClipboardData(UNICODE).ok()?.0);
            let from = GlobalLock(data) as *const u16;
            if from.is_null() {
                return None;
            }
            let all = std::slice::from_raw_parts(from, GlobalSize(data) / 2);
            let text = String::from_utf16_lossy(all.split(|&c| c == 0).next().unwrap_or(&[]));
            let _ = GlobalUnlock(data);
            Some(text)
        }
    }

    pub fn set(text: &str) -> Option<()> {
        // Windows text has CR LF line ends.
        let wide: Vec<u16> = text
            .replace("\r\n", "\n")
            .replace('\n', "\r\n")
            .encode_utf16()
            .chain([0])
            .collect();
        let _open = Open::new()?;
        // SAFETY: the block is as large as the text copied into it; Windows
        // owns it once SetClipboardData takes it.
        unsafe {
            EmptyClipboard().ok()?;
            let data = GlobalAlloc(GMEM_MOVEABLE, wide.len() * 2).ok()?;
            let to = GlobalLock(data) as *mut u16;
            if to.is_null() {
                let _ = GlobalFree(Some(data));
                return None;
            }
            std::ptr::copy_nonoverlapping(wide.as_ptr(), to, wide.len());
            let _ = GlobalUnlock(data);
            if SetClipboardData(UNICODE, Some(HANDLE(data.0))).is_err() {
                let _ = GlobalFree(Some(data));
                return None;
            }
        }
        Some(())
    }
}
