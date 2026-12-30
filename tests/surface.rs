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
    assert_eq!(frame.pixels.as_slice(), ui.pixels());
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

#[test]
fn device_scale_applies_to_glass_and_keeps_css_hit_coordinates() {
    let html = r#"<style>
        body { margin:0 }
        button { position:absolute; left:32px; top:24px; width:144px; height:56px;
            padding:0; margin:0; box-sizing:border-box; border:0; border-radius:12px;
            backdrop-filter:blur(8px); background:#369 }
    </style><button id="apply">Apply</button>"#;
    let mut surface = Surface::embedded(html, 400, 220, 1.25);
    for (i, scale) in [1.25, 1.5, 1.75, 1.0].into_iter().enumerate() {
        if i != 0 {
            surface.resize_scaled(400, 220, scale);
        }
        surface.advance(Duration::from_millis(i as u64 * 16));
        assert_eq!(surface.size(), (400, 220));
        assert_eq!(surface.scale(), scale);
        let id = surface.dom().q("#apply").unwrap();
        let (x, y) = surface.center_of("#apply").unwrap();
        assert!(
            (x - 104.).abs() < 1. && (y - 52.).abs() < 1.,
            "scale {scale}: {x}, {y}"
        );
        surface.pointer_down(x, y);
        assert_eq!(surface.pointer_up(x, y), Some(id));
        let frame = surface.draw();
        assert_eq!(surface.pixels().len(), 400 * 220 * 4);
        assert_eq!(frame.backdrops.len(), 1);
        let glass = &frame.backdrops[0];
        assert!(
            (glass.bounds.width() - 144. * scale).abs() <= 1.,
            "{scale}: {glass:?}"
        );
        assert!(
            (glass.radius - 12. * scale).abs() <= 1.,
            "{scale}: {glass:?}"
        );
        assert!(
            (f64::from(glass.sigma) - 8. * scale).abs() < 0.01,
            "{scale}: {glass:?}"
        );
    }
    surface.resize_scaled(600, 330, 1.5);
    surface.resize(720, 440);
    assert_eq!(surface.scale(), 1.5);
}

#[test]
fn retained_pixels_survive_moves_clear_and_skipped_uploads() {
    let mut surface = Surface::new(
        "<style>body{margin:0}canvas{display:block;width:40px;height:40px}</style><canvas></canvas>",
        432,
        160,
    );
    let id = surface.dom().q("canvas").unwrap();
    let image = std::sync::Arc::new([221, 12, 4, 255].repeat(40 * 40));
    surface.dom().set_picture(id, 40, 40, image.clone());
    surface.advance(Duration::from_millis(16));
    let mut frame = Shown::default();
    surface.present(&mut frame);
    let saved = frame.pixels.clone();
    let at = (20 * 432 + 20) * 4;
    assert_eq!(&saved[at..at + 4], &[221, 12, 4, 255]);
    let mut texture = saved.as_ref().clone();
    frame.dirty.clear();
    for (i, left) in [150, 302].into_iter().enumerate() {
        surface
            .dom()
            .set_style(id, "margin-left", &format!("{left}px"));
        surface.advance(Duration::from_millis(32 + i as u64 * 16));
        surface.present(&mut frame);
        assert_eq!(frame.pixels.as_slice(), surface.pixels());
    }
    surface.dom().clear_picture(id);
    surface.advance(Duration::from_millis(64));
    surface.present(&mut frame);
    for [left, top, right, bottom] in frame.dirty.drain(..) {
        for y in top..bottom {
            let range = ((y * 432 + left) * 4) as usize..((y * 432 + right) * 4) as usize;
            texture[range.clone()].copy_from_slice(&frame.pixels[range]);
        }
    }
    assert!(texture.iter().all(|&b| b == 0));
    assert_eq!(texture, surface.pixels());
    assert_eq!(&saved[at..at + 4], &[221, 12, 4, 255]);
}

#[test]
fn scoped_queries_and_label_edits_track_the_current_document() {
    let mut surface = Surface::new(
        r#"<span id="label">outside</span><section id="pane"><b id="name">one</b><span id="label">inside</span><select><option>First</option><option value="two">Second</option></select></section>"#,
        600,
        240,
    );
    let mut dom = surface.dom();
    let pane = dom.q("#pane").unwrap();
    assert_eq!(dom.text(dom.q("#label").unwrap()), "outside");
    let label = dom.q_in(pane, "#label").unwrap();
    assert_eq!(dom.text(label), "inside");
    let name = dom.q_in(pane, "#name").unwrap();
    let child = dom.doc.get_node(name).unwrap().children[0];
    dom.set_text(name, "<two>");
    assert_eq!(dom.doc.get_node(name).unwrap().children[0], child);
    assert_eq!(dom.text(name), "<two>");
    let select = dom.q_in(pane, "select").unwrap();
    dom.set_select_index(select, 1);
    assert_eq!(dom.select_value(select), "two");
    dom.set_html(pane, "<span id='other'>new</span>");
    assert!(dom.q("#name").is_none());
    assert!(dom.q_in(pane, "#label").is_none());
    assert_eq!(dom.q("#other"), dom.q_in(pane, "span"));
}
