//! Where the mouse is over a captured display, and when it was last pressed.
//!
//! Both come from questions any process may ask: neither needs Input
//! Monitoring, Accessibility or Screen Recording, and neither can prompt
//! (unlike an event tap, which would also see what is typed).

use std::sync::Mutex;
use std::time::{Duration, Instant};

use isocast_engine::Time;
use isocast_engine::zoom::{PointerReader, PointerReading, PointerSample};
use objc2_core_foundation::CGRect;
use objc2_core_graphics::{
    CGDirectDisplayID, CGDisplayBounds, CGEvent, CGEventSource, CGEventSourceStateID, CGEventType,
};

/// How often a display is asked where it is: it seldom moves, and the
/// window server can take milliseconds to say.
const BOUNDS_EVERY: Duration = Duration::from_millis(500);

/// Reads the pointer over `display`.
pub(crate) fn reader(display: CGDirectDisplayID) -> PointerReader {
    let bounds = Mutex::new(None::<(Instant, CGRect)>);
    Box::new(move |clicks| {
        let bounds = {
            let mut known = bounds.lock().unwrap_or_else(|p| p.into_inner());
            match *known {
                Some((at, bounds)) if at.elapsed() < BOUNDS_EVERY => bounds,
                _ => {
                    let bounds = CGDisplayBounds(display);
                    *known = Some((Instant::now(), bounds));
                    bounds
                }
            }
        };
        let event = CGEvent::new(None);
        let at = crate::host_time();
        let position = event.and_then(|event| {
            // A display that is gone has no size.
            if !bounds.size.width.is_finite()
                || !bounds.size.height.is_finite()
                || bounds.size.width <= 0.0
                || bounds.size.height <= 0.0
            {
                return None;
            }
            let pointer = CGEvent::location(Some(&event));
            let across = (pointer.x - bounds.origin.x) / bounds.size.width;
            let down = (pointer.y - bounds.origin.y) / bounds.size.height;
            let on = |v: f64| (0.0..1.0).contains(&v);
            (on(across) && on(down)).then_some([across, down])
        });
        let clicked = clicks.then(|| {
            let state = CGEventSourceStateID::CombinedSessionState;
            let since = |button| CGEventSource::seconds_since_last_event_type(state, button);
            let left = click_time(at, since(CGEventType::LeftMouseDown));
            let right = click_time(at, since(CGEventType::RightMouseDown));
            left.max(right)
        });
        PointerReading {
            sample: PointerSample { at, position },
            clicked: clicked.flatten(),
        }
    })
}

/// Convert `CGEventSourceSecondsSinceLastEventType` to a host-clock click
/// time, rejecting negative, non-finite, overflowing or pre-boot values.
pub(crate) fn click_time(at: Time, since_secs: f64) -> Option<Time> {
    let since = Duration::try_from_secs_f64(since_secs).ok()?;
    let ns = i64::try_from(since.as_nanos()).ok()?;
    let clicked = at.as_nanos().checked_sub(ns)?;
    (clicked > 0).then(|| Time::from_nanos(clicked))
}
