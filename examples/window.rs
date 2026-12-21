//! A minimal Win32 host. Render through GDI so the example needs no GPU setup.
use cycles_ui::{KeyEvent, NodeId, Surface};
use std::{cell::RefCell, ptr::null_mut, time::Instant};
use windows_sys::{
    Win32::{
        Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM},
        Graphics::Gdi::*,
        System::LibraryLoader::GetModuleHandleW,
        UI::{Input::KeyboardAndMouse::*, WindowsAndMessaging::*},
    },
    core::w,
};

struct App {
    ui: Surface,
    start: Instant,
}
thread_local! {static APP:RefCell<Option<App>>=RefCell::new(Some(App{
    ui:Surface::new(include_str!("window.html"),480,300),start:Instant::now()
}));}

fn action(ui: &mut Surface, id: NodeId) {
    let mut dom = ui.dom();
    if dom.attr(id, "data-action").as_deref() == Some("greet") {
        let name = dom.input_value(dom.q("#name").unwrap());
        let result = dom.q("#result").unwrap();
        dom.set_text(
            result,
            &format!(
                "Hello, {}!",
                if name.trim().is_empty() {
                    "world"
                } else {
                    name.trim()
                }
            ),
        );
    }
}

unsafe extern "system" fn window(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    unsafe {
        match msg {
            WM_DESTROY => {
                // Join raster threads before Windows tears down thread-local state.
                APP.with(|app| drop(app.take()));
                PostQuitMessage(0);
                return 0;
            }
            WM_ERASEBKGND => return 1,
            WM_PAINT | WM_MOUSEMOVE | WM_LBUTTONDOWN | WM_LBUTTONUP | WM_KEYDOWN | WM_CHAR
            | WM_KILLFOCUS | WM_TIMER | WM_SIZE => {}
            _ => return DefWindowProcW(hwnd, msg, wp, lp),
        }
        APP.with(|app| {
            let Ok(mut state) = app.try_borrow_mut() else {
                return;
            };
            let Some(App { ui, start }) = state.as_mut() else {
                return;
            };
            let (x, y) = (lp as i16 as f32, (lp >> 16) as i16 as f32);
            let triggered = match msg {
                WM_PAINT => {
                    let mut ps: PAINTSTRUCT = std::mem::zeroed();
                    let dc = BeginPaint(hwnd, &mut ps);
                    let mut rect = RECT::default();
                    GetClientRect(hwnd, &mut rect);
                    let (w, h) = (rect.right, rect.bottom);
                    if w > 0 && h > 0 {
                        ui.advance(start.elapsed());
                        ui.draw();
                        let mut pixels = ui.pixels().to_vec();
                        for px in pixels.chunks_exact_mut(4) {
                            px.swap(0, 2);
                        }
                        let mut info = BITMAPINFO::default();
                        info.bmiHeader = BITMAPINFOHEADER {
                            biSize: size_of::<BITMAPINFOHEADER>() as u32,
                            biWidth: w,
                            biHeight: -h,
                            biPlanes: 1,
                            biBitCount: 32,
                            ..Default::default()
                        };
                        StretchDIBits(
                            dc,
                            0,
                            0,
                            w,
                            h,
                            0,
                            0,
                            w,
                            h,
                            pixels.as_ptr().cast(),
                            &info,
                            DIB_RGB_COLORS,
                            SRCCOPY,
                        );
                    }
                    EndPaint(hwnd, &ps);
                    return;
                }
                WM_SIZE => {
                    ui.resize((lp as u16 as u32).max(1), ((lp >> 16) as u16 as u32).max(1));
                    None
                }
                WM_TIMER if !ui.is_animating() => return,
                WM_KILLFOCUS => {
                    ui.blur();
                    None
                }
                WM_MOUSEMOVE => ui.pointer_move(x, y),
                WM_LBUTTONDOWN => {
                    ui.pointer_down(x, y);
                    None
                }
                WM_LBUTTONUP => ui.pointer_up(x, y),
                WM_CHAR if wp >= 32 => {
                    let Some(c) = char::from_u32(wp as u32) else {
                        return;
                    };
                    ui.key(
                        &KeyEvent {
                            key: c.to_string(),
                            ..Default::default()
                        },
                        true,
                    )
                }
                WM_KEYDOWN => {
                    let ctrl = GetKeyState(VK_CONTROL as i32) < 0;
                    let shift = GetKeyState(VK_SHIFT as i32) < 0;
                    let key = match wp as u16 {
                        VK_TAB | VK_BACK | VK_DELETE | VK_LEFT | VK_RIGHT | VK_HOME | VK_END
                        | VK_RETURN => cycles_ui::keys::name(wp as i32),
                        65..=90 if ctrl => (wp as u8 as char).to_ascii_lowercase().to_string(),
                        _ => return,
                    };
                    ui.key(
                        &KeyEvent {
                            key,
                            ctrl,
                            shift,
                            ..Default::default()
                        },
                        true,
                    )
                }
                _ => None,
            };
            if let Some(id) = triggered {
                action(ui, id);
            }
            InvalidateRect(hwnd, null_mut(), 0);
        });
        0
    }
}

fn main() {
    unsafe {
        let class = WNDCLASSW {
            lpfnWndProc: Some(window),
            hInstance: GetModuleHandleW(null_mut()),
            hCursor: LoadCursorW(null_mut(), IDC_ARROW),
            lpszClassName: w!("CyclesUiDemo"),
            ..Default::default()
        };
        assert_ne!(RegisterClassW(&class), 0);
        let hwnd = CreateWindowExW(
            0,
            class.lpszClassName,
            w!("HTML example"),
            WS_OVERLAPPEDWINDOW,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            480,
            330,
            null_mut(),
            null_mut(),
            class.hInstance,
            null_mut(),
        );
        assert!(!hwnd.is_null());
        if std::env::args().any(|a| a == "--smoke") {
            APP.with(|app| {
                let mut app = app.borrow_mut();
                let App { ui, start } = app.as_mut().unwrap();
                let (x, y) = ui.center_of("#name").unwrap();
                ui.pointer_down(x, y);
                ui.pointer_up(x, y);
                ui.key(
                    &KeyEvent {
                        key: "A".into(),
                        ..Default::default()
                    },
                    true,
                );
                let (x, y) = ui.center_of("button").unwrap();
                ui.pointer_down(x, y);
                let button = ui.pointer_up(x, y).unwrap();
                action(ui, button);
                let result = ui.dom().q("#result").unwrap();
                assert_eq!(ui.dom().text(result), "Hello, A!");
                ui.advance(start.elapsed());
                ui.draw();
                assert!(!ui.pixels().is_empty());
            });
            DestroyWindow(hwnd);
            return;
        }
        SetTimer(hwnd, 1, 16, None);
        ShowWindow(hwnd, SW_SHOW);
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}
