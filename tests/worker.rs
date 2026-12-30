use cycles_ui::live::Live;
use std::{sync::mpsc, time::Duration};

#[test]
fn publish_before_handling_updates() {
    let ui = Live::new("<button>Start</button>".into(), 320, 200).unwrap();
    let (tx, rx) = mpsc::channel();
    let (ack, resume) = mpsc::channel();
    assert!(ui.update(move |surface| {
        tx.send(surface.center_of("button")).unwrap();
        let _ = resume.recv_timeout(Duration::from_secs(5));
    }));
    assert!(rx.recv_timeout(Duration::from_secs(10)).unwrap().is_some());
    assert_eq!(ui.try_frame(|f| f.pixels.len()), Some(320 * 200 * 4));
    ack.send(()).unwrap();
}

#[test]
fn worker_starts_at_requested_scale_and_retains_the_previous_image() {
    assert!(Live::new_scaled(String::new(), 320, 200, f64::NAN).is_err());
    let ui = Live::new_scaled(
        "<style>body{margin:0}</style><div style='width:32px;height:16px;background:red'></div>"
            .into(),
        320,
        200,
        1.5,
    )
    .unwrap();
    let (tx, rx) = mpsc::channel();
    let (resume, ack) = mpsc::channel();
    assert!(ui.update(move |s| {
        tx.send(s.scale()).unwrap();
        ack.recv_timeout(Duration::from_secs(5)).unwrap();
        let id = s.dom().q("div").unwrap();
        s.dom().set_style(id, "background", "blue");
    }));
    assert_eq!(rx.recv_timeout(Duration::from_secs(10)).unwrap(), 1.5);
    let saved = ui.try_frame(|f| f.pixels.clone()).unwrap();
    let at = (10 * 320 + 40) * 4;
    assert_eq!(&saved[at..at + 4], &[255, 0, 0, 255]);
    resume.send(()).unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while ui.try_frame(|f| f.pixels[at + 2]) != Some(255) {
        assert!(std::time::Instant::now() < deadline);
        std::thread::yield_now();
    }
    assert_eq!(&saved[at..at + 4], &[255, 0, 0, 255]);
}
