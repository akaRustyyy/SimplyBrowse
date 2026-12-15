//! Import bookmarks + history from Chromium-family browsers (Brave, Chrome, Edge, Vivaldi).
//! Passwords and cookies are not imported: those browsers lock them to themselves (app-bound encryption).

use std::{
    ffi::{CStr, c_void},
    path::{Path, PathBuf},
};

use serde_json::Value;

use crate::store::Visit;

const BROWSERS: [(&str, &str); 4] = [
    ("Brave", r"BraveSoftware\Brave-Browser"),
    ("Chrome", r"Google\Chrome"),
    ("Edge", r"Microsoft\Edge"),
    ("Vivaldi", "Vivaldi"),
];

pub struct Source {
    pub label: String,
    pub dir: PathBuf,
}

/// Every browser profile on this PC that has bookmarks or history.
pub fn sources() -> Vec<Source> {
    let local = PathBuf::from(std::env::var("LOCALAPPDATA").unwrap_or_default());
    let mut out = vec![];
    for (name, rel) in BROWSERS {
        let data = local.join(rel).join("User Data");
        let names: Value = std::fs::read(data.join("Local State")).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
        let Ok(dirs) = std::fs::read_dir(&data) else { continue };
        let mut profiles: Vec<PathBuf> = dirs
            .filter_map(|e| Some(e.ok()?.path()))
            .filter(|p| p.join("Bookmarks").exists() || p.join("History").exists())
            .collect();
        profiles.sort();
        let found: Vec<(PathBuf, String, String)> = profiles
            .into_iter()
            .map(|dir| {
                let id = dir.file_name().unwrap_or_default().to_string_lossy().into_owned();
                let person = names["profile"]["info_cache"][&id]["name"].as_str().unwrap_or(&id).to_string();
                (dir, id, person)
            })
            .collect();
        for (dir, id, person) in &found {
            let twin = found.iter().filter(|f| &f.2 == person).count() > 1;
            let label = match (found.len() > 1, twin) {
                (false, _) => name.to_string(),
                (true, false) => format!("{name} \u{2013} {person}"),
                (true, true) => format!("{name} \u{2013} {person} ({id})"),
            };
            out.push(Source { label, dir: dir.clone() });
        }
    }
    out
}

/// (title, url) of every web bookmark in the profile, folders flattened.
/// (title, url, folder): the bar's own items get folder "", anything in a folder gets its nearest folder's name.
pub fn bookmarks(profile: &Path) -> Vec<(String, String, String)> {
    let Some(v) = std::fs::read(profile.join("Bookmarks")).ok().and_then(|b| serde_json::from_slice::<Value>(&b).ok()) else {
        return vec![];
    };
    let mut out = vec![];
    for (k, root) in v["roots"].as_object().into_iter().flatten() {
        let folder = if k == "bookmark_bar" { "" } else { root["name"].as_str().unwrap_or("Other bookmarks") };
        walk(root, folder, &mut out);
    }
    out
}

fn walk(n: &Value, folder: &str, out: &mut Vec<(String, String, String)>) {
    if n["type"] == "url"
        && let (Some(t), Some(u)) = (n["name"].as_str(), n["url"].as_str())
        && is_web(u)
    {
        out.push((t.to_string(), u.to_string(), folder.to_string()));
    }
    for c in n["children"].as_array().into_iter().flatten() {
        let f = if c["type"] == "folder" { c["name"].as_str().unwrap_or(folder) } else { folder };
        walk(c, f, out);
    }
}

fn is_web(u: &str) -> bool {
    u.starts_with("https://") || u.starts_with("http://")
}

/// Chromium time (microseconds since 1601) to Unix seconds.
fn unix_time(t: i64) -> Option<u64> {
    u64::try_from(t / 1_000_000 - 11_644_473_600).ok().filter(|&s| s > 0)
}

/// Most recent `limit` pages (one entry per URL, at its last visit). The History file is copied
/// first because the browser keeps it open.
pub fn history(profile: &Path, scratch: &Path, limit: usize) -> Vec<Visit> {
    if std::fs::copy(profile.join("History"), scratch).is_err() {
        return vec![];
    }
    let sql = format!("SELECT url, title, last_visit_time FROM urls WHERE hidden = 0 ORDER BY last_visit_time DESC LIMIT {limit}\0");
    let mut out = vec![];
    let path = format!("{}\0", scratch.display());
    unsafe {
        let mut db = std::ptr::null_mut();
        if sqlite3_open_v2(path.as_ptr(), &mut db, 1 /* SQLITE_OPEN_READONLY */, std::ptr::null()) == 0 {
            let mut st = std::ptr::null_mut();
            if sqlite3_prepare_v2(db, sql.as_ptr(), -1, &mut st, std::ptr::null_mut()) == 0 {
                while sqlite3_step(st) == 100 /* SQLITE_ROW */ {
                    let (url, title) = (text(st, 0), text(st, 1));
                    if let Some(time) = unix_time(sqlite3_column_int64(st, 2))
                        && is_web(&url)
                    {
                        out.push(Visit { time, url, title });
                    }
                }
            }
            sqlite3_finalize(st);
        }
        sqlite3_close(db);
    }
    let _ = std::fs::remove_file(scratch);
    out.reverse(); // oldest first, like our history file
    out
}

unsafe fn text(st: *mut c_void, i: i32) -> String {
    let p = unsafe { sqlite3_column_text(st, i) };
    if p.is_null() { String::new() } else { unsafe { CStr::from_ptr(p.cast()) }.to_string_lossy().into_owned() }
}

// SQLite ships with Windows 10+ as winsqlite3.dll, so no bundled copy is needed.
#[link(name = "winsqlite3", kind = "raw-dylib")]
unsafe extern "system" {
    fn sqlite3_open_v2(file: *const u8, db: *mut *mut c_void, flags: i32, vfs: *const u8) -> i32;
    fn sqlite3_prepare_v2(db: *mut c_void, sql: *const u8, n: i32, st: *mut *mut c_void, tail: *mut *const u8) -> i32;
    fn sqlite3_step(st: *mut c_void) -> i32;
    fn sqlite3_column_text(st: *mut c_void, i: i32) -> *const u8;
    fn sqlite3_column_int64(st: *mut c_void, i: i32) -> i64;
    fn sqlite3_finalize(st: *mut c_void) -> i32;
    fn sqlite3_close(db: *mut c_void) -> i32;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_chromium_bookmarks_and_time() {
        let j = r#"{"roots":{"bookmark_bar":{"type":"folder","children":[
            {"type":"url","name":"Rust","url":"https://rust-lang.org/"},
            {"type":"folder","name":"f","children":[{"type":"url","name":"Ex","url":"http://example.com/"}]},
            {"type":"url","name":"Bad","url":"javascript:alert(1)"}]},
            "other":{"type":"folder","name":"Other bookmarks","children":[{"type":"url","name":"O","url":"https://o.example/"}]}}}"#;
        let d = std::env::temp_dir().join(format!("sb-import-test-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("Bookmarks"), j).unwrap();
        let out = bookmarks(&d);
        let _ = std::fs::remove_dir_all(&d);
        let b = |t: &str, u: &str, f: &str| (t.to_string(), u.to_string(), f.to_string());
        assert_eq!(out, vec![b("Rust", "https://rust-lang.org/", ""), b("Ex", "http://example.com/", "f"), b("O", "https://o.example/", "Other bookmarks")]);
        assert_eq!(unix_time(13_000_000_000_000_000), Some(1_355_526_400));
        assert_eq!(unix_time(0), None);
    }
}
