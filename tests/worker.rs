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
