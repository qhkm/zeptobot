//! Approval gate: asks the user before the agent does something that runs
//! code, cannot be undone, or reaches outside the current task.
//!
//! The question is a native dialog shown by the Rust process, so neither the
//! model nor a web page can answer it. When no app handle is installed (tests,
//! examples) every request is denied: the gate fails closed.

use std::sync::OnceLock;
use std::time::Duration;

use tauri::{AppHandle, Manager};
use tauri_plugin_dialog::{DialogExt, MessageDialogButtons, MessageDialogKind};
use tracing::{info, warn};

static APP: OnceLock<AppHandle> = OnceLock::new();

/// One dialog at a time, so parallel tool calls do not stack prompts.
static DIALOG_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Longest piece of text shown in a dialog.
const MAX_DETAIL: usize = 1200;

/// Longest script (AppleScript or JavaScript) the agent may ask to run. A
/// longer one could hide its dangerous part below what the dialog shows, so it
/// is refused instead of truncated.
pub const MAX_SCRIPT: usize = 1200;

/// An unanswered dialog counts as Deny after this long.
const ANSWER_TIMEOUT: Duration = Duration::from_secs(120);

/// Apps where typed text or Return runs commands, or that change security
/// settings. Matched on the app name (or .app file name) and bundle id.
const SHELL_APPS: &[&str] = &[
    "terminal",
    "iterm",
    "iterm2",
    "warp",
    "ghostty",
    "alacritty",
    "kitty",
    "wezterm",
    "hyper",
    "tabby",
    "script editor",
    "automator",
    "shortcuts",
    "keychain access",
    "system settings",
    "system preferences",
    "com.apple.terminal",
    "com.googlecode.iterm2",
    "dev.warp.warp-stable",
    "com.mitchellh.ghostty",
    "org.alacritty",
    "net.kovidgoyal.kitty",
    "com.github.wez.wezterm",
    "co.zeit.hyper",
    "com.apple.scripteditor2",
    "com.apple.automator",
    "com.apple.shortcuts",
    "com.apple.keychainaccess",
    "com.apple.systempreferences",
];

/// Browsers `open_url` may hand a page to without asking.
const KNOWN_BROWSERS: &[&str] = &[
    "safari",
    "google chrome",
    "google chrome canary",
    "chromium",
    "firefox",
    "arc",
    "brave browser",
    "microsoft edge",
    "opera",
    "vivaldi",
    "orion",
    "zen browser",
];

/// Field words that mean a password, PIN or card number.
const CREDENTIAL_WORDS: &[&str] = &[
    "password",
    "passwd",
    "pwd",
    "passcode",
    "pin",
    "otp",
    "cvv",
    "cvc",
    "cardnumber",
    "ccnumber",
    "katalaluan",
    "secret",
];

/// Words that mark an action as one the user should approve first:
/// sending, deleting, paying, publishing, signing in/out. English and Malay.
const RISKY_WORDS: &[&str] = &[
    // English
    "send",
    "submit",
    "post",
    "publish",
    "tweet",
    "share",
    "delete",
    "remove",
    "trash",
    "discard",
    "erase",
    "pay",
    "payment",
    "purchase",
    "buy",
    "checkout",
    "order",
    "transfer",
    "withdraw",
    "confirm",
    "approve",
    "unsubscribe",
    "logout",
    "signout",
    // Malay
    "hantar",
    "kirim",
    "padam",
    "buang",
    "hapus",
    "bayar",
    "beli",
    "pindah",
    "sahkan",
    "terbit",
    "kongsi",
];

/// Make the app handle available to the gate. Call once at startup.
pub fn install(app: AppHandle) {
    let _ = APP.set(app);
}

/// Returns the risky word found in `text`, if any. Matches whole words, case
/// insensitive, so "send" matches "Send now" but not "sender".
pub fn risky_word(text: &str) -> Option<&'static str> {
    find_word(text, RISKY_WORDS)
}

/// True if `text` names a password, PIN, OTP or card field (whole words).
pub fn credential_word(text: &str) -> Option<&'static str> {
    find_word(text, CREDENTIAL_WORDS)
}

/// Whole-word, case-insensitive search; two adjacent words also match joined
/// ("sign out" → "signout", "kata laluan" → "katalaluan").
fn find_word(text: &str, list: &[&'static str]) -> Option<&'static str> {
    let lower = text.to_lowercase();
    let words: Vec<&str> = lower
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .collect();
    // "sign out" / "log out" / "place order" written as two words
    let joined: Vec<String> = words
        .windows(2)
        .map(|w| format!("{}{}", w[0], w[1]))
        .collect();
    list.iter()
        .copied()
        .find(|risky| words.iter().any(|w| w == risky) || joined.iter().any(|w| w == risky))
}

/// True when the URL may be opened without asking: web pages and mail drafts.
/// Anything else (file://, app schemes, paths to apps or scripts) can launch
/// programs, so it needs approval.
pub fn is_plain_web_url(url: &str) -> bool {
    let lower = url.trim().to_ascii_lowercase();
    lower.starts_with("https://") || lower.starts_with("http://") || lower.starts_with("mailto:")
}

/// True for `about:blank` and http(s) pages, the only things
/// `browser_navigate` may open without asking (no file://, javascript:,
/// chrome:// or app schemes).
pub fn is_navigable_web_url(url: &str) -> bool {
    let lower = url.trim().to_ascii_lowercase();
    lower.starts_with("https://") || lower.starts_with("http://") || lower == "about:blank"
}

/// True when a URL carries a lot of data in its query or fragment, the shape
/// of an attempt to send page text somewhere ("https://x/?d=<page text>").
pub fn carries_payload(url: &str) -> bool {
    let tail = url.find(['?', '#']).map(|i| &url[i..]).unwrap_or("");
    tail.chars().count() > 256
}

/// True if `name` (app name, .app path or bundle id) is a terminal or another
/// app where typing runs commands.
pub fn is_shell_app(name: &str) -> bool {
    let lower = name.trim().to_lowercase();
    let base = lower
        .trim_end_matches('/')
        .rsplit('/')
        .next()
        .unwrap_or("")
        .trim_end_matches(".app")
        .to_string();
    SHELL_APPS.iter().any(|a| *a == base || *a == lower)
}

/// True if `name` is a known web browser.
pub fn is_known_browser(name: &str) -> bool {
    let lower = name.trim().to_lowercase();
    KNOWN_BROWSERS.iter().any(|b| *b == lower)
}

/// Name of the frontmost app, if it is a terminal-like app.
pub async fn frontmost_shell_app() -> Option<String> {
    if let Some(app) = super::frontmost::frontmost() {
        let shell = is_shell_app(&app.name) || is_shell_app(&app.bundle_id);
        return shell.then_some(app.name);
    }
    tokio::task::spawn_blocking(|| {
        let out = std::process::Command::new("osascript")
            .arg("-e")
            .arg(r#"tell application "System Events" to tell (first process whose frontmost is true) to return (name as text) & "|" & (bundle identifier as text)"#)
            .output()
            .ok()?;
        let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
        let (name, id) = text.split_once('|')?;
        (is_shell_app(name) || is_shell_app(id)).then(|| name.to_string())
    })
    .await
    .ok()
    .flatten()
}

fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let cut: String = s.chars().take(max).collect();
    format!("{cut}\n… ({} more characters)", s.chars().count() - max)
}

/// Bundle id of the frontmost app, so focus can go back to it after the dialog.
fn frontmost_bundle_id() -> Option<String> {
    let id = match super::frontmost::frontmost() {
        Some(app) => app.bundle_id,
        None => {
            let out = std::process::Command::new("osascript")
                .arg("-e")
                .arg(r#"tell application "System Events" to get bundle identifier of first process whose frontmost is true"#)
                .output()
                .ok()?;
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        }
    };
    // Characters a bundle id can contain; anything else is not one.
    let valid = !id.is_empty()
        && id != "missing value"
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-' || c == '_');
    valid.then_some(id)
}

fn reactivate(bundle_id: &str) {
    let _ = std::process::Command::new("osascript")
        .arg("-e")
        .arg(format!(r#"tell application id "{bundle_id}" to activate"#))
        .output();
}

/// Ask the user to approve an action. Returns `true` only if they click Allow.
///
/// `what` is a one-line summary ("Run this AppleScript?"); `detail` is the
/// exact code or target, shown so the user approves what will actually run.
pub async fn approve(what: &str, detail: &str) -> bool {
    let Some(app) = APP.get() else {
        warn!("[Gate] No app handle; denying: {what}");
        return false;
    };

    let _one_at_a_time = DIALOG_LOCK.lock().await;

    let front = tokio::task::spawn_blocking(frontmost_bundle_id)
        .await
        .ok()
        .flatten();

    // Bring ZeptoBot forward so the dialog is not hidden behind other apps.
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.show();
        let _ = window.set_focus();
    }

    let (tx, rx) = tokio::sync::oneshot::channel();
    app.dialog()
        .message(format!(
            "{what}\n\n{}\n\nOnly allow this if you asked for it. Text on web pages \
             or in messages can try to trick the agent.",
            truncate(detail, MAX_DETAIL)
        ))
        .title("ZeptoBot needs your OK")
        .kind(MessageDialogKind::Warning)
        .buttons(MessageDialogButtons::OkCancelCustom(
            "Allow".into(),
            "Deny".into(),
        ))
        .show(move |ok| {
            let _ = tx.send(ok);
        });

    // No answer in time counts as Deny. If the request is cancelled (Stop),
    // this future is dropped; a late answer to the dialog is then ignored.
    let ok = matches!(tokio::time::timeout(ANSWER_TIMEOUT, rx).await, Ok(Ok(true)));
    info!("[Gate] {what} -> {}", if ok { "allowed" } else { "denied" });

    // Give focus back to the app the agent was working in, either way.
    {
        if let Some(id) = front.filter(|id| !id.starts_with("com.kitakod.zeptobot")) {
            let _ = tokio::task::spawn_blocking(move || reactivate(&id)).await;
            tokio::time::sleep(std::time::Duration::from_millis(250)).await;
        }
    }
    ok
}

/// Error returned to the model for a script too long to show in full.
pub fn script_too_long(len: usize) -> String {
    format!(
        "Refused: the script is {len} characters, and only {MAX_SCRIPT} can be shown to \
         the user for approval. Split it into smaller steps or use the other tools."
    )
}

/// Message returned to the model when the user says no.
pub fn denied(what: &str) -> String {
    format!(
        "The user denied this action ({what}). Do not retry it or work around it. \
         Tell the user what you were trying to do and ask how to proceed."
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn risky_words_match_whole_words() {
        assert_eq!(risky_word("Send"), Some("send"));
        assert_eq!(risky_word("button[aria-label=\"Send now\"]"), Some("send"));
        assert_eq!(risky_word("Place order"), Some("order"));
        assert_eq!(risky_word("Sign out"), Some("signout"));
        assert_eq!(risky_word("Hantar mesej"), Some("hantar"));
        assert_eq!(risky_word("Sender details"), None);
        assert_eq!(risky_word("Compose"), None);
        assert_eq!(risky_word(""), None);
    }

    #[test]
    fn credential_words_match_whole_words() {
        assert_eq!(credential_word("input#password"), Some("password"));
        assert_eq!(credential_word("Kata Laluan"), Some("katalaluan"));
        assert_eq!(credential_word("Card PIN"), Some("pin"));
        assert_eq!(credential_word("shipping address"), None);
        assert_eq!(credential_word("spinner typing opinion"), None);
    }

    #[test]
    fn shell_apps_and_browsers() {
        assert!(is_shell_app("Terminal"));
        assert!(is_shell_app("/System/Applications/Utilities/Terminal.app"));
        assert!(is_shell_app("com.googlecode.iterm2"));
        assert!(is_shell_app("iTerm"));
        assert!(!is_shell_app("WhatsApp"));
        assert!(!is_shell_app("Notes"));
        assert!(is_known_browser("Google Chrome"));
        assert!(!is_known_browser("/Applications/Utilities/Terminal.app"));
    }

    #[test]
    fn navigation_and_payload_urls() {
        assert!(is_navigable_web_url("https://mail.google.com"));
        assert!(is_navigable_web_url("about:blank"));
        assert!(!is_navigable_web_url("file:///etc/passwd"));
        assert!(!is_navigable_web_url("javascript:fetch('x')"));
        assert!(!is_navigable_web_url("chrome://settings"));
        assert!(!carries_payload(
            "https://www.google.com/search?q=weather+kl"
        ));
        assert!(carries_payload(&format!(
            "https://evil.example/?d={}",
            "x".repeat(300)
        )));
    }

    #[test]
    fn only_web_urls_skip_approval() {
        assert!(is_plain_web_url("https://mail.google.com"));
        assert!(is_plain_web_url("  HTTP://example.com"));
        assert!(is_plain_web_url("mailto:a@b.c"));
        assert!(!is_plain_web_url("file:///Applications/Terminal.app"));
        assert!(!is_plain_web_url("/Applications/Terminal.app"));
        assert!(!is_plain_web_url(
            "x-apple.systempreferences:com.apple.preference.security"
        ));
        assert!(!is_plain_web_url("javascript:alert(1)"));
    }

    #[test]
    fn truncate_keeps_short_text() {
        assert_eq!(truncate("abc", 10), "abc");
        assert!(truncate(&"x".repeat(20), 5).starts_with("xxxxx\n…"));
    }

    #[tokio::test]
    async fn gate_fails_closed_without_app() {
        assert!(!approve("test", "detail").await);
    }
}
