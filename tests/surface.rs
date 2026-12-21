use cycles_ui::{KeyEvent, Shown, Surface};
use std::time::Duration;

const HTML: &str = r#"<html><head><style>body{display:flex;margin:0}button{width:90px;height:40px}</style></head><body><button data-action="add">Add</button><input id="name" type="text"><input type="checkbox"></body></html>"#;

#[test]
fn input_and_actions() {
    let mut ui = Surface::new(HTML, 400, 120);
    let (x, y) = ui.center_of("button").unwrap();
    ui.pointer_down(x, y);
    assert!(ui.pointer_up(390., 100.).is_none());
    ui.pointer_down(x, y);
    let id = ui.pointer_up(x, y).unwrap();
    assert_eq!(ui.dom().attr(id, "data-action").as_deref(), Some("add"));
    ui.key(
        &KeyEvent {
            key: "Tab".into(),
            ..Default::default()
        },
        true,
    );
    let field = ui.dom().q("#name").unwrap();
    assert_eq!(ui.dom().focused(), Some(field));
    ui.key(
        &KeyEvent {
            key: "я".into(),
            ..Default::default()
        },
        true,
    );
    assert_eq!(ui.dom().input_value(field), "я");
    let (x, y) = ui.center_of("input[type=checkbox]").unwrap();
    ui.pointer_down(x, y);
    let id = ui.pointer_up(x, y).unwrap();
    assert!(ui.dom().has_attr(id, "checked"));
}

#[test]
fn redraw_and_resize() {
    let mut ui = Surface::new(HTML, 400, 120);
    let mut frame = Shown::default();
    ui.present(&mut frame);
    assert_eq!(frame.pixels.len(), 400 * 120 * 4);
    assert!(frame.pixels.iter().any(|&v| v != 0));
    frame.dirty.clear();
    let button = ui.dom().q("button").unwrap();
    ui.dom().set_text(button, "Changed");
    ui.advance(Duration::from_millis(16));
    ui.present(&mut frame);
    assert!(!frame.dirty.is_empty());
    assert_eq!(frame.pixels, ui.pixels());
    ui.resize(512, 256);
    ui.advance(Duration::from_millis(32));
    ui.present(&mut frame);
    assert_eq!(frame.dirty, [[0, 0, 512, 256]]);
}

#[test]
fn recycled_bands_match_a_fresh_surface() {
    let markup = |left| {
        format!(
            "<style>body{{margin:0}}section{{width:620px;height:370px;overflow:hidden;border-radius:22px;opacity:.8}}div{{background:#c82876;width:270px;height:355px;margin-left:{left}px}}</style><section><div></div></section>"
        )
    };
    let mut surface = Surface::new(&markup(0), 640, 384);
    surface.draw();
    let id = surface.dom().q("div").unwrap();
    for (i, (width, height, left)) in [
        (640, 384, 145),
        (523, 269, 418),
        (823, 510, 20),
        (640, 384, 0),
    ]
    .into_iter()
    .enumerate()
    {
        surface.resize(width, height);
        surface
            .dom()
            .set_style(id, "margin-left", &format!("{left}px"));
        surface.advance(Duration::from_millis(16 * (i + 1) as u64));
        surface.draw();
        let mut clean = Surface::new(&markup(left), width, height);
        clean.draw();
        assert!(clean.pixels().iter().any(|&v| v != 0));
        assert!(
            surface.pixels() == clean.pixels(),
            "mismatch at {width}x{height}, left={left}"
        );
    }
}
