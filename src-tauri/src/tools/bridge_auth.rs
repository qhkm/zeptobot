//! Pairing between ZeptoBot and the Chrome extension.
//!
//! Both sides hold the same pairing code (a random 32-byte hex secret). The
//! code itself never crosses the socket. Each connection runs a
//! challenge–response in which *both* sides prove they know it:
//!
//! 1. extension → `{"type":"hello","nonce":<client nonce>}`
//! 2. app → `{"type":"challenge","nonce":<server nonce>,"proof":HMAC(code, "zeptobot-server|cn|sn")}`
//! 3. extension checks the proof, then → `{"type":"auth","proof":HMAC(code, "zeptobot-client|cn|sn")}`
//! 4. app checks the proof → `{"type":"ready"}`
//!
//! So a web page or another local program can neither drive the browser
//! through the app's port nor pose as the app to the extension.

use std::io::Write;
use std::path::PathBuf;

use hmac::{Hmac, Mac};
use sha2::Sha256;

type HmacSha256 = Hmac<Sha256>;

pub const SERVER_LABEL: &str = "zeptobot-server";
pub const CLIENT_LABEL: &str = "zeptobot-client";

/// Random bytes as lowercase hex.
pub fn random_hex(bytes: usize) -> String {
    let mut buf = vec![0u8; bytes];
    getrandom::getrandom(&mut buf).expect("system random source unavailable");
    hex::encode(buf)
}

/// A nonce from the other side must be hex and of a sensible length.
pub fn valid_nonce(nonce: &str) -> bool {
    (32..=128).contains(&nonce.len()) && nonce.chars().all(|c| c.is_ascii_hexdigit())
}

/// HMAC-SHA256(code, "label|client_nonce|server_nonce") as hex.
pub fn proof(code: &str, label: &str, client_nonce: &str, server_nonce: &str) -> String {
    let mut mac = HmacSha256::new_from_slice(code.as_bytes()).expect("HMAC takes any key length");
    mac.update(format!("{label}|{client_nonce}|{server_nonce}").as_bytes());
    hex::encode(mac.finalize().into_bytes())
}

/// Constant-time check of a proof sent by the other side.
pub fn verify(
    code: &str,
    label: &str,
    client_nonce: &str,
    server_nonce: &str,
    given: &str,
) -> bool {
    let Ok(given) = hex::decode(given) else {
        return false;
    };
    let mut mac = HmacSha256::new_from_slice(code.as_bytes()).expect("HMAC takes any key length");
    mac.update(format!("{label}|{client_nonce}|{server_nonce}").as_bytes());
    mac.verify_slice(&given).is_ok()
}

/// `~/Library/Application Support/com.kitakod.zeptobot/`
fn data_dir() -> Result<PathBuf, String> {
    let home = std::env::var("HOME").map_err(|_| "HOME is not set".to_string())?;
    Ok(PathBuf::from(home).join("Library/Application Support/com.kitakod.zeptobot"))
}

fn code_path() -> Result<PathBuf, String> {
    Ok(data_dir()?.join("bridge-pairing-code"))
}

/// Load the pairing code, creating it (readable by this user only) on first use.
pub fn load_or_create_code() -> Result<String, String> {
    let path = code_path()?;
    if let Ok(existing) = std::fs::read_to_string(&path) {
        let code = existing.trim().to_string();
        if code.len() == 64 && code.chars().all(|c| c.is_ascii_hexdigit()) {
            return Ok(code);
        }
    }
    write_new_code(&path)
}

/// Replace the pairing code and close every connection paired with the old
/// one. Paired extensions must be paired again.
pub fn reset_code() -> Result<String, String> {
    let code = write_new_code(&code_path()?)?;
    resets().send_modify(|n| *n += 1);
    Ok(code)
}

static RESETS: std::sync::OnceLock<tokio::sync::watch::Sender<u64>> = std::sync::OnceLock::new();

fn resets() -> &'static tokio::sync::watch::Sender<u64> {
    RESETS.get_or_init(|| tokio::sync::watch::channel(0).0)
}

/// Notified each time the pairing code is reset.
pub fn subscribe_resets() -> tokio::sync::watch::Receiver<u64> {
    resets().subscribe()
}

fn write_new_code(path: &PathBuf) -> Result<String, String> {
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};

    let dir = path.parent().ok_or("bad pairing code path")?;
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
        .map_err(|e| format!("create {}: {e}", dir.display()))?;

    let code = random_hex(32);
    let tmp = path.with_extension("tmp");
    let _ = std::fs::remove_file(&tmp);
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)
        .map_err(|e| format!("write pairing code: {e}"))?;
    f.write_all(code.as_bytes())
        .map_err(|e| format!("write pairing code: {e}"))?;
    drop(f);
    std::fs::rename(&tmp, path).map_err(|e| format!("save pairing code: {e}"))?;
    let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    Ok(code)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn proofs_round_trip_and_bind_to_label_and_nonces() {
        let code = random_hex(32);
        let (cn, sn) = (random_hex(16), random_hex(32));
        let p = proof(&code, SERVER_LABEL, &cn, &sn);
        assert!(verify(&code, SERVER_LABEL, &cn, &sn, &p));
        // A server proof cannot be replayed as a client proof.
        assert!(!verify(&code, CLIENT_LABEL, &cn, &sn, &p));
        // Other nonces or another code fail.
        assert!(!verify(&code, SERVER_LABEL, &random_hex(16), &sn, &p));
        assert!(!verify(&random_hex(32), SERVER_LABEL, &cn, &sn, &p));
        assert!(!verify(&code, SERVER_LABEL, &cn, &sn, "not-hex"));
    }

    #[test]
    fn known_vector_matches_extension() {
        // Same value from `openssl dgst -sha256 -hmac abc` and from Web Crypto
        // (crypto.subtle HMAC SHA-256), which the extension uses.
        assert_eq!(
            proof("abc", SERVER_LABEL, "00", "11"),
            "38867b85435d9dca2fa3c669c65f5765978e2eeef25229fdba2e4b428fec7f49"
        );
    }

    #[test]
    fn nonce_validation() {
        assert!(valid_nonce(&random_hex(16)));
        assert!(!valid_nonce("abc"));
        assert!(!valid_nonce(&"z".repeat(32)));
        assert!(!valid_nonce(&"a".repeat(200)));
    }
}
