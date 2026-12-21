//! Mouse wheel scrolling as Chromium does it on Windows: 100 px a notch, the
//! nearest scrollable box that can still move, eased over 200 ms (less for
//! long jumps); a notch during the animation extends it.

use std::time::Duration;

use blitz_dom::NodeId;

use crate::dom::Dom;

/// One notch, CSS pixels.
const NOTCH: f64 = 100.0;

#[derive(Default)]
pub struct Wheel {
    run: Option<Run>,
}

struct Run {
    pane: NodeId,
    from: f64,
    to: f64,
    start: Duration,
    length: Duration,
}

/// cubic-bezier(.42, 0, .58, 1), the ease-in-out of Chromium's scroll curve.
fn ease(t: f64) -> f64 {
    let bez = |u: f64, a: f64, b: f64| {
        3.0 * (1.0 - u) * (1.0 - u) * u * a + 3.0 * (1.0 - u) * u * u * b + u * u * u
    };
    let (mut lo, mut hi) = (0.0, 1.0);
    for _ in 0..24 {
        let mid = (lo + hi) / 2.0;
        if bez(mid, 0.42, 0.58) < t {
            lo = mid
        } else {
            hi = mid
        }
    }
    bez((lo + hi) / 2.0, 0.0, 1.0)
}

/// Chromium's INVERSE_DELTA duration: 12 frames of 1/60 s up to 120 px,
/// 6 frames from 480 px.
fn length(delta: f64) -> Duration {
    let frames = 12.0 - 6.0 * ((delta.abs() - 120.0) / 360.0).clamp(0.0, 1.0);
    Duration::from_secs_f64(frames / 60.0)
}

impl Wheel {
    pub fn active(&self) -> bool {
        self.run.is_some()
    }

    /// `notches` > 0 scrolls up, over the element `under` the pointer.
    pub fn turn(
        &mut self,
        dom: &mut Dom,
        under: NodeId,
        notches: f64,
        now: Duration,
        smooth: bool,
    ) {
        let delta = -notches * NOTCH;
        // An animation under the pointer takes the new notch while it can move.
        if let Some(run) = &self.run
            && dom.contains(run.pane, under)
            && let Some((top, height, client)) = dom.scroll_metrics(run.pane)
        {
            let to = (run.to + delta).clamp(0.0, (height - client).max(0.0));
            if to != run.to {
                self.run = Some(Run {
                    pane: run.pane,
                    from: top,
                    to,
                    start: now,
                    length: length(to - top),
                });
            }
            return;
        }
        let mut node = Some(under);
        while let Some(pane) = node {
            node = dom.parent(pane);
            if !matches!(
                dom.doc.resolved_style_value(pane, "overflow-y").as_str(),
                "auto" | "scroll"
            ) {
                continue;
            }
            let Some((top, height, client)) = dom.scroll_metrics(pane) else {
                continue;
            };
            let to = (top + delta).clamp(0.0, (height - client).max(0.0));
            if (to - top).abs() < 0.5 {
                continue;
            }
            if smooth {
                self.run = Some(Run {
                    pane,
                    from: top,
                    to,
                    start: now,
                    length: length(to - top),
                });
            } else {
                dom.scroll_to(pane, to);
            }
            return;
        }
    }

    /// Shift + wheel: the same distance sideways.
    pub fn turn_sideways(&mut self, dom: &mut Dom, under: NodeId, notches: f64) {
        let mut node = Some(under);
        while let Some(pane) = node {
            node = dom.parent(pane);
            let scrolls = matches!(
                dom.doc.resolved_style_value(pane, "overflow-x").as_str(),
                "auto" | "scroll"
            );
            if scrolls && dom.scroll_by(pane, -notches * NOTCH, true) {
                return;
            }
        }
    }

    /// Move the animated box to its place at `now`.
    pub fn tick(&mut self, dom: &mut Dom, now: Duration) {
        let Some(run) = &self.run else { return };
        if dom.doc.get_node(run.pane).is_none() {
            self.run = None;
            return;
        }
        let t = now.saturating_sub(run.start).as_secs_f64() / run.length.as_secs_f64();
        dom.scroll_to(
            run.pane,
            if t >= 1.0 {
                run.to
            } else {
                (run.from + (run.to - run.from) * ease(t)).round()
            },
        );
        if t >= 1.0 {
            self.run = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn curve() {
        assert!(
            ease(0.0) < 1e-6 && (ease(1.0) - 1.0).abs() < 1e-6 && (ease(0.5) - 0.5).abs() < 1e-6
        );
        assert!(ease(0.25) < 0.25 && ease(0.75) > 0.75);
        assert_eq!(length(100.0), Duration::from_millis(200));
        assert_eq!(length(-600.0), Duration::from_millis(100));
    }
}
