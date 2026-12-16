//! The strip under the toolbar: save-as, download progress and results, permission requests and page
//! dialogs, plus the page right-click menu. Replaces WebView2's stock pop-ups, which can't take our skin.

use std::{
    fmt::Write as _,
    os::windows::{fs::OpenOptionsExt, process::CommandExt},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use tao::{event_loop::EventLoopWindowTarget, platform::windows::WindowExtWindows, window::UserAttentionType};
use webview2_com::Microsoft::Web::WebView2::Win32::*;
use wry::{WebView, WebViewExtWindows};

use crate::{
    App, BREAKAWAY, Download, Ev, explorer,
    hooks::{self, Defer, MenuEntry},
    is_executable,
    store::{INTERNAL, host, js_str},
};

const ROW: f64 = 36.0;
/// Page dialogs get more room: their text can be several lines.
const TALL: f64 = 92.0;
/// How long "finished" / "didn't finish" stays up.
const NOTE: Duration = Duration::from_secs(12);
/// How often a download WebView2 no longer reports on is checked on disk.
const DISK_EVERY: Duration = Duration::from_millis(500);
/// Such a download with a file nobody writes to: given up after this long (the engine may be between retries).
const GIVE_UP: Duration = Duration::from_secs(15);

/// A question waiting for the user. Dropping it releases the page (see `Defer`).
pub struct Ask {
    id: u32,
    /// Key of the window that shows it.
    win: u32,
    tab: u32,
    q: Question,
    _defer: Defer,
}

enum Question {
    Save { args: ICoreWebView2DownloadStartingEventArgs, op: ICoreWebView2DownloadOperation, path: PathBuf, size: i64 },
    Permission { args: ICoreWebView2PermissionRequestedEventArgs, host: String, what: &'static str },
    Dialog { args: ICoreWebView2ScriptDialogOpeningEventArgs, host: String, info: hooks::DialogInfo },
}

impl Ask {
    fn refuse(self) {
        match &self.q {
            Question::Save { args, .. } => {
                let _ = unsafe { args.SetCancel(true) };
            }
            Question::Permission { args, .. } => unsafe { hooks::answer_permission(args, false, false) },
            Question::Dialog { .. } => {} // not accepted = Cancel
        }
    }
}

/// A view whose tab is gone but whose download is still running.
pub struct Parked {
    tab: u32,
    win: u32,
    view: WebView,
}

/// A file name that is safe to join to a folder: no path parts, control or direction-override characters.
fn clean_name(name: &str) -> Option<String> {
    let bad = |c: char| c.is_control() || "<>:\"/\\|?*".contains(c) || matches!(c, '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}');
    let n: String = name.chars().filter(|c| !bad(*c)).take(180).collect();
    let n = n.trim().trim_end_matches(['.', ' ']);
    let stem = n.split('.').next().unwrap_or("").trim_end().to_ascii_uppercase();
    let device = matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || (stem.len() == 4 && (stem.starts_with("COM") || stem.starts_with("LPT")) && stem.ends_with(|c: char| c.is_ascii_digit()));
    match n {
        "" => None,
        n if device => Some(format!("_{n}")),
        n => Some(n.into()),
    }
}

/// `dir\name`, or `dir\name (1)`... when that is taken.
fn free_path(dir: &Path, name: &str, taken: impl Fn(&Path) -> bool) -> PathBuf {
    let (stem, ext) = match name.rsplit_once('.') {
        Some((s, e)) if !s.is_empty() => (s, format!(".{e}")),
        _ => (name, String::new()),
    };
    let first = dir.join(name);
    if !taken(&first) {
        return first;
    }
    (1..).map(|i| dir.join(format!("{stem} ({i}){ext}"))).find(|p| !taken(p)).unwrap_or(first)
}

fn file_name(p: &str) -> &str {
    p.rsplit(['\\', '/']).next().unwrap_or("")
}

/// Size so far, and whether it is complete: opening it while refusing other writers fails until the
/// browser lets go of it. None = no such file (yet).
fn on_disk(path: &str) -> Option<(i64, bool)> {
    const SHARE_READ_DELETE: u32 = 1 | 4;
    // Through a handle: the folder's own size column is stale while a file is being written.
    let size = std::fs::File::open(path).ok()?.metadata().ok()?.len() as i64;
    Some((size, std::fs::OpenOptions::new().read(true).share_mode(SHARE_READ_DELETE).open(path).is_ok()))
}

impl App {
    /// Window holding tab (or docked panel, or parked download) `id`, and whether its page is on screen.
    fn page_at(&self, id: u32) -> Option<(usize, bool)> {
        if let Some((wi, ti)) = self.find_tab(id) {
            return Some((wi, ti == self.wins[wi].active));
        }
        for (wi, w) in self.wins.iter().enumerate() {
            if let Some(p) = w.panels.iter().find(|p| p.2 == id) {
                return Some((wi, w.panel.as_deref() == Some(p.0.as_str())));
            }
        }
        let key = self.parked.iter().find(|p| p.tab == id)?.win;
        Some((self.wins.iter().position(|w| w.key == key)?, false))
    }

    /// The question window `wi` shows now. Permissions and dialogs wait until their page is on screen.
    fn question(&self, wi: usize) -> Option<&Ask> {
        self.asks.iter().find(|a| a.win == self.wins[wi].key && (matches!(a.q, Question::Save { .. }) || self.page_at(a.tab).is_some_and(|(_, shown)| shown)))
    }

    pub fn has_question(&self, wi: usize) -> bool {
        self.question(wi).is_some()
    }

    /// Downloads a window may show: private ones stay in their own window.
    pub fn downloads_of(&self, wi: usize) -> impl Iterator<Item = &Download> {
        let w = &self.wins[wi];
        let own = w.private.then_some(w.key);
        self.downloads.iter().filter(move |d| d.private == own)
    }

    /// What the strip shows in window `wi`: (height, argument for the bar's setStrip).
    fn strip(&self, wi: usize) -> (f64, String) {
        if let Some(a) = self.question(wi) {
            return match &a.q {
                Question::Save { path, size, .. } => {
                    let dir = path.parent().unwrap_or(path).display().to_string();
                    let name = js_str(file_name(&path.display().to_string()));
                    (ROW, format!("{{k:'save',id:{},name:{name},dir:{},full:{},size:{size}}}", a.id, js_str(file_name(&dir)), js_str(&dir)))
                }
                Question::Permission { host, what, .. } => (ROW, format!("{{k:'perm',id:{},host:{},what:{}}}", a.id, js_str(host), js_str(what))),
                Question::Dialog { host, info, .. } => {
                    (TALL, format!("{{k:'dialog',id:{},kind:'{}',host:{},text:{},def:{}}}", a.id, info.kind, js_str(host), js_str(&info.text), js_str(&info.default)))
                }
            };
        }
        if let Some(d) = self.downloads_of(wi).filter(|d| d.note.is_some()).last() {
            let i = &d.info;
            let (ok, again, open) = (i.state == "done", i.state == "paused", !is_executable(&i.path));
            return (ROW, format!("{{k:'note',id:{},name:{},ok:{ok},again:{again},open:{open},why:{}}}", d.id, js_str(file_name(&i.path)), js_str(i.broke)));
        }
        let run: Vec<_> = self.downloads_of(wi).filter(|d| d.info.state == "active" && !d.hidden).collect();
        if let Some(d) = run.last() {
            let (got, total) = totals(&run);
            return (ROW, format!("{{k:'dl',id:{},n:{},name:{},stop:{},got:{got},total:{total}}}", d.id, run.len(), js_str(file_name(&d.info.path)), !d.orphan));
        }
        if self.ask_row() { (ROW, "{k:'default',id:0}".into()) } else { (0.0, "null".into()) }
    }

    /// Redraw every strip; move the page only where the strip's height changed.
    pub fn refresh_strips(&mut self) {
        for wi in 0..self.wins.len() {
            let (h, js) = self.strip(wi);
            let _ = self.wins[wi].bar.evaluate_script(&format!("setStrip({js})"));
            if self.wins[wi].strip_h != h {
                self.wins[wi].strip_h = h;
                self.layout(wi);
            }
        }
    }

    /// Timed work: follow orphaned downloads on disk and take finished notes down. Returns the next deadline.
    pub fn strip_tick(&mut self) -> Option<Instant> {
        let mut now = Instant::now();
        let follow = |d: &Download| d.orphan && d.info.state == "active";
        if self.downloads.iter().any(follow) && self.dl_ui.elapsed() >= DISK_EVERY {
            let mut ended = vec![];
            for d in self.downloads.iter_mut().filter(|d| follow(d)) {
                let file = on_disk(&d.info.path);
                if let Some((size, _)) = file {
                    d.info.received = size;
                }
                if matches!(file, Some((_, false))) {
                    d.quiet = None; // being written
                    continue;
                }
                let quiet = d.quiet.get_or_insert(now).elapsed();
                // shortcut: with no size from the site, a drop looks like the end; nothing on disk tells them apart.
                let whole = file.is_some_and(|(size, _)| if d.info.total > 0 { size >= d.info.total } else { quiet >= DISK_EVERY * 4 });
                if whole || quiet >= GIVE_UP {
                    (d.info.state, d.info.broke) = if whole { ("done", "") } else { ("failed", "the connection dropped") };
                    ended.push(d.id);
                }
            }
            ended.into_iter().for_each(|id| self.settled(id));
            self.dl_ui = Instant::now();
            self.refresh_downloads();
            now = self.dl_ui;
        }
        let mut gone = false;
        for d in self.downloads.iter_mut().filter(|d| d.note.is_some_and(|t| t <= now)) {
            d.note = None;
            gone = true;
        }
        if gone {
            self.refresh_strips();
        }
        let poll = self.downloads.iter().any(follow).then(|| self.dl_ui + DISK_EVERY);
        self.downloads.iter().filter_map(|d| d.note).chain(poll).min()
    }

    fn ask(&mut self, wi: usize, tab: u32, q: Question, defer: Defer) {
        self.next_id += 1;
        let id = self.next_id;
        let dialog = matches!(q, Question::Dialog { .. });
        self.asks.push(Ask { id, win: self.wins[wi].key, tab, q, _defer: defer });
        self.refresh_strips();
        // Only page dialogs take the keyboard (the page is stopped anyway). A permission or a download must
        // never catch a key the user meant for the page.
        if dialog && self.question(wi).is_some_and(|a| a.id == id) {
            let _ = self.wins[wi].bar.focus();
            let _ = self.wins[wi].bar.evaluate_script("stripFocus()");
        }
    }

    /// Refuse what a closed or navigated page was still asking. `all`: also its unanswered downloads.
    pub fn drop_asks(&mut self, tab: u32, all: bool) {
        let (gone, keep): (Vec<_>, Vec<_>) = self.asks.drain(..).partition(|a| a.tab == tab && (all || !matches!(a.q, Question::Save { .. })));
        self.asks = keep;
        if !gone.is_empty() {
            gone.into_iter().for_each(Ask::refuse);
            self.refresh_strips();
        }
    }

    pub fn permission(&mut self, tab: u32, args: ICoreWebView2PermissionRequestedEventArgs, host: String, what: &'static str, defer: Defer) {
        match self.page_at(tab) {
            // Every file is asked about anyway, so "may this site download several files?" adds nothing.
            Some(_) if what == hooks::MULTI && self.settings.borrow().ask_save => unsafe { hooks::answer_permission(&args, true, false) },
            Some((wi, _)) => self.ask(wi, tab, Question::Permission { args, host, what }, defer),
            None => unsafe { hooks::answer_permission(&args, false, false) },
        }
    }

    pub fn dialog(&mut self, tab: u32, args: ICoreWebView2ScriptDialogOpeningEventArgs, info: hooks::DialogInfo, defer: Defer) {
        let Some((wi, _)) = self.page_at(tab) else { return };
        let host = if info.url.starts_with(INTERNAL) { "SimplyBrowse" } else { host(&info.url) }.to_string();
        self.ask(wi, tab, Question::Dialog { args, host, info }, defer);
    }

    pub fn download_starting(&mut self, tab: u32, args: ICoreWebView2DownloadStartingEventArgs, defer: Defer) {
        let Some((wi, _)) = self.page_at(tab) else { return }; // page already gone: saved to the default folder
        let Ok(op) = (unsafe { args.DownloadOperation() }) else { return };
        let Ok(info) = (unsafe { hooks::download_info(&op) }) else { return };
        // The connection dropped and the engine starts over by itself, as a new download: same answer, same file.
        // A restarted one sends no progress events, so it is followed on disk from here on.
        if let Some(d) = self.downloads.iter_mut().find(|d| d.tab == tab && d.info.url == info.url && (d.retry || !d.info.broke.is_empty())) {
            let _ = unsafe { args.SetResultFilePath(&windows::core::HSTRING::from(d.info.path.as_str())) };
            (d.op, d.retry, d.orphan, d.note) = (op, true, true, None);
            d.quiet = None;
            (d.info.state, d.info.broke, d.info.received) = ("active", "", 0);
            self.refresh_downloads();
            return;
        }
        // A page may not flood the disk: at most 8 at once, unanswered ones included.
        let waiting = self.asks.iter().filter(|a| matches!(a.q, Question::Save { .. })).count();
        if waiting + self.downloads.iter().filter(|d| d.info.state == "active").count() >= 8 {
            let _ = unsafe { args.SetCancel(true) };
            return;
        }
        let default = PathBuf::from(&info.path);
        let (saved, ask) = (PathBuf::from(&self.settings.borrow().save_dir), self.settings.borrow().ask_save);
        let dir = if saved.is_dir() { saved } else { default.parent().unwrap_or(Path::new("")).into() };
        let path = dir.join(clean_name(file_name(&info.path)).unwrap_or_else(|| "download".into()));
        if ask {
            self.ask(wi, tab, Question::Save { args, op, path, size: info.total }, defer);
        } else {
            let to = self.free(&dir, file_name(&path.display().to_string()));
            self.start_download(wi, tab, &args, op, &to);
        }
    }

    fn free(&self, dir: &Path, name: &str) -> PathBuf {
        free_path(dir, name, |p| p.exists() || self.downloads.iter().any(|d| d.info.state == "active" && Path::new(&d.info.path) == p))
    }

    fn start_download(&mut self, wi: usize, tab: u32, args: &ICoreWebView2DownloadStartingEventArgs, op: ICoreWebView2DownloadOperation, path: &Path) {
        let _ = unsafe { args.SetResultFilePath(&windows::core::HSTRING::from(path)) };
        if self.downloads.len() >= 50
            && let Some(i) = self.downloads.iter().position(|d| d.info.state == "done" || d.info.state == "failed")
        {
            self.downloads.remove(i);
        }
        let Ok(mut info) = (unsafe { hooks::download_info(&op) }) else { return };
        info.path = path.display().to_string();
        self.next_id += 1;
        let id = self.next_id;
        let _ = unsafe { hooks::hook_download(&op, &self.proxy, id) };
        let private = self.wins[wi].private.then_some(self.wins[wi].key);
        self.downloads.push(Download { id, op, info, tab, private, note: None, hidden: false, orphan: false, retry: false, quiet: None });
        self.refresh_downloads();
    }

    pub fn download_update(&mut self, id: u32, state_changed: bool) {
        let Some(d) = self.downloads.iter_mut().find(|d| d.id == id && !d.orphan) else { return };
        let before = d.info.state;
        if let Ok(info) = unsafe { hooks::download_info(&d.op) } {
            d.retry |= info.state == "active" && info.received == 0 && d.info.received > 0;
            d.info = info;
        }
        let now = d.info.state;
        if now == "active" {
            d.note = None;
        } else if before == "active" && (now == "done" || !d.info.broke.is_empty()) {
            self.settled(id);
        }
        // Progress events come per chunk; redraw at most ~4x/s.
        if state_changed || self.dl_ui.elapsed().as_millis() > 250 {
            self.dl_ui = Instant::now();
            self.refresh_downloads();
        }
        if state_changed {
            self.sweep_parked();
        }
    }

    /// A download ended by itself: say so.
    fn settled(&mut self, id: u32) {
        let Some(d) = self.downloads.iter_mut().find(|d| d.id == id) else { return };
        d.note = Some(Instant::now() + NOTE);
        let private = d.private;
        // Finished while the user is in another app: the taskbar button lights up.
        if let Some(w) = self.wins.iter().find(|w| private.map_or(!w.private, |k| k == w.key))
            && !unsafe { hooks::is_foreground(w.window.hwnd()) }
        {
            w.window.request_user_attention(Some(UserAttentionType::Informational));
        }
    }

    fn sweep_parked(&mut self) {
        let busy: Vec<u32> = self.parked.iter().map(|p| p.tab).filter(|t| self.busy(*t)).collect();
        self.parked.retain(|p| busy.contains(&p.tab));
    }

    /// Strip and downloads page buttons.
    pub fn download_action(&mut self, action: &str, id: u32) {
        let Some(d) = self.downloads.iter_mut().find(|d| d.id == id) else { return };
        match action {
            // Programs and scripts are never launched from here, only shown in their folder.
            "open" if d.info.state == "done" && !is_executable(&d.info.path) => {
                let _ = std::process::Command::new(explorer()).creation_flags(BREAKAWAY).arg(&d.info.path).spawn();
            }
            "open" | "folder" => {
                let _ = std::process::Command::new(explorer()).creation_flags(BREAKAWAY).raw_arg(format!("/select,\"{}\"", d.info.path)).spawn();
            }
            "pause" => {
                let _ = unsafe { d.op.Pause() };
            }
            "resume" => {
                let _ = unsafe { d.op.Resume() };
            }
            "cancel" => {
                let _ = unsafe { d.op.Cancel() };
            }
            "hide" if d.note.is_some() => {} // only this notice goes
            "hide" => {
                // Running ones leave the strip too; the toolbar button keeps showing progress.
                let own = d.private;
                self.downloads.iter_mut().filter(|d| d.private == own && d.info.state == "active").for_each(|d| d.hidden = true);
            }
            _ => return,
        }
        if action != "pause" && action != "cancel"
            && let Some(d) = self.downloads.iter_mut().find(|d| d.id == id)
        {
            d.note = None;
        }
        self.refresh_strips();
    }

    /// The user answered question `id` in window `wi`'s strip.
    pub fn answer(&mut self, wi: usize, id: u32, verb: &str, text: &str) {
        let Some(i) = self.asks.iter().position(|a| a.id == id && a.win == self.wins[wi].key) else { return };
        let mut picked = None;
        if let (Question::Save { path, .. }, "pick") = (&self.asks[i].q, verb) {
            let name = clean_name(text).unwrap_or_else(|| file_name(&path.display().to_string()).into());
            picked = unsafe { hooks::pick_save(self.wins[wi].window.hwnd(), path.parent().unwrap_or(path), &name) };
            if picked.is_none() {
                return; // closed the folder window: the question stays
            }
        }
        let a = self.asks.remove(i);
        let dialog = matches!(a.q, Question::Dialog { .. });
        match (&a.q, verb) {
            (Question::Save { args, op, path, .. }, "yes" | "pick") => {
                if let Some(dir) = picked.as_ref().and_then(|p| p.parent())
                    && !self.wins[wi].private
                {
                    self.settings.borrow_mut().save_dir = dir.display().to_string();
                    self.store.save_settings(&self.settings.borrow());
                }
                // A file picked in Windows' dialog was already confirmed there; a typed name never replaces one.
                let to = picked.unwrap_or_else(|| {
                    let name = clean_name(text).unwrap_or_else(|| file_name(&path.display().to_string()).into());
                    self.free(path.parent().unwrap_or(path), &name)
                });
                self.start_download(wi, a.tab, args, op.clone(), &to);
            }
            (Question::Permission { args, .. }, "yes" | "no") => unsafe { hooks::answer_permission(args, verb == "yes", true) },
            (Question::Dialog { args, info, .. }, "yes") => unsafe {
                if info.kind == "prompt" {
                    let _ = args.SetResultText(&windows::core::HSTRING::from(text));
                }
                let _ = args.Accept();
            },
            (Question::Save { args, .. }, _) => {
                let _ = unsafe { args.SetCancel(true) };
            }
            _ => {} // closed without an answer: a permission is asked again next time, a dialog is cancelled
        }
        drop(a); // lets the page go on
        self.sweep_parked();
        self.refresh_strips();
        if dialog && let Some(v) = self.wins[wi].tabs.get(self.wins[wi].active).and_then(|t| t.view.as_ref()) {
            let _ = v.focus();
        }
    }

    fn busy(&self, tab: u32) -> bool {
        self.downloads.iter().any(|d| d.tab == tab && !d.orphan && (d.info.state == "active" || d.info.state == "paused"))
            || self.asks.iter().any(|a| a.tab == tab && matches!(a.q, Question::Save { .. }))
    }

    /// The browser engine closed this tab itself, as it does with a new tab that turned out to be a download.
    /// The file keeps coming, but its WebView2 handle is dead (no events, no cancel): follow the file instead.
    pub fn orphan_downloads(&mut self, tab: u32) {
        self.downloads.iter_mut().filter(|d| d.tab == tab && d.info.state == "active").for_each(|d| d.orphan = true);
    }

    /// A tab is closing. Its downloads report only through its view, so a busy view stays, hidden and
    /// silent, until they end.
    pub fn retire_tab(&mut self, tab: u32, view: Option<WebView>, win: u32) {
        self.drop_asks(tab, false);
        if let Some(view) = view
            && self.busy(tab)
        {
            let _ = view.set_visible(false);
            unsafe { hooks::set_muted(&view.webview(), true) };
            self.parked.push(Parked { tab, win, view });
        }
    }

    /// Window `wi` is about to close: hand its running downloads to another normal window.
    /// With none left (or a private window) they end with it.
    pub fn retire_window(&mut self, wi: usize) {
        let (key, private) = (self.wins[wi].key, self.wins[wi].private);
        let mut views: Vec<_> = self.wins[wi].tabs.iter_mut().map(|t| (t.id, t.view.take())).collect();
        views.extend(self.wins[wi].panels.drain(..).map(|(_, v, id)| (id, Some(v))));
        for (id, view) in views {
            self.retire_tab(id, view, key);
        }
        let host = self.wins.iter().find(|w| !private && !w.private && w.key != key).map(|w| (w.key, w.window.hwnd()));
        if let Some((to, hwnd)) = host {
            for p in self.parked.iter_mut().filter(|p| p.win == key) {
                let _ = p.view.reparent(hwnd);
                p.win = to;
            }
            self.asks.iter_mut().filter(|a| a.win == key).for_each(|a| a.win = to);
        } else {
            let (gone, keep): (Vec<_>, Vec<_>) = self.asks.drain(..).partition(|a| a.win == key);
            self.asks = keep;
            gone.into_iter().for_each(Ask::refuse);
            let dead: Vec<u32> = self.parked.iter().filter(|p| p.win == key).map(|p| p.tab).collect();
            self.downloads.retain(|d| !dead.contains(&d.tab) && d.private != Some(key));
            self.parked.retain(|p| p.win != key);
        }
    }

    /// Page right-click menu in our skin. A submenu opens as a second menu at the mouse.
    pub fn page_menu(&mut self, tab: u32, entries: Vec<MenuEntry>, args: ICoreWebView2ContextMenuRequestedEventArgs, defer: Defer, target: &EventLoopWindowTarget<Ev>) {
        let Some((wi, _)) = self.page_at(tab) else { return };
        if entries.is_empty() {
            return;
        }
        let labels: Vec<String> = entries.iter().map(|e| e.label.clone()).collect();
        let items: Vec<(u32, &str)> = labels.iter().enumerate().map(|(i, l)| (if l.is_empty() { 0 } else { i as u32 + 1 }, l.as_str())).collect();
        let cb = Box::new(move |app: &mut App, wi: usize, n: u32, target: &EventLoopWindowTarget<Ev>| {
            let Some(e) = (n as usize).checked_sub(1).and_then(|i| entries.into_iter().nth(i)) else { return };
            if !e.children.is_empty() {
                return app.page_menu(tab, e.children, args, defer, target);
            }
            // Cut, Paste and friends act on the focused page.
            let w = &app.wins[wi];
            let panel = w.panels.iter().find(|p| p.2 == tab).map(|p| &p.1);
            if let Some(v) = panel.or_else(|| w.tabs.iter().find(|t| t.id == tab)?.view.as_ref()) {
                let _ = v.focus();
            }
            let _ = unsafe { args.SetSelectedCommandId(e.command) };
            drop(defer);
        });
        self.show_menu(wi, &items, false, target, cb);
    }
}

/// Received and expected bytes of several downloads; expected is 0 when any size is unknown.
pub fn totals(list: &[&Download]) -> (i64, i64) {
    let known = list.iter().all(|d| d.info.total > 0);
    (list.iter().map(|d| d.info.received).sum(), if known { list.iter().map(|d| d.info.total).sum() } else { 0 })
}

/// Downloads as a JS array for the downloads page (private ones never appear there).
pub fn downloads_json(list: &[Download]) -> String {
    let mut j = String::from("[");
    for d in list.iter().rev().filter(|d| d.private.is_none()) {
        let _ = write!(j, "[{},{},{},{},{},\"{}\",{}],", d.id, js_str(file_name(&d.info.path)), js_str(&d.info.url), d.info.received, d.info.total, d.info.state, !d.orphan);
    }
    j.push(']');
    j
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn save_names() {
        assert_eq!(clean_name("a.zip").as_deref(), Some("a.zip"));
        assert_eq!(clean_name(r"..\..\Startup\x.bat").as_deref(), Some("....Startupx.bat")); // can't leave the folder
        assert_eq!(clean_name("photo\u{202e}gnp.exe").as_deref(), Some("photognp.exe")); // no reversed-text disguise
        assert_eq!(clean_name("nul.txt").as_deref(), Some("_nul.txt"));
        assert_eq!(clean_name("a:b. . ").as_deref(), Some("ab"));
        assert_eq!(clean_name(" .. "), None);
        let d = Path::new("d");
        assert_eq!(free_path(d, "a.zip", |_| false), d.join("a.zip"));
        assert_eq!(free_path(d, "a.zip", |p| p == d.join("a.zip") || p == d.join("a (1).zip")), d.join("a (2).zip"));
        let f = std::env::temp_dir().join(format!("sb-ondisk-{}", std::process::id()));
        let p = f.display().to_string();
        let mut w = std::fs::File::create(&f).unwrap();
        std::io::Write::write_all(&mut w, b"abc").unwrap();
        assert_eq!(on_disk(&p), Some((3, false))); // still being written
        drop(w);
        assert_eq!(on_disk(&p), Some((3, true)));
        std::fs::remove_file(&f).unwrap();
        assert_eq!(on_disk(&p), None);
        assert_eq!(free_path(d, "README", |p| p == d.join("README")), d.join("README (1)"));
    }
}
