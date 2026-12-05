//! Workspace notifications are registered on main; callbacks only enqueue
//! Rust values. No AppKit, Core lock, or UI re-entry from notification blocks.
use crate::state::{dispatch_main, MainCmd};
use block2::RcBlock;
use objc2::{msg_send, MainThreadMarker};
use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2_app_kit::{NSWorkspace, NSWorkspaceWillSleepNotification, NSWorkspaceDidWakeNotification,
    NSWorkspaceScreensDidSleepNotification, NSWorkspaceScreensDidWakeNotification,
    NSWorkspaceSessionDidResignActiveNotification, NSWorkspaceSessionDidBecomeActiveNotification,
    NSWorkspaceActiveSpaceDidChangeNotification};
use objc2_foundation::NSObject;

#[derive(Clone, Copy, Debug)]
pub enum Event {
    Sleep(bool),
    ScreensSleep(bool),
    SessionInactive(bool),
    Space,
}

pub fn install(_mtm: MainThreadMarker) {
    unsafe {
        let workspace = NSWorkspace::sharedWorkspace();
        let center: Retained<AnyObject> = msg_send![&workspace, notificationCenter];
        for (name, event) in [
            (NSWorkspaceWillSleepNotification, Event::Sleep(true)),
            (NSWorkspaceDidWakeNotification, Event::Sleep(false)),
            (NSWorkspaceScreensDidSleepNotification, Event::ScreensSleep(true)),
            (NSWorkspaceScreensDidWakeNotification, Event::ScreensSleep(false)),
            (NSWorkspaceSessionDidResignActiveNotification, Event::SessionInactive(true)),
            (NSWorkspaceSessionDidBecomeActiveNotification, Event::SessionInactive(false)),
            (NSWorkspaceActiveSpaceDidChangeNotification, Event::Space),
        ] {
            let block = RcBlock::new(move |_note: std::ptr::NonNull<AnyObject>| {
                if std::panic::catch_unwind(|| dispatch_main(MainCmd::Lifecycle(event))).is_err() {
                    crate::util::log("workspace notification callback failed");
                }
            });
            // Observers live for the application lifetime. The center owns the
            // copied block; retain the token for that same lifetime.
            let observer: Retained<AnyObject> = msg_send![&center,
                addObserverForName: name,
                object: None::<&NSObject>, queue: None::<&NSObject>, usingBlock: &*block];
            let _ = Retained::into_raw(observer);
        }
    }
}

/// Independent reasons: display wake must not override a sleeping system or
/// inactive session. Duplicate notifications coalesce into one recovery pass.
#[derive(Default)]
pub struct Suspension(u8);
impl Suspension {
    pub fn update(&mut self, event: Event) -> bool {
        let (bit, on) = match event {
            Event::Sleep(on) => (1, on),
            Event::ScreensSleep(on) => (2, on),
            Event::SessionInactive(on) => (4, on),
            Event::Space => return false,
        };
        let old = self.0;
        if on { self.0 |= bit } else { self.0 &= !bit }
        old != self.0
    }
    pub fn paused(&self) -> bool { self.0 != 0 }
}

/// Accept a changed snapshot only after observing it unchanged for a quiet
/// interval. This also works for an empty desktop; emptiness isn't an error.
pub struct StableSet {
    candidate: Vec<u32>,
    since: std::time::Instant,
}
impl StableSet {
    pub fn new(now: std::time::Instant) -> Self { Self { candidate: Vec::new(), since: now } }
    pub fn observe(&mut self, ids: &[u32], now: std::time::Instant) -> bool {
        if self.candidate != ids {
            self.candidate = ids.to_vec();
            self.since = now;
            return false;
        }
        now.duration_since(self.since) >= std::time::Duration::from_millis(250)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};
    #[test]
    fn overlapping_sleep_reasons_and_duplicate_notifications() {
        let mut s = Suspension::default();
        assert!(s.update(Event::Sleep(true)));
        assert!(s.update(Event::ScreensSleep(true)));
        assert!(!s.update(Event::ScreensSleep(true)));
        s.update(Event::ScreensSleep(false));
        assert!(s.paused());
        s.update(Event::SessionInactive(true));
        s.update(Event::Sleep(false));
        assert!(s.paused());
        s.update(Event::SessionInactive(false));
        assert!(!s.paused());
    }
    #[test]
    fn transient_and_empty_desktops_settle() {
        let t = Instant::now();
        let mut s = StableSet::new(t);
        assert!(!s.observe(&[1], t));
        assert!(!s.observe(&[1, 2], t + Duration::from_millis(100)));
        assert!(!s.observe(&[2], t + Duration::from_millis(200)));
        assert!(s.observe(&[2], t + Duration::from_millis(500)));
        assert!(!s.observe(&[], t + Duration::from_millis(600)));
        assert!(s.observe(&[], t + Duration::from_millis(900)));
    }
}
