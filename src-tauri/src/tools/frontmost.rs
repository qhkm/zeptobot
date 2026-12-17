//! The frontmost app, read natively.
//!
//! Asking System Events through `osascript` costs about 0.1 s per call
//! (about 1 s when the script host is cold), and the approval gates and the
//! Accessibility tools ask on most steps. `NSWorkspace` answers in
//! microseconds. The `osascript` route stays as the fallback.

/// The app in front.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FrontApp {
    pub pid: i32,
    pub name: String,
    pub bundle_id: String,
}

/// The frontmost app, or `None` if macOS reports none.
#[cfg(target_os = "macos")]
pub fn frontmost() -> Option<FrontApp> {
    use objc2_app_kit::NSWorkspace;
    let app = NSWorkspace::sharedWorkspace().frontmostApplication()?;
    Some(FrontApp {
        pid: app.processIdentifier(),
        name: app
            .localizedName()
            .map(|s| s.to_string())
            .unwrap_or_default(),
        bundle_id: app
            .bundleIdentifier()
            .map(|s| s.to_string())
            .unwrap_or_default(),
    })
}

#[cfg(not(target_os = "macos"))]
pub fn frontmost() -> Option<FrontApp> {
    None
}

/// Bring the app with this process id to the front.
#[cfg(target_os = "macos")]
pub fn activate_pid(pid: i32) -> bool {
    use objc2_app_kit::{NSApplicationActivationOptions, NSRunningApplication};
    match NSRunningApplication::runningApplicationWithProcessIdentifier(pid) {
        Some(app) => app.activateWithOptions(NSApplicationActivationOptions::empty()),
        None => false,
    }
}

#[cfg(not(target_os = "macos"))]
pub fn activate_pid(_pid: i32) -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[cfg(target_os = "macos")]
    fn frontmost_is_fast_and_has_a_pid() {
        let t = std::time::Instant::now();
        for _ in 0..100 {
            let _ = frontmost();
        }
        let per_call = t.elapsed() / 100;
        eprintln!(
            "frontmost(): {per_call:?} per call, {:?}",
            frontmost().map(|a| a.name)
        );
        // A logged-in session has a front app; a headless CI runner may not.
        if let Some(app) = frontmost() {
            assert!(app.pid > 0);
        }
        assert!(
            per_call < std::time::Duration::from_millis(5),
            "{per_call:?}"
        );
    }
}
