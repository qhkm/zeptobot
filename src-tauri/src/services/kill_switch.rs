//! Press Esc twice to stop the running task, from any app.
//!
//! A listen-only event tap watches key presses system-wide. It never blocks
//! or changes them: Esc still reaches the app in front. Key presses that
//! ZeptoBot posts itself (the agent's own `press_key escape`) are ignored,
//! so the agent can't stop itself.

use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

/// Two presses closer together than this count as a double press.
pub const WINDOW: Duration = Duration::from_millis(600);

/// Detects two presses within [`WINDOW`].
#[derive(Default)]
pub struct DoublePress {
    last: Option<Instant>,
}

impl DoublePress {
    /// Record a press at `now`; true if it completes a double press.
    pub fn press(&mut self, now: Instant) -> bool {
        match self.last.take() {
            Some(prev) if now.duration_since(prev) <= WINDOW => true,
            _ => {
                self.last = Some(now);
                false
            }
        }
    }
}

/// Cancel the running task, if there is one. Returns whether one was running.
pub fn stop_current(cancel: &Mutex<Option<CancellationToken>>) -> bool {
    match cancel.blocking_lock().as_ref() {
        Some(token) if !token.is_cancelled() => {
            token.cancel();
            true
        }
        _ => false,
    }
}

/// macOS key code for Esc (`kVK_Escape`).
pub const ESCAPE: i64 = 53;

/// Start watching for Esc twice. A stopped task ends the same way as one
/// stopped with the Stop button.
pub fn install(cancel: Arc<Mutex<Option<CancellationToken>>>) {
    if watch(cancel, ESCAPE) {
        tracing::info!("[kill-switch] press Esc twice to stop a running task");
    }
}

/// Watch for `keycode` pressed twice. Returns whether the key watcher
/// started (it needs Accessibility or Input Monitoring permission).
/// Tests watch an unused key so they don't press Esc in the front app.
#[cfg(target_os = "macos")]
pub fn watch(cancel: Arc<Mutex<Option<CancellationToken>>>, keycode: i64) -> bool {
    use core_foundation::runloop::{kCFRunLoopCommonModes, CFRunLoop};
    use core_graphics::event::{
        CGEventTap, CGEventTapLocation, CGEventTapOptions, CGEventTapPlacement, CGEventType,
        EventField,
    };
    use std::cell::RefCell;

    let own_pid = i64::from(std::process::id());
    let (started_tx, started_rx) = std::sync::mpsc::channel();

    let spawned = std::thread::Builder::new()
        .name("esc-kill-switch".into())
        .spawn(move || {
            let presses = RefCell::new(DoublePress::default());
            let tap = CGEventTap::new(
                CGEventTapLocation::Session,
                CGEventTapPlacement::TailAppendEventTap,
                CGEventTapOptions::ListenOnly,
                vec![CGEventType::KeyDown],
                |_proxy, kind, event| {
                    let field = |f| event.get_integer_value_field(f);
                    let wanted = matches!(kind, CGEventType::KeyDown)
                        && field(EventField::KEYBOARD_EVENT_KEYCODE) == keycode
                        && field(EventField::KEYBOARD_EVENT_AUTOREPEAT) == 0
                        // Our own posted keys (the agent's press_key) don't count.
                        && field(EventField::EVENT_SOURCE_UNIX_PROCESS_ID) != own_pid;
                    if wanted && presses.borrow_mut().press(Instant::now()) && stop_current(&cancel)
                    {
                        tracing::info!("[kill-switch] key pressed twice: stopped the running task");
                    }
                    None
                },
            );
            let source = tap
                .as_ref()
                .ok()
                .and_then(|t| t.mach_port.create_runloop_source(0).ok());
            let (Ok(tap), Some(source)) = (tap.as_ref(), source) else {
                let _ = started_tx.send(false);
                return;
            };
            let run_loop = CFRunLoop::get_current();
            // SAFETY: kCFRunLoopCommonModes is a CoreFoundation constant.
            unsafe { run_loop.add_source(&source, kCFRunLoopCommonModes) };
            tap.enable();
            let _ = started_tx.send(true);
            CFRunLoop::run_current();
        });
    let started = spawned.is_ok() && started_rx.recv().unwrap_or(false);
    if !started {
        tracing::warn!(
            "[kill-switch] could not watch the keyboard (Accessibility or Input Monitoring \
             permission missing); pressing the key twice will not stop tasks"
        );
    }
    started
}

#[cfg(not(target_os = "macos"))]
pub fn watch(_cancel: Arc<Mutex<Option<CancellationToken>>>, _keycode: i64) -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn two_presses_close_together_count() {
        let t = Instant::now();
        let mut p = DoublePress::default();
        assert!(!p.press(t));
        assert!(p.press(t + Duration::from_millis(300)));
    }

    #[test]
    fn presses_far_apart_do_not() {
        let t = Instant::now();
        let mut p = DoublePress::default();
        assert!(!p.press(t));
        assert!(!p.press(t + Duration::from_millis(900)));
        // ...but the late one starts a new pair.
        assert!(p.press(t + Duration::from_millis(1100)));
    }

    #[test]
    fn a_third_press_starts_over() {
        let t = Instant::now();
        let mut p = DoublePress::default();
        assert!(!p.press(t));
        assert!(p.press(t + Duration::from_millis(100)));
        assert!(!p.press(t + Duration::from_millis(200)));
    }

    #[test]
    fn stop_current_cancels_only_a_running_task() {
        let cancel = Mutex::new(None);
        assert!(!stop_current(&cancel));
        let token = CancellationToken::new();
        *cancel.blocking_lock() = Some(token.clone());
        assert!(stop_current(&cancel));
        assert!(token.is_cancelled());
        assert!(!stop_current(&cancel));
    }

    /// Live check against the real window server. Watches F19 (unused) so
    /// it never presses Esc in the front app. Needs the terminal to have
    /// Accessibility permission and `swift` on PATH:
    /// `cargo test --lib kill_switch -- --ignored`
    #[cfg(target_os = "macos")]
    #[test]
    #[ignore]
    fn live_tap_ignores_own_keys_and_sees_other_processes() {
        use core_graphics::event::{CGEvent, CGEventTapLocation};
        use core_graphics::event_source::{CGEventSource, CGEventSourceStateID};

        const F19: i64 = 80;
        let cancel = Arc::new(Mutex::new(Some(CancellationToken::new())));
        assert!(watch(cancel.clone(), F19), "key watcher did not start");
        let cancelled = || cancel.blocking_lock().as_ref().unwrap().is_cancelled();

        // Two presses posted by this process: ignored.
        let src = CGEventSource::new(CGEventSourceStateID::HIDSystemState).unwrap();
        for _ in 0..2 {
            for down in [true, false] {
                CGEvent::new_keyboard_event(src.clone(), F19 as u16, down)
                    .unwrap()
                    .post(CGEventTapLocation::HID);
            }
            std::thread::sleep(Duration::from_millis(80));
        }
        std::thread::sleep(Duration::from_millis(400));
        assert!(!cancelled(), "own key presses stopped the task");

        // Two presses from another process (stands in for the user).
        std::thread::sleep(WINDOW);
        let script = format!(
            "import CoreGraphics\n\
             let s = CGEventSource(stateID: .hidSystemState)\n\
             for _ in 0..<2 {{\n\
               for d in [true, false] {{ CGEvent(keyboardEventSource: s, virtualKey: {F19}, keyDown: d)!.post(tap: .cghidEventTap) }}\n\
               usleep(80_000)\n\
             }}\n"
        );
        let out = std::process::Command::new("swift")
            .args(["-e", &script])
            .output()
            .expect("run swift");
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        std::thread::sleep(Duration::from_millis(400));
        assert!(
            cancelled(),
            "presses from another process did not stop the task"
        );
    }
}
