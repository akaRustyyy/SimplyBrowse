//! Plain-text persistence: settings, bookmarks, history, session. No serde; every format is line-based.

use std::{
    collections::{HashMap, HashSet},
    fmt::Write as _,
    fs,
    io::Write as _,
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

pub const INTERNAL: &str = "https://rb.localhost/";
pub const MAX_HISTORY: usize = 20_000;

pub const SEARCH: [(&str, &str); 5] = [
    ("duckduckgo", "https://duckduckgo.com/?q="),
    ("brave", "https://search.brave.com/search?q="),
    ("google", "https://www.google.com/search?q="),
    ("bing", "https://www.bing.com/search?q="),
    ("startpage", "https://www.startpage.com/do/search?q="),
];

#[derive(Debug, PartialEq)]
pub struct Settings {
    pub home: String,
    pub search: String,
    pub adblock: bool,
    pub passwords: bool,
    pub bookmarks_bar: bool,
    /// Hosts where ad blocking is off.
    pub allow: HashSet<String>,
    /// Per-host zoom factor (only non-100% entries).
    pub zoom: HashMap<String, f64>,
    /// Ad blocking turned off from a private window: this run only, never written to disk.
    pub allow_tmp: HashSet<String>,
    /// Hosts whose https failed this run, so HTTPS-first leaves them on http.
    pub https_fail: HashSet<String>,
    pub sidebar: bool,
    /// Sites docked in the sidebar.
    pub panels: Vec<String>,
    /// RAM limiter: above this many MB, background tabs are put to sleep (0 = off).
    pub ram_mb: u32,
    /// Network limiter, Mbit/s per tab (0 = off).
    pub net_mbps: u32,
    /// "auto" (follow Windows), "light" or "dark".
    pub theme: String,
    /// Offer "make default browser" in the toolbar while we aren't the default.
    pub ask_default: bool,
    /// Lock-in mode: short-form video feeds (Shorts, Reels, TikTok...) are blocked.
    pub lockin: bool,
    /// Ask where to save each download; off = straight into `save_dir`.
    pub ask_save: bool,
    /// Folder last picked for a download (empty = Windows' Downloads).
    pub save_dir: String,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            home: "https://duckduckgo.com/".into(),
            search: "duckduckgo".into(),
            adblock: true,
            passwords: true,
            bookmarks_bar: true,
            allow: HashSet::new(),
            zoom: HashMap::new(),
            allow_tmp: HashSet::new(),
            https_fail: HashSet::new(),
            sidebar: true,
            panels: ["https://discord.com/app", "https://www.twitch.tv/", "https://music.youtube.com/", "https://web.whatsapp.com/"]
                .map(String::from)
                .to_vec(),
            ram_mb: 0,
            net_mbps: 0,
            theme: "auto".into(),
            ask_default: true,
            lockin: false,
            ask_save: true,
            save_dir: String::new(),
        }
    }
}

impl Settings {
    pub fn parse(s: &str) -> Self {
        let mut x = Self::default();
        for (k, v) in s.lines().filter_map(|l| l.split_once('=')) {
            match k {
                "home" if v.starts_with("http") => x.home = v.into(),
                "search" if SEARCH.iter().any(|(n, _)| *n == v) => x.search = v.into(),
                "adblock" => x.adblock = v == "1",
                "passwords" => x.passwords = v == "1",
                "bookmarks_bar" => x.bookmarks_bar = v == "1",
                "sidebar" => x.sidebar = v == "1",
                "panels" => x.panels = v.split(' ').filter(|u| u.starts_with("https://")).map(String::from).collect(),
                "ram_mb" => x.ram_mb = v.parse().unwrap_or(0),
                "net_mbps" => x.net_mbps = v.parse().unwrap_or(0),
                "theme" if ["auto", "light", "dark"].contains(&v) => x.theme = v.into(),
                "askdefault" => x.ask_default = v == "1",
                "lockin" => x.lockin = v == "1",
                "asksave" => x.ask_save = v == "1",
                "savedir" => x.save_dir = v.into(),
                "allow" => {
                    x.allow.insert(v.into());
                }
                "zoom" => {
                    if let Some((h, z)) = v.split_once(' ')
                        && let Ok(z) = z.parse::<f64>()
                        && (0.25..=5.0).contains(&z)
                    {
                        x.zoom.insert(h.into(), z);
                    }
                }
                _ => {}
            }
        }
        x
    }

    pub fn format(&self) -> String {
        let b = |v: bool| if v { 1 } else { 0 };
        let mut s = format!(
            "home={}\nsearch={}\nadblock={}\npasswords={}\nbookmarks_bar={}\n",
            clean(&self.home),
            self.search,
            b(self.adblock),
            b(self.passwords),
            b(self.bookmarks_bar)
        );
        let _ = writeln!(s, "sidebar={}\nram_mb={}\nnet_mbps={}\ntheme={}\naskdefault={}\nlockin={}", b(self.sidebar), self.ram_mb, self.net_mbps, self.theme, b(self.ask_default), b(self.lockin));
        let _ = writeln!(s, "asksave={}\nsavedir={}", b(self.ask_save), clean(&self.save_dir));
        let _ = writeln!(s, "panels={}", self.panels.iter().map(|u| clean(u).replace(' ', "%20")).collect::<Vec<_>>().join(" "));
        for h in &self.allow {
            let _ = writeln!(s, "allow={}", clean(h));
        }
        for (h, z) in &self.zoom {
            let _ = writeln!(s, "zoom={} {z}", clean(h));
        }
        s
    }

    pub fn search_url(&self, q: &str) -> String {
        let base = SEARCH.iter().find(|(n, _)| *n == self.search).unwrap_or(&SEARCH[0]).1;
        let mut out = base.to_string();
        for b in q.bytes() {
            match b {
                b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => out.push(b as char),
                b' ' => out.push('+'),
                _ => {
                    let _ = write!(out, "%{b:02X}");
                }
            }
        }
        out
    }

    /// Lock-in mode's block list: endless short-video feeds. (host, path prefix; "" = the whole site)
    /// shortcut: fixed list; make it user-editable if people want to add their own sites.
    pub fn brain_rot(url: &str) -> bool {
        const ROT: [(&str, &str); 9] = [
            ("tiktok.com", ""),
            ("youtube.com", "/shorts"),
            ("instagram.com", "/reels"),
            ("instagram.com", "/reel/"),
            ("facebook.com", "/reel"),
            ("snapchat.com", "/spotlight"),
            ("likee.video", ""),
            ("triller.co", ""),
            ("kwai.com", ""),
        ];
        let Some(rest) = url.strip_prefix("https://").or_else(|| url.strip_prefix("http://")) else { return false };
        let (host, path) = rest.split_at(rest.find(['/', '?', '#']).unwrap_or(rest.len()));
        let host = host.rsplit_once('@').map_or(host, |(_, h)| h).split(':').next().unwrap_or("").to_ascii_lowercase();
        let path = path.to_ascii_lowercase();
        ROT.iter().any(|(d, p)| {
            let on_site = host == *d || host.ends_with(&format!(".{d}"));
            // YouTube channel pages have a Shorts tab too: /@name/shorts
            on_site && (path.starts_with(p) || (*d == "youtube.com" && path.contains("/shorts")))
        })
    }

    /// Address-bar text -> URL: rb:// pages, full URLs, bare hosts, else a search.
    pub fn to_url(&self, text: &str) -> String {
        let t = text.trim();
        if let Some(page) = t.strip_prefix("rb://") {
            format!("{INTERNAL}#{page}")
        } else if let Some((scheme, _)) = t.split_once("://") {
            // Only real page schemes: a pasted `javascript:...//://` or `edge://` link must not run.
            if matches!(scheme.to_ascii_lowercase().as_str(), "http" | "https" | "file") { t.to_string() } else { self.search_url(t) }
        } else if t == "about:blank" {
            t.to_string()
        } else if Path::new(t).is_absolute() && Path::new(t).exists() {
            format!("file:///{}", t.replace('\\', "/"))
        } else if (t.contains('.') || t.starts_with("localhost")) && !t.contains(' ') {
            format!("https://{t}")
        } else {
            self.search_url(t)
        }
    }
}

pub struct Visit {
    pub time: u64,
    pub url: String,
    pub title: String,
}

#[derive(Debug, PartialEq, Default)]
pub struct SessWin {
    pub x: i32,
    pub y: i32,
    pub w: u32,
    pub h: u32,
    pub max: bool,
    pub active: usize,
    /// (pinned, url)
    pub tabs: Vec<(bool, String)>,
}

pub struct Store {
    pub dir: PathBuf,
    /// (title, url, folder); folder "" = straight on the bookmarks bar.
    pub bookmarks: Vec<(String, String, String)>,
    pub history: Vec<Visit>,
}

impl Store {
    pub fn load(dir: &Path) -> (Store, Settings, Vec<SessWin>) {
        let _ = fs::create_dir_all(dir);
        let read = |f: &str| fs::read_to_string(dir.join(f)).unwrap_or_default();
        let bookmarks = read("bookmarks.tsv")
            .lines()
            .filter_map(|l| {
                let mut f = l.split('\t');
                Some((f.next()?.to_string(), f.next()?.to_string(), f.next().unwrap_or("").to_string()))
            })
            .filter(|(_, u, _)| u.starts_with("https://") || u.starts_with("http://"))
            .collect();
        let mut history: Vec<Visit> = read("history.tsv").lines().filter_map(parse_visit).collect();
        let store_dir = dir.to_path_buf();
        if history.len() > MAX_HISTORY {
            history.drain(..history.len() - MAX_HISTORY);
            let mut s = String::new();
            for v in &history {
                s += &format_visit(v);
            }
            write_atomic(&store_dir.join("history.tsv"), &s);
        }
        let store = Store { dir: store_dir, bookmarks, history };
        (store, Settings::parse(&read("settings.txt")), parse_session(&read("session.txt")))
    }

    pub fn save_settings(&self, s: &Settings) {
        write_atomic(&self.dir.join("settings.txt"), &s.format());
    }

    pub fn save_bookmarks(&self) {
        let mut s = String::new();
        for (t, u, f) in &self.bookmarks {
            let _ = writeln!(s, "{}\t{}\t{}", clean(t), clean(u), clean(f));
        }
        write_atomic(&self.dir.join("bookmarks.tsv"), &s);
    }

    pub fn save_session(&self, wins: &[SessWin]) {
        write_atomic(&self.dir.join("session.txt"), &format_session(wins));
    }

    pub fn is_bookmarked(&self, url: &str) -> bool {
        self.bookmarks.iter().any(|(_, u, _)| u == url)
    }

    /// Append-only: one line per visit, so a busy session never rewrites the whole file.
    pub fn add_visit(&mut self, url: &str, title: &str) {
        // A page flipping pushState/title in a loop must not fill the disk.
        if self.history.last().is_some_and(|l| l.url == url) {
            return;
        }
        if self.history.len() >= MAX_HISTORY + MAX_HISTORY / 10 {
            self.history.drain(..MAX_HISTORY / 10); // file is trimmed to match on next start
        }
        let v = Visit { time: now(), url: url.into(), title: title.chars().take(512).collect() };
        if let Ok(mut f) = fs::OpenOptions::new().create(true).append(true).open(self.dir.join("history.tsv")) {
            let _ = f.write_all(format_visit(&v).as_bytes());
        }
        self.history.push(v);
    }

    /// Merge imported data; returns (new bookmarks, new history entries). Re-importing adds only what is new.
    /// A bookmark already here but loose on the bar takes the folder it has in the other browser.
    pub fn import(&mut self, bms: Vec<(String, String, String)>, visits: Vec<Visit>) -> (usize, usize) {
        let mut nb = 0;
        for (t, u, f) in bms {
            match self.bookmarks.iter_mut().find(|b| b.1 == u) {
                None => self.bookmarks.push((t, u, f)),
                Some(b) if b.2.is_empty() && !f.is_empty() => b.2 = f,
                Some(_) => continue,
            }
            nb += 1;
        }
        if nb > 0 {
            self.save_bookmarks();
        }
        let seen: std::collections::HashSet<(u64, &str)> = self.history.iter().map(|v| (v.time, v.url.as_str())).collect();
        let mut new: Vec<Visit> = visits.into_iter().filter(|v| !seen.contains(&(v.time, v.url.as_str()))).collect();
        drop(seen);
        let nh = new.len();
        if nh > 0 {
            self.history.append(&mut new);
            self.history.sort_by_key(|v| v.time);
            if self.history.len() > MAX_HISTORY {
                self.history.drain(..self.history.len() - MAX_HISTORY);
            }
            let s: String = self.history.iter().map(format_visit).collect();
            write_atomic(&self.dir.join("history.tsv"), &s);
        }
        (nb, nh)
    }

    pub fn clear_history(&mut self) {
        self.history.clear();
        let _ = fs::write(self.dir.join("history.tsv"), "");
    }

    /// Up to 8 URLs from bookmarks + history containing `q`, most visited first.
    pub fn suggest(&self, q: &str) -> Vec<String> {
        let q = q.trim().to_lowercase();
        if q.is_empty() {
            return vec![];
        }
        let mut score: HashMap<&str, u32> = HashMap::new();
        for (t, u, _) in &self.bookmarks {
            if u.to_lowercase().contains(&q) || t.to_lowercase().contains(&q) {
                *score.entry(u).or_default() += 100;
            }
        }
        for v in &self.history {
            if v.url.to_lowercase().contains(&q) || v.title.to_lowercase().contains(&q) {
                *score.entry(&v.url).or_default() += 1;
            }
        }
        let mut list: Vec<_> = score.into_iter().collect();
        list.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.len().cmp(&b.0.len())));
        list.into_iter().take(8).map(|(u, _)| u.to_string()).collect()
    }
}

pub fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

fn parse_visit(l: &str) -> Option<Visit> {
    let mut p = l.splitn(3, '\t');
    Some(Visit { time: p.next()?.parse().ok()?, url: p.next()?.into(), title: p.next().unwrap_or("").into() })
}

fn format_visit(v: &Visit) -> String {
    format!("{}\t{}\t{}\n", v.time, clean(&v.url), clean(&v.title))
}

/// Strip separators so a field can't break the line format.
fn clean(s: &str) -> String {
    s.replace(['\t', '\n', '\r'], " ")
}

/// tmp + rename: a crash mid-write never leaves a half file.
fn write_atomic(path: &Path, data: &str) {
    let tmp = path.with_extension("tmp");
    if fs::write(&tmp, data).is_ok() {
        let _ = fs::rename(&tmp, path);
    }
}

/// URLs a tab may hold across restarts (no edge://, javascript:, data: ...).
fn is_page_url(u: &str) -> bool {
    u.starts_with("https://") || u.starts_with("http://") || u.starts_with("file:///") || u == "about:blank"
}

/// Hosts that never get upgraded to https (no public certificate is possible there).
pub fn is_local(h: &str) -> bool {
    let n = |i: usize| h.split('.').nth(i).and_then(|x| x.parse::<u8>().ok());
    !h.contains('.')
        || h.starts_with('[')
        || [".localhost", ".local", ".test", ".internal", ".lan", ".home.arpa"].iter().any(|s| h.ends_with(s))
        || h.starts_with("10.")
        || h.starts_with("127.")
        || h.starts_with("192.168.")
        || h.starts_with("169.254.")
        || (n(0) == Some(172) && n(1).is_some_and(|x| (16..32).contains(&x)))
}

fn is_tracker_param(k: &str) -> bool {
    k.starts_with("utm_")
        || matches!(k, "fbclid" | "gclid" | "dclid" | "gbraid" | "wbraid" | "msclkid" | "yclid" | "twclid" | "ttclid" | "igshid" | "mc_eid" | "_hsenc" | "_hsmi" | "mkt_tok")
}

/// HTTPS-first + tracking-parameter stripping. Some(new) when the navigation should be redirected.
pub fn rewrite_url(url: &str, https_fail: &HashSet<String>) -> Option<String> {
    let mut u = url.to_string();
    if let Some(rest) = url.strip_prefix("http://") {
        let h = host(url);
        let has_port = rest.split(['/', '?', '#']).next().unwrap_or("").rsplit_once('@').map_or(rest, |(_, a)| a).contains(':');
        if !is_local(h) && !has_port && !https_fail.contains(h) {
            u = format!("https://{rest}");
        }
    }
    if let Some((base, rest)) = u.clone().split_once('?') {
        let (q, frag) = rest.split_once('#').map_or((rest, None), |(q, f)| (q, Some(f)));
        let parts: Vec<&str> = q.split('&').collect();
        let kept: Vec<&str> = parts.iter().copied().filter(|p| !is_tracker_param(p.split('=').next().unwrap_or(""))).collect();
        if kept.len() != parts.len() {
            u = base.to_string();
            if !kept.is_empty() {
                u = format!("{u}?{}", kept.join("&"));
            }
            if let Some(f) = frag {
                u = format!("{u}#{f}");
            }
        }
    }
    (u != url).then_some(u)
}

pub fn parse_session(s: &str) -> Vec<SessWin> {
    let mut wins: Vec<SessWin> = vec![];
    for l in s.lines() {
        if let Some(rest) = l.strip_prefix("W ") {
            let n: Vec<i64> = rest.split(' ').filter_map(|x| x.parse().ok()).collect();
            if let [x, y, w, h, max, active] = n[..] {
                wins.push(SessWin {
                    x: x as i32,
                    y: y as i32,
                    w: w.clamp(200, 20_000) as u32,
                    h: h.clamp(150, 20_000) as u32,
                    max: max == 1,
                    active: active.max(0) as usize,
                    tabs: vec![],
                });
            }
        } else if let (Some(w), Some((kind, url))) = (wins.last_mut(), l.split_once(' ')) {
            if (kind == "T" || kind == "P") && is_page_url(url) {
                w.tabs.push((kind == "P", url.into()));
            }
        }
    }
    wins.retain(|w| !w.tabs.is_empty());
    for w in &mut wins {
        w.active = w.active.min(w.tabs.len() - 1);
    }
    wins
}

pub fn format_session(wins: &[SessWin]) -> String {
    let mut s = String::new();
    for w in wins {
        let _ = writeln!(s, "W {} {} {} {} {} {}", w.x, w.y, w.w, w.h, w.max as u8, w.active);
        for (pinned, url) in &w.tabs {
            let _ = writeln!(s, "{} {}", if *pinned { "P" } else { "T" }, clean(url));
        }
    }
    s
}

/// Host part of a URL ("https://a.b:8080/x" -> "a.b").
pub fn host(url: &str) -> &str {
    let rest = url.split_once("://").map_or(url, |(_, r)| r);
    let auth = rest.split(['/', '?', '#']).next().unwrap_or("");
    let auth = auth.rsplit_once('@').map_or(auth, |(_, h)| h);
    if auth.starts_with('[') {
        return auth.split_inclusive(']').next().unwrap_or(auth);
    }
    auth.split(':').next().unwrap_or(auth)
}

/// What the address bar shows: internal pages as rb://name.
pub fn display_url(url: &str) -> String {
    match url.strip_prefix(INTERNAL) {
        Some(rest) => format!("rb://{}", rest.trim_start_matches('#')),
        None => url.to_string(),
    }
}

/// JS/JSON string literal. Page-controlled text lands in privileged UI, so escape all but safe ASCII.
pub fn js_str(s: &str) -> String {
    let mut o = String::with_capacity(s.len() + 2);
    o.push('"');
    for u in s.encode_utf16() {
        match u {
            0x20..=0x7e if !matches!(u as u8, b'"' | b'\\' | b'<' | b'>' | b'&' | b'\'') => o.push(u as u8 as char),
            _ => {
                let _ = write!(o, "\\u{u:04x}");
            }
        }
    }
    o.push('"');
    o
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn address_bar() {
        let s = Settings::default();
        assert_eq!(s.to_url("example.com"), "https://example.com");
        assert_eq!(s.to_url("http://x.y/z"), "http://x.y/z");
        assert_eq!(s.to_url("rb://history"), "https://rb.localhost/#history");
        assert_eq!(s.to_url("rust & c++"), "https://duckduckgo.com/?q=rust+%26+c%2B%2B");
        let g = Settings { search: "google".into(), ..Default::default() };
        assert_eq!(g.to_url("a b"), "https://www.google.com/search?q=a+b");
    }

    #[test]
    fn settings_round_trip_and_reject_junk() {
        let mut s = Settings { adblock: false, home: "https://x.com/".into(), ..Default::default() };
        s.allow.insert("news.com".into());
        s.zoom.insert("a.com".into(), 1.25);
        assert_eq!(Settings::parse(&s.format()), s);
        let bad = Settings::parse("search=evil\nhome=javascript:alert(1)\nzoom=a.com 99\nzoom=b.com NaN");
        assert_eq!(bad, Settings::default());
    }

    #[test]
    fn session_round_trip() {
        let w = vec![
            SessWin { x: -5, y: 10, w: 1280, h: 800, max: true, active: 1, tabs: vec![(true, "https://a/".into()), (false, "https://b/?x=1 2".into())] },
            SessWin { x: 0, y: 0, w: 900, h: 700, max: false, active: 0, tabs: vec![(false, "https://c/".into())] },
        ];
        assert_eq!(parse_session(&format_session(&w)), w);
        assert_eq!(parse_session("garbage\nW 1 2\nT x"), vec![]);
        assert_eq!(parse_session("W 0 0 800 600 0 9\nT https://a/")[0].active, 0);
    }

    #[test]
    fn gx_settings_roundtrip() {
        let mut s = Settings { ram_mb: 2048, net_mbps: 5, sidebar: false, theme: "dark".into(), ..Default::default() };
        assert_eq!(Settings::parse(&s.format()).theme, "dark");
        assert_eq!(Settings::parse("theme=purple").theme, "auto"); // unknown values fall back
        s.panels = vec!["https://a.com/x".into()];
        let r = Settings::parse(&s.format());
        assert_eq!((r.ram_mb, r.net_mbps, r.sidebar, r.panels), (2048, 5, false, vec!["https://a.com/x".to_string()]));
        s.panels.clear();
        assert!(Settings::parse(&s.format()).panels.is_empty()); // removing every panel sticks
        assert!(Settings::parse("").ask_default);
        assert!(!Settings::parse("").lockin && Settings::parse("lockin=1").lockin);
        for u in ["https://www.tiktok.com/@x", "https://m.youtube.com/shorts/abc", "https://www.youtube.com/@mr/shorts",
                  "https://www.instagram.com/reels/", "https://instagram.com/reel/xyz", "https://www.facebook.com/reel/1"] {
            assert!(Settings::brain_rot(u), "{u}");
        }
        for u in ["https://www.youtube.com/watch?v=shorts", "https://www.instagram.com/p/abc", "https://nottiktok.com/",
                  "https://example.com/?u=tiktok.com", "rb://settings"] {
            assert!(!Settings::brain_rot(u), "{u}");
        }
        assert!(Settings::parse("").ask_save);
        (s.ask_save, s.save_dir) = (false, r"D:\My files=1".into());
        let r = Settings::parse(&s.format());
        assert_eq!((r.ask_save, r.save_dir.as_str()), (false, r"D:\My files=1"));
        s.ask_default = false;
        assert!(!Settings::parse(&s.format()).ask_default);
        assert_eq!(Settings::parse("").panels.len(), 4); // fresh profile gets the defaults
    }

    #[test]
    fn rewrites() {
        let none = HashSet::new();
        assert_eq!(rewrite_url("http://example.com/a?x=1", &none).as_deref(), Some("https://example.com/a?x=1"));
        assert_eq!(rewrite_url("https://a.com/?utm_source=x&id=5&fbclid=y#top", &none).as_deref(), Some("https://a.com/?id=5#top"));
        assert_eq!(rewrite_url("https://a.com/?utm_source=x", &none).as_deref(), Some("https://a.com/"));
        assert_eq!(rewrite_url("https://a.com/?id=5", &none), None);
        for local in ["http://localhost:3000/", "http://192.168.1.1/", "http://router/", "http://172.20.0.1/", "http://example.com:8080/"] {
            assert_eq!(rewrite_url(local, &none), None, "{local}");
        }
        let failed: HashSet<String> = ["old.example".to_string()].into();
        assert_eq!(rewrite_url("http://old.example/", &failed), None);
        let s = Settings::default();
        assert!(s.to_url("javascript:alert(1)//://").starts_with("https://duckduckgo.com/"));
        assert!(s.to_url("edge://settings").starts_with("https://duckduckgo.com/"));
        assert_eq!(s.to_url("HTTPS://a.com"), "HTTPS://a.com");
        assert_eq!(parse_session("W 0 0 800 600 0 0\nT javascript:alert(1)\nT edge://crash\nT https://ok.com/")[0].tabs, vec![(false, "https://ok.com/".to_string())]);
    }

    #[test]
    fn hosts() {
        assert_eq!(host("https://user:pw@a.b.com:8080/x?y#z"), "a.b.com");
        assert_eq!(host("http://[::1]:80/"), "[::1]");
        assert_eq!(host("https://rb.localhost/#history"), "rb.localhost");
        assert_eq!(display_url("https://rb.localhost/#settings"), "rb://settings");
    }

    #[test]
    fn js_str_escapes_hostile_text() {
        let out = js_str("a\"</script><img onerror=x>\\\n\u{2028}\u{e9}'&");
        assert!(!out[1..out.len() - 1].contains(['"', '<', '>', '\n', '\u{2028}', '\'', '&']));
        assert_eq!(js_str("Hi \"x\""), "\"Hi \\u0022x\\u0022\"");
    }

    #[test]
    fn suggestions_rank_bookmarks_then_visits() {
        let dir = std::env::temp_dir().join(format!("rb-test-{}", now() ^ std::process::id() as u64));
        let (mut st, _, _) = Store::load(&dir);
        st.add_visit("https://rust-lang.org/", "Rust");
        st.add_visit("https://docs.rs/", "Docs rust");
        st.add_visit("https://rust-lang.org/", "Rust");
        st.add_visit("https://rust-lang.org/", "Rust"); // back-to-back repeat (pushState loop): dropped
        st.bookmarks.push(("Crates".into(), "https://crates.io/rust".into(), String::new()));
        assert_eq!(st.suggest("RUST"), ["https://crates.io/rust", "https://rust-lang.org/", "https://docs.rs/"]);
        let (reloaded, _, _) = Store::load(&dir);
        assert_eq!(reloaded.history.len(), 3);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn bookmark_folders_load_save_and_import() {
        let dir = std::env::temp_dir().join(format!("rb-bm-{}", now() ^ std::process::id() as u64));
        let _ = fs::create_dir_all(&dir);
        // Files from before folders have two columns.
        fs::write(dir.join("bookmarks.tsv"), "A\thttps://a.example/\nB\thttps://b.example/\tWork\n").unwrap();
        let (mut st, _, _) = Store::load(&dir);
        let b = |t: &str, u: &str, f: &str| (t.to_string(), u.to_string(), f.to_string());
        assert_eq!(st.bookmarks, [b("A", "https://a.example/", ""), b("B", "https://b.example/", "Work")]);
        // Import files a loose bookmark into its folder, keeps one the user already filed, adds new ones.
        let n = st.import(vec![b("A", "https://a.example/", "News"), b("B", "https://b.example/", "Other"), b("C", "https://c.example/", "")], vec![]);
        assert_eq!(n.0, 2);
        st.save_bookmarks();
        let (re, _, _) = Store::load(&dir);
        assert_eq!(re.bookmarks, [b("A", "https://a.example/", "News"), b("B", "https://b.example/", "Work"), b("C", "https://c.example/", "")]);
        let _ = fs::remove_dir_all(dir);
    }
}
