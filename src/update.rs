//! Auto-update: every few hours, fetch a small signed manifest, download the new exe, verify its
//! ed25519 signature against the public key baked into this build, and swap it in beside the
//! running exe (Windows lets a running exe be renamed). The new version starts on next launch.
//!
//! Builds without SB_UPDATE_URL / SB_UPDATE_PUBKEY (set by release.ps1) never check.
//! Signed message = "simplebrowse\n<version>\n" + exe bytes: a replayed old release can't pose as a newer one.

use ed25519_dalek::{Signature, Signer, SigningKey, Verifier, VerifyingKey};
use std::{
    os::windows::process::CommandExt,
    path::{Path, PathBuf},
    sync::Mutex,
    time::Duration,
};

const MANIFEST_URL: Option<&str> = option_env!("SB_UPDATE_URL");
const PUBKEY_HEX: Option<&str> = option_env!("SB_UPDATE_PUBKEY");
const CHECK_EVERY: Duration = Duration::from_secs(6 * 3600);
const CURRENT: &str = env!("CARGO_PKG_VERSION");

/// Shown on the settings page; the UI thread polls it (Ev isn't Send, so no proxy from here).
pub static STATUS: Mutex<String> = Mutex::new(String::new());

fn set(s: impl Into<String>) {
    *STATUS.lock().unwrap() = s.into();
}

pub fn enabled() -> bool {
    MANIFEST_URL.is_some() && PUBKEY_HEX.is_some()
}

/// Start the background checker (no-op for builds without an update channel).
pub fn spawn() {
    let _ = std::fs::remove_file(old_path()); // left over from the last swap
    if !enabled() {
        return;
    }
    set(format!("Up to date (v{CURRENT})"));
    std::thread::spawn(|| {
        std::thread::sleep(Duration::from_secs(20)); // stay off the startup path
        loop {
            if let Err(e) = check() {
                set(format!("v{CURRENT} · update check failed: {e}"));
            }
            std::thread::sleep(CHECK_EVERY);
        }
    });
}

fn exe() -> PathBuf {
    std::env::current_exe().unwrap_or_default()
}
fn old_path() -> PathBuf {
    exe().with_extension("old")
}

fn curl(args: &[&str]) -> Result<Vec<u8>, String> {
    let curl = PathBuf::from(std::env::var_os("SystemRoot").unwrap_or_else(|| "C:\\Windows".into())).join(r"System32\curl.exe");
    let out = std::process::Command::new(curl)
        .args(["-fsSL", "--proto", "=https", "--max-time", "300"])
        .args(args)
        .creation_flags(0x0800_0000) // no console window
        .output()
        .map_err(|e| e.to_string())?;
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr).trim().chars().take(120).collect());
    }
    Ok(out.stdout)
}

fn newer(a: &str, b: &str) -> bool {
    let p = |v: &str| v.split('.').map(|x| x.parse::<u64>().unwrap_or(0)).collect::<Vec<_>>();
    p(a) > p(b)
}

fn message(version: &str, exe: &[u8]) -> Vec<u8> {
    let mut m = format!("simplebrowse\n{version}\n").into_bytes();
    m.extend_from_slice(exe);
    m
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}
fn unhex<const N: usize>(s: &str) -> Option<[u8; N]> {
    let s = s.trim();
    if s.len() != N * 2 {
        return None;
    }
    let mut out = [0u8; N];
    for (i, o) in out.iter_mut().enumerate() {
        *o = u8::from_str_radix(&s[i * 2..i * 2 + 2], 16).ok()?;
    }
    Some(out)
}

fn verify(pubkey_hex: &str, version: &str, exe: &[u8], sig_hex: &str) -> bool {
    let (Some(k), Some(s)) = (unhex::<32>(pubkey_hex), unhex::<64>(sig_hex)) else { return false };
    let Ok(key) = VerifyingKey::from_bytes(&k) else { return false };
    key.verify(&message(version, exe), &Signature::from_bytes(&s)).is_ok()
}

fn check() -> Result<(), String> {
    let manifest: serde_json::Value = serde_json::from_slice(&curl(&[MANIFEST_URL.unwrap()])?).map_err(|_| "bad manifest")?;
    let field = |k: &str| manifest[k].as_str().map(String::from).ok_or(format!("manifest has no {k}"));
    let (version, url, sig) = (field("version")?, field("url")?, field("sig")?);
    if !newer(&version, CURRENT) {
        set(format!("Up to date (v{CURRENT})"));
        return Ok(());
    }
    if !url.starts_with("https://") {
        return Err("manifest url is not https".into());
    }
    set(format!("Downloading v{version}…"));
    let bytes = curl(&[&url])?;
    if !verify(PUBKEY_HEX.unwrap(), &version, &bytes, &sig) {
        return Err(format!("v{version} failed signature check, not installed"));
    }
    install(&bytes)?;
    set(format!("v{version} installed · restart SimplyBrowse to use it"));
    Ok(())
}

/// running.exe -> running.old, new bytes -> running.exe. The old file is deleted on next start.
fn install(bytes: &[u8]) -> Result<(), String> {
    let (cur, old) = (exe(), old_path());
    let new = cur.with_extension("new");
    std::fs::write(&new, bytes).map_err(|e| format!("can't write next to the exe ({e})"))?;
    let _ = std::fs::remove_file(&old);
    std::fs::rename(&cur, &old).map_err(|e| e.to_string())?;
    if let Err(e) = std::fs::rename(&new, &cur) {
        let _ = std::fs::rename(&old, &cur); // put the working version back
        return Err(e.to_string());
    }
    Ok(())
}

/// Release tooling (run by release.ps1; needs the private key, which never ships):
///   --pubkey <keyfile>                 print the public key hex
///   --sign <keyfile> <exe> <url>       print latest.json for this build's version
///   --verify <latest.json> <exe>       check a published update against this build's key
pub fn cli(args: &[String]) -> Option<i32> {
    let key = |p: &str| -> Option<SigningKey> { Some(SigningKey::from_bytes(&unhex::<32>(&std::fs::read_to_string(p).ok()?)?)) };
    match args {
        [cmd, k] if cmd == "--pubkey" => {
            println!("{}", hex(key(k)?.verifying_key().as_bytes()));
            Some(0)
        }
        [cmd, k, exe, url] if cmd == "--sign" => {
            let bytes = std::fs::read(Path::new(exe)).ok()?;
            let sig = key(k)?.sign(&message(CURRENT, &bytes));
            println!("{}", serde_json::json!({ "version": CURRENT, "url": url, "sig": hex(&sig.to_bytes()) }));
            Some(0)
        }
        // Self-check after publishing: is <manifest> a valid update for <exe>, under the key baked into this build?
        [cmd, manifest, exe] if cmd == "--verify" => {
            let m: serde_json::Value = serde_json::from_slice(&std::fs::read(manifest).ok()?).ok()?;
            let ok = verify(PUBKEY_HEX?, m["version"].as_str()?, &std::fs::read(exe).ok()?, m["sig"].as_str()?);
            println!("{}", if ok { "signature ok" } else { "SIGNATURE BAD" });
            Some(if ok { 0 } else { 1 })
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signatures_bind_version_and_bytes() {
        let k = SigningKey::from_bytes(&[7u8; 32]);
        let pk = hex(k.verifying_key().as_bytes());
        let sig = hex(&k.sign(&message("1.2.0", b"exe")).to_bytes());
        assert!(verify(&pk, "1.2.0", b"exe", &sig));
        assert!(!verify(&pk, "9.9.9", b"exe", &sig)); // old build relabelled as newer
        assert!(!verify(&pk, "1.2.0", b"evil", &sig)); // swapped binary
        assert!(!verify(&hex(SigningKey::from_bytes(&[8u8; 32]).verifying_key().as_bytes()), "1.2.0", b"exe", &sig));
        assert!(newer("0.10.0", "0.9.9") && !newer("0.8.0", "0.8.0") && !newer("0.7.9", "0.8.0"));
    }
}
