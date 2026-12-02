//! Updates for Lumora Native: the same signed releases as Lumora. Each
//! release carries `latest-native.json` (version, notes and a signed
//! installer per platform); the download is checked against Lumora's public
//! key before it runs.

use std::io::Read;
use std::path::PathBuf;
use std::sync::Arc;

use base64::Engine as _;
use serde::Deserialize;

/// The same release key as the original app (tauri.conf.json).
const PUBKEY: &str = "dW50cnVzdGVkIGNvbW1lbnQ6IG1pbmlzaWduIHB1YmxpYyBrZXk6IEFEQjk2MTQ4MEZDMTRFRUQKUldUdFRzRVBTR0c1cllTZ3k2NGRwWFZxRXkvNUV1N1JOb2czZXQ5S1U5Qzl0OXBuQm5HbkYydlEK";
const FEED: &str = "https://github.com/larosa023/lumora/releases/latest/download/latest-native.json";

#[derive(Clone, Debug)]
pub struct Found {
    pub version: String,
    pub notes: Option<String>,
    pub date: Option<String>,
    url: String,
    signature: String,
}

#[derive(Deserialize)]
struct Feed {
    version: String,
    notes: Option<String>,
    pub_date: Option<String>,
    platforms: std::collections::HashMap<String, Platform>,
}

#[derive(Deserialize)]
struct Platform {
    signature: String,
    url: String,
}

fn platform_key() -> &'static str {
    if cfg!(windows) {
        "windows-x86_64"
    } else if cfg!(target_os = "macos") {
        "darwin-universal"
    } else {
        "linux-x86_64"
    }
}

fn parse_version(v: &str) -> Vec<u64> {
    v.trim_start_matches('v').split(['.', '-']).take(3).map(|p| p.parse().unwrap_or(0)).collect()
}

pub fn newer(remote: &str, current: &str) -> bool {
    parse_version(remote) > parse_version(current)
}

/// Looks for a newer release.
pub fn check() -> Result<Option<Found>, String> {
    let resp = ureq::get(FEED).timeout(std::time::Duration::from_secs(20)).call().map_err(|e| match e {
        ureq::Error::Status(404, _) => "No releases of Lumora Native have been published yet".to_string(),
        e => format!("Couldn't check for updates: {e}"),
    })?;
    let feed: Feed = resp.into_json().map_err(|e| format!("Couldn't read the update info: {e}"))?;
    if !newer(&feed.version, env!("CARGO_PKG_VERSION")) {
        return Ok(None);
    }
    let Some(p) = feed.platforms.get(platform_key()) else {
        return Ok(None);
    };
    Ok(Some(Found {
        version: feed.version.trim_start_matches('v').to_string(),
        notes: feed.notes.filter(|n| !n.trim().is_empty()),
        date: feed.pub_date.map(|d| d.chars().take(10).collect()),
        url: p.url.clone(),
        signature: p.signature.clone(),
    }))
}

/// Checks a download against the release key.
pub fn verify(bytes: &[u8], signature_b64: &str) -> Result<(), String> {
    let b64 = base64::engine::general_purpose::STANDARD;
    let key_text = String::from_utf8(b64.decode(PUBKEY).map_err(|e| e.to_string())?).map_err(|e| e.to_string())?;
    let key_line = key_text.lines().nth(1).ok_or("bad key")?;
    let key = minisign_verify::PublicKey::from_base64(key_line).map_err(|e| e.to_string())?;
    let sig_text = String::from_utf8(b64.decode(signature_b64.trim()).map_err(|e| e.to_string())?).map_err(|e| e.to_string())?;
    let sig = minisign_verify::Signature::decode(&sig_text).map_err(|e| e.to_string())?;
    key.verify(bytes, &sig, false).map_err(|_| "the download didn't match its signature".to_string())
}

/// Downloads and verifies the installer; returns where it was saved.
pub fn download(f: &Found, progress: Arc<dyn Fn(u64, Option<u64>) + Send + Sync>) -> Result<PathBuf, String> {
    let resp = ureq::get(&f.url).call().map_err(|e| format!("Couldn't download it: {e}"))?;
    let total = resp.header("Content-Length").and_then(|v| v.parse::<u64>().ok());
    let mut reader = resp.into_reader();
    let mut bytes = Vec::with_capacity(total.unwrap_or(8 << 20) as usize);
    let mut buf = vec![0u8; 64 * 1024];
    let mut last = std::time::Instant::now();
    loop {
        let n = reader.read(&mut buf).map_err(|e| format!("The download stopped: {e}"))?;
        if n == 0 {
            break;
        }
        bytes.extend_from_slice(&buf[..n]);
        if last.elapsed().as_millis() > 150 {
            last = std::time::Instant::now();
            progress(bytes.len() as u64, total);
        }
    }
    progress(bytes.len() as u64, total.or(Some(bytes.len() as u64)));
    verify(&bytes, &f.signature)?;
    let name = f.url.rsplit('/').next().unwrap_or("Lumora-Native-setup.exe");
    let path = std::env::temp_dir().join(format!("lumora-native-{}-{name}", f.version));
    std::fs::write(&path, &bytes).map_err(|e| format!("Couldn't save it: {e}"))?;
    Ok(path)
}

/// Runs the installer quietly; it starts Lumora Native again when done.
pub fn run_installer(path: &PathBuf) -> Result<(), String> {
    std::process::Command::new(path)
        .args(["/S", "/UPDATE"])
        .spawn()
        .map(|_| ())
        .map_err(|e| format!("Couldn't start the installer: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compares_versions() {
        assert!(newer("0.2.0", "0.1.9"));
        assert!(newer("v1.0.0", "0.9.9"));
        assert!(!newer("0.1.0", "0.1.0"));
        assert!(!newer("0.1.0", "0.2.0"));
        assert!(newer("0.10.0", "0.9.0"));
    }

    #[test]
    fn rejects_a_bad_signature() {
        assert!(verify(b"hello", "bm90IGEgc2lnbmF0dXJl").is_err());
    }
}
