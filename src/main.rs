#![windows_subsystem = "windows"]
//! SimplyBrowse: WebView2 (via wry) + Brave's adblock-rust engine, in a frameless macOS-style window.
//! Data lives in %LOCALAPPDATA%\SimpleBrowse: WebView2 profile (cookies, logins, cache), settings,
//! bookmarks, history, session.

mod ask;
mod hooks;
mod import;
mod store;
mod update;

use std::{borrow::Cow, cell::RefCell, fmt::Write as _, os::windows::process::CommandExt, path::PathBuf, rc::Rc, time::Instant};

use adblock::Engine;
use store::{INTERNAL, SessWin, Settings, Store, display_url, host, js_str};
use tao::{
    dpi::{PhysicalPosition, PhysicalSize},
    event::{Event, WindowEvent},
    event_loop::{ControlFlow, EventLoopBuilder, EventLoopProxy, EventLoopWindowTarget},
    platform::windows::{EventLoopBuilderExtWindows, IconExtWindows, WindowBuilderExtWindows, WindowExtWindows},
    window::{Fullscreen, Icon, ResizeDirection, Window, WindowBuilder},
};
use webview2_com::Microsoft::Web::WebView2::Win32::*;
use wry::{
    Rect, WebContext, WebView, WebViewBuilder, WebViewBuilderExtWindows, WebViewExtWindows,
    dpi::{LogicalPosition, LogicalSize},
};

const TAB_ROW: f64 = 38.0;
const NAV_ROW: f64 = 40.0;
const BM_ROW: f64 = 28.0;
const MAX_CLOSED: usize = 25;
/// Memory saver: a background tab hidden this long gives up its renderer and reloads when clicked.
const DISCARD_AFTER: std::time::Duration = std::time::Duration::from_secs(5 * 60);
const SWEEP_EVERY: std::time::Duration = std::time::Duration::from_secs(60);
const HISTORY_SHOWN: usize = 3000;
// Same as wry's defaults minus msSmartScreenProtection: keep SmartScreen phishing/malware protection on.
// WebRTC may only use the default public route: no local/VPN-bypassing IP leaks via STUN.
const ARGS: &str = "--disable-features=msWebOOUI,msPdfOOUI --force-webrtc-ip-handling-policy=default_public_interface_only";
/// How long the "site is full screen, press Esc" notice stays up.
const FS_NOTE: std::time::Duration = std::time::Duration::from_secs(3);
/// Posted by a second launch to the running instance: "read open.txt".
static OPEN_PENDING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
thread_local! {
    /// The message hook runs on the UI thread but before the loop wakes: it uses this to wake it.
    static WAKE: std::cell::OnceCell<tao::event_loop::EventLoopProxy<Ev>> = const { std::cell::OnceCell::new() };
}
const BAR_HTML: &str = include_str!("bar.html");
const MENU_HTML: &str = include_str!("menu.html");
/// Added to an item's id when its x (delete) button is clicked; see menu.html.
const MENU_DEL: u32 = 1_000_000;

/// What to do with a menu choice: (app, window index, chosen id or 0 if dismissed, target).
type MenuCb = Box<dyn FnOnce(&mut App, usize, u32, &EventLoopWindowTarget<Ev>)>;

/// One themed pop-up window shared by every menu (Windows' own menus can't take the Aero skin).
struct Menu {
    window: Window,
    view: WebView,
    ready: bool,
    queued: Option<String>,
    at: (i32, i32),
    owner: u32,
    cb: Option<MenuCb>,
}
const SIDE_HTML: &str = include_str!("side.html");
/// Sidebar icon strip and docked-panel widths (logical px).
const SIDE_W: f64 = 44.0;
const PANEL_W: f64 = 420.0;
/// Longest a new tab keeps the previous page on screen while it loads.
const REVEAL_WAIT: std::time::Duration = std::time::Duration::from_millis(350);
const METER_EVERY: std::time::Duration = std::time::Duration::from_secs(3);
const INTERNAL_HTML: &str = include_str!("internal.html");
// Engine pre-built from the filter lists by build.rs: loads in ~2 ms instead of parsing for ~85 ms.
const ENGINE: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/engine.dat"));

#[derive(Debug, PartialEq)]
pub enum Cmd {
    Go(String),
    Back,
    Fwd,
    Reload,
    Home,
    New,
    NewWindow(bool),
    Close(Option<u32>),
    Switch(u32),
    Index(usize),
    Reopen,
    Next,
    Prev,
    Focus,
    Star,
    Page(&'static str),
    Find,
    Fullscreen,
    Shield,
    /// -1 out, 0 reset, 1 in
    Zoom(i8),
    Menu,
    TabMenu(u32),
    Move(u32, usize),
    Mute(u32),
    Ext,
    Gx,
    Panel(usize),
    PanelAdd,
    PanelMenu(usize),
    Suggest(String),
    OpenBookmark(usize, bool),
    /// Bookmarks bar: right-click a bookmark (index) / click a folder / right-click a folder.
    BmMenu(usize),
    BmFolder(String),
    FolderMenu(String),
    /// Put bookmark `index` in a folder ("" = loose on the bar).
    BmFile(usize, String),
    BmRename(String, String),
    /// Redraw the bar (name box cancelled).
    BmSync,
    /// Default-browser strip / settings: register, then open Windows' page for us. Or hide the strip.
    MakeDefault,
    AskLater,
    AskNever,
    /// Strip buttons: (question id, verb, text) and (download action, id).
    Answer(u32, String, String),
    Dl(String, u32),
    WinClose,
    WinMin,
    WinMax,
    /// Green light: borderless window over the whole monitor, toolbar kept ("windowed fullscreen").
    WinFill,
    Drag,
    ResizeTop,
}

pub enum Ev {
    Cmd(u32, Cmd),
    Page(u32, String),
    Url(u32, String),
    CertError(u32, String),
    Title(u32, String),
    Favicon(u32, String),
    Blocked(u32),
    Fullscreen(u32, bool),
    CloseTab(u32),
    TabCrashed(u32),
    BrowserCrashed,
    Zoom(u32, f64),
    NewWindow {
        opener: u32,
        url: String,
        size: Option<(u32, u32)>,
        args: ICoreWebView2NewWindowRequestedEventArgs,
        deferral: ICoreWebView2Deferral,
    },
    Download(u32, ICoreWebView2DownloadStartingEventArgs, hooks::Defer),
    /// (tab, args, site, what it wants, deferral)
    Permission(u32, ICoreWebView2PermissionRequestedEventArgs, String, &'static str, hooks::Defer),
    Dialog(u32, ICoreWebView2ScriptDialogOpeningEventArgs, hooks::DialogInfo, hooks::Defer),
    PageMenu(u32, Vec<hooks::MenuEntry>, ICoreWebView2ContextMenuRequestedEventArgs, hooks::Defer),
    DownloadUpdate(u32, bool),
    /// HTTPS-first / tracker stripping wants a different URL; carries the original http URL if upgraded.
    Redirect(u32, String, Option<String>),
    NavStart(u32),
    /// (tab, success, https-specific failure)
    NavDone(u32, bool, bool),
    Content(u32),
    Audio(u32, bool),
    /// Memory saver: the tab had no unsaved input, drop its renderer.
    Discard(u32),
    /// Wake the loop (a second launch forwarded URLs).
    Wake,
    /// Installed extensions: (id, name, enabled).
    Extensions(Vec<(String, String, bool)>),
    ExtAdded(Result<String, String>, PathBuf),
    /// From the menu window: "ready", "sz:w:h", "pick:id".
    Menu(String),
}

struct Tab {
    id: u32,
    url: String,
    title: String,
    favicon: String,
    blocked: u32,
    pinned: bool,
    zoom: f64,
    /// Last URL written to history, so title changes on one page don't add duplicates.
    recorded: String,
    /// Created on first activation, so restored sessions start fast; dropped again by the memory saver.
    view: Option<WebView>,
    /// When this tab was last moved to the background (None while it is shown).
    hidden_at: Option<Instant>,
    loading: bool,
    audio: bool,
    muted: bool,
    /// Original http URL while an HTTPS-first upgrade is in flight (fallback target).
    upgraded: Option<String>,
    /// The view has drawn its first page. Until then the previous page stays on screen (no white flash).
    painted: bool,
}

// Field order is drop order: webviews must go before the window that hosts them.
struct Win {
    tabs: Vec<Tab>,
    bar: WebView,
    side: WebView,
    /// Docked sites, created on first open and kept alive (stay signed in): (url, view, id for events).
    panels: Vec<(String, WebView, u32)>,
    /// URL of the panel shown now.
    panel: Option<String>,
    /// Deadline for showing a not-yet-painted active tab anyway.
    reveal: Option<Instant>,
    window: Window,
    key: u32,
    active: usize,
    private: bool,
    fullscreen: bool,
    /// Windowed fullscreen (green light): covers the monitor but keeps the toolbar.
    filled: bool,
    /// Tab whose page asked for fullscreen (video etc.); switching away ends it.
    page_fs: Option<u32>,
    /// Until when the "press Esc" notice shows over a page-fullscreen window.
    fs_note: Option<Instant>,
    /// Last normal (not minimized/maximized/fullscreen) position + size, for the session.
    geo: (i32, i32, u32, u32),
    /// Height of the strip under the toolbar (ask.rs); 0 = none.
    strip_h: f64,
}

struct Download {
    id: u32,
    op: ICoreWebView2DownloadOperation,
    info: hooks::DlInfo,
    /// Tab (or panel) whose view reports this download.
    tab: u32,
    /// Started in a private window: only that window (its key) shows it.
    private: Option<u32>,
    /// "Finished" / "didn't finish" shows in the strip until then.
    note: Option<Instant>,
    /// The user hid its progress from the strip.
    hidden: bool,
    /// WebView2 stopped reporting on it; followed on disk (see ask.rs).
    orphan: bool,
    /// Fell back to zero: the engine is about to start it over.
    retry: bool,
    /// Since when nobody writes the file of an `orphan`.
    quiet: Option<Instant>,
}

enum Geo {
    Default,
    Saved(i32, i32, u32, u32, bool),
    Popup(u32, u32),
}

struct App {
    /// Dropped before the windows that host them.
    parked: Vec<ask::Parked>,
    asks: Vec<ask::Ask>,
    wins: Vec<Win>,
    ctx: WebContext,
    /// Shared by every webview after the first: one browser process, faster tab creation.
    env: Option<ICoreWebView2Environment>,
    engine: Rc<Engine>,
    settings: Rc<RefCell<Settings>>,
    store: Store,
    proxy: EventLoopProxy<Ev>,
    closed: Vec<String>,
    next_id: u32,
    downloads: Vec<Download>,
    /// Hosts that served an invalid certificate this run; their pages never show the lock.
    bad_certs: std::collections::HashSet<String>,
    dl_ui: Instant,
    next_sweep: Instant,
    next_meter: Instant,
    restarting: bool,
    /// Single-instance lock; released before a crash restart so the new process can take it.
    instance: windows::Win32::Foundation::HANDLE,
    exts: Vec<(String, String, bool)>,
    /// Auto-update status line for the settings page.
    upd: String,
    menu: Option<Menu>,
    /// We're the default browser (checked at start and whenever a window comes to the front).
    default_ok: bool,
    /// "Not now" on the default-browser strip: hidden until next start.
    ask_off: bool,
}

/// URLs/files passed on the command line (from Windows when we're the default browser).
fn cli_urls(settings: &Settings) -> Vec<String> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    // Flags, and the pid that follows --after, are not URLs.
    let pid_at = args.iter().position(|a| a == "--after").map(|i| i + 1);
    args.iter().enumerate().filter(|(i, a)| !a.starts_with("--") && Some(*i) != pid_at).map(|(_, a)| settings.to_url(a)).collect()
}

fn main() {
    let _ = START.set(Instant::now());
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let Some(code) = update::cli(&args) {
        std::process::exit(code);
    }
    if let Some(pid) = args.iter().position(|a| a == "--after").and_then(|i| args.get(i + 1)?.parse().ok()) {
        hooks::wait_for_exit(pid);
    }
    // RUSTBROWSER_DATA: a separate profile (testing alongside a running copy); it skips the single-instance lock.
    let test_dir = std::env::var_os("RUSTBROWSER_DATA").map(PathBuf::from);
    let dir = test_dir.clone().unwrap_or_else(|| {
        let base = std::env::var_os("LOCALAPPDATA").map(PathBuf::from).unwrap_or_else(std::env::temp_dir);
        let (old, new) = (base.join("RustBrowser"), base.join("SimpleBrowse"));
        // Renamed from RustBrowser: move the profile over once. If the old app still holds it, keep using it.
        // The folder keeps the "SimpleBrowse" name after the SimplyBrowse rebrand: moving it would break installed extensions' paths.
        if !new.exists() && old.exists() && std::fs::rename(&old, &new).is_err() {
            return old;
        }
        new
    });
    if test_dir.is_none() {
        ensure_registration();
    }
    unsafe { hooks::tie_children() };
    let (store, settings, session) = Store::load(&dir);
    // One process per profile: a second copy would overwrite our files with stale data.
    // A second launch hands its URLs (or "new window") to the running one and exits.
    let instance = if test_dir.is_some() { Some(Default::default()) } else { unsafe { hooks::single_instance() } };
    let Some(instance) = instance else {
        let mut lines = cli_urls(&settings).join("\n");
        lines.push('\n');
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(dir.join("open.txt")) {
            use std::io::Write;
            let _ = f.write_all(lines.as_bytes());
        }
        unsafe { hooks::notify_running() };
        return;
    };
    let mut builder = EventLoopBuilder::<Ev>::with_user_event();
    let open_msg = unsafe { hooks::open_message() };
    builder.with_msg_hook(move |msg| {
        let msg = unsafe { &*(msg as *const windows::Win32::UI::WindowsAndMessaging::MSG) };
        if msg.message == open_msg {
            OPEN_PENDING.store(true, std::sync::atomic::Ordering::Relaxed);
            WAKE.with(|w| w.get().map(|p| p.send_event(Ev::Wake)));
        }
        false
    });
    let event_loop = builder.build();
    WAKE.with(|w| w.set(event_loop.create_proxy()).ok());
    let mut app = App {
        wins: vec![],
        ctx: WebContext::new(Some(dir.join("WebView2"))),
        env: None,
        engine: Rc::new(load_engine()),
        settings: Rc::new(RefCell::new(settings)),
        store,
        proxy: event_loop.create_proxy(),
        closed: vec![],
        next_id: 0,
        downloads: vec![],
        parked: vec![],
        asks: vec![],
        bad_certs: Default::default(),
        dl_ui: Instant::now(),
        next_sweep: Instant::now() + SWEEP_EVERY,
        next_meter: Instant::now(),
        menu: None,
        default_ok: hooks::is_default_browser(),
        ask_off: false,
        restarting: false,
        instance,
        exts: Vec::new(),
        upd: String::new(),
    };

    // A saved position on a monitor that's gone would open the window off-screen.
    let onscreen = |x: i32, y: i32| {
        event_loop.available_monitors().any(|m| {
            let (p, s) = (m.position(), m.size());
            (p.x..p.x + s.width as i32).contains(&(x + 60)) && (p.y..p.y + s.height as i32).contains(&(y + 20))
        })
    };
    for w in session {
        let geo = if onscreen(w.x, w.y) { Geo::Saved(w.x, w.y, w.w, w.h, w.max) } else { Geo::Default };
        app.open_window(&event_loop, false, geo, w.tabs, w.active);
    }
    if app.wins.is_empty() {
        let home = app.settings.borrow().home.clone();
        app.open_window(&event_loop, false, Geo::Default, vec![(false, home)], 0);
    }
    if let Some(w) = app.wins.first() {
        unsafe { hooks::list_extensions(&w.bar.webview(), &app.proxy) };
        // Test profiles only: install an extension without the file dialog.
        if test_dir.is_some()
            && let Some(f) = std::env::var_os("RUSTBROWSER_TEST_EXT")
            && let Ok(folder) = ext_folder(&dir, std::path::Path::new(&f))
        {
            unsafe { hooks::add_extension(&w.bar.webview(), &app.proxy, folder) };
        }
    }
    let urls = cli_urls(&app.settings.borrow());
    app.open_urls(urls);
    if test_dir.is_none() {
        update::spawn();
    }

    event_loop.run(move |event, target, flow| {
        if Instant::now() >= app.next_sweep {
            app.discard_idle();
            app.next_sweep = Instant::now() + SWEEP_EVERY;
        }
        if OPEN_PENDING.swap(false, std::sync::atomic::Ordering::Relaxed) {
            app.open_forwarded(target);
        }
        if Instant::now() >= app.next_meter {
            app.meter();
            app.next_meter = Instant::now() + METER_EVERY;
        }
        let mut wake = app.next_sweep.min(app.next_meter);
        for wi in 0..app.wins.len() {
            if let Some(r) = app.wins[wi].reveal {
                if Instant::now() >= r {
                    app.show(wi);
                } else {
                    wake = wake.min(r);
                }
            }
        }
        for wi in 0..app.wins.len() {
            if let Some(until) = app.wins[wi].fs_note {
                if Instant::now() >= until {
                    app.wins[wi].fs_note = None;
                    let _ = app.wins[wi].bar.evaluate_script("fsNote('')");
                    app.layout(wi);
                } else {
                    wake = wake.min(until);
                }
            }
        }
        if let Some(t) = app.strip_tick() {
            wake = wake.min(t);
        }
        *flow = ControlFlow::WaitUntil(wake);
        match event {
            Event::WindowEvent { window_id, event, .. } => {
                let Some(wi) = app.wins.iter().position(|w| w.window.id() == window_id) else { return };
                match event {
                    WindowEvent::CloseRequested => app.close_window(wi, true),
                    WindowEvent::Resized(_) | WindowEvent::ScaleFactorChanged { .. } => {
                        app.track_geo(wi);
                        app.layout(wi)
                    }
                    WindowEvent::Moved(_) => app.track_geo(wi),
                    // macOS-style: traffic lights go grey when the window is inactive.
                    // tao reports "unfocused" when focus merely moves into a webview child, so ask Windows
                    // whether our top-level window is the foreground one.
                    WindowEvent::Focused(on) => {
                        // Backstop for a menu that never got focus (so never saw a blur): clicking a browser window closes it.
                        if on && app.menu.as_ref().is_some_and(|m| m.cb.is_some()) {
                            app.menu_msg("pick:0", target);
                        }
                        if on {
                            app.recheck_default();
                        }
                        for w in &app.wins {
                            let menu_open = app.menu.as_ref().is_some_and(|m| m.cb.is_some() && m.owner == w.key);
                            let on = menu_open || unsafe { hooks::is_foreground(w.window.hwnd()) };
                            let _ = w.bar.evaluate_script(&format!("setActive({on})"));
                        }
                    }
                    _ => {}
                }
            }
            Event::UserEvent(ev) => app.handle(ev, target),
            _ => {}
        }
        if app.wins.is_empty() {
            *flow = ControlFlow::Exit;
        }
    });
}

fn load_engine() -> Engine {
    let mut e = Engine::default();
    e.deserialize(ENGINE).expect("engine.dat built by build.rs with the same adblock version");
    e
}

fn builder<'a>(ctx: &'a mut WebContext, env: &Option<ICoreWebView2Environment>) -> WebViewBuilder<'a> {
    match env {
        Some(e) => WebViewBuilder::new().with_environment(e.clone()),
        None => WebViewBuilder::new_with_web_context(ctx).with_additional_browser_args(ARGS),
    }
    .with_devtools(true)
    .with_browser_extensions_enabled(true)
}

fn internal_response() -> wry::http::Response<Cow<'static, [u8]>> {
    wry::http::Response::builder()
        .header("Content-Type", "text/html; charset=utf-8")
        .header(
            "Content-Security-Policy",
            // frame-ancestors: no site may embed our pages (clickjacking).
            "default-src 'none'; script-src 'unsafe-inline'; style-src 'unsafe-inline'; img-src https: data:; frame-ancestors 'none'",
        )
        .body(Cow::Borrowed(INTERNAL_HTML.as_bytes()))
        .expect("static response")
}

fn rect(x: f64, y: f64, w: f64, h: f64) -> Rect {
    Rect { position: LogicalPosition::new(x, y).into(), size: LogicalSize::new(w, h.max(0.0)).into() }
}

/// A real website (not our rb:// pages, which are served from https://rb.localhost).
fn is_web(url: &str) -> bool {
    (url.starts_with("https://") || url.starts_with("http://")) && !url.starts_with(INTERNAL)
}

impl App {
    fn bar_h(&self) -> f64 {
        TAB_ROW + NAV_ROW + if self.settings.borrow().bookmarks_bar { BM_ROW } else { 0.0 }
    }

    fn ask_row(&self) -> bool {
        !self.default_ok && !self.ask_off && self.settings.borrow().ask_default
    }

    /// Re-read whether we're the default browser (the user may have just set it in Windows); redraw if it changed.
    fn recheck_default(&mut self) {
        let d = hooks::is_default_browser();
        if d != self.default_ok {
            self.default_ok = d;
            self.relayout();
            self.refresh_internal();
        }
    }

    fn relayout(&mut self) {
        self.refresh_strips();
        for i in 0..self.wins.len() {
            self.layout(i);
        }
        self.sync_all();
    }

    fn rects(&self, wi: usize) -> (Rect, Rect) {
        let w = &self.wins[wi];
        let s = w.window.inner_size().to_logical::<f64>(w.window.scale_factor());
        let bh = match (w.fullscreen, w.fs_note.is_some()) {
            (false, _) => self.bar_h() + w.strip_h,
            // A question the page waits on brings the toolbar back.
            (true, _) if self.has_question(wi) => self.bar_h() + w.strip_h,
            (true, true) => TAB_ROW, // the toolbar's first row shows the "press Esc" notice
            (true, false) => 0.0,
        };
        let left = self.left_w(wi);
        (rect(0.0, 0.0, s.width, bh), rect(left, bh, s.width - left, s.height - bh))
    }

    /// Width the sidebar strip + open panel take from the page.
    fn left_w(&self, wi: usize) -> f64 {
        let w = &self.wins[wi];
        if w.fullscreen || !self.settings.borrow().sidebar {
            return 0.0;
        }
        SIDE_W + if w.panel.is_some() { PANEL_W } else { 0.0 }
    }

    fn find_tab(&self, id: u32) -> Option<(usize, usize)> {
        self.wins.iter().enumerate().find_map(|(wi, w)| w.tabs.iter().position(|t| t.id == id).map(|ti| (wi, ti)))
    }

    fn core(&self, wi: usize) -> Option<ICoreWebView2> {
        let w = &self.wins[wi];
        w.tabs[w.active].view.as_ref().map(|v| v.webview())
    }

    fn open_window(&mut self, target: &EventLoopWindowTarget<Ev>, private: bool, geo: Geo, tabs: Vec<(bool, String)>, active: usize) -> Option<usize> {
        let bgc = self.bg(private);
        let mut b = WindowBuilder::new()
            .with_title(if private { "Private - SimplyBrowse" } else { "SimplyBrowse" })
            .with_decorations(false)
            .with_undecorated_shadow(true) // also gives the invisible resize borders on the sides
            .with_min_inner_size(tao::dpi::LogicalSize::new(480.0, 320.0))
            .with_background_color(bgc)
            .with_window_icon(Icon::from_resource(1, None).ok()) // assets/icon.ico, embedded by build.rs
            .with_taskbar_icon(Icon::from_resource(1, None).ok());
        b = match geo {
            Geo::Default => b.with_inner_size(tao::dpi::LogicalSize::new(1280.0, 820.0)),
            Geo::Saved(x, y, w, h, max) => {
                b.with_position(PhysicalPosition::new(x, y)).with_inner_size(PhysicalSize::new(w, h)).with_maximized(max)
            }
            Geo::Popup(w, h) => b.with_inner_size(tao::dpi::LogicalSize::new(w as f64, h as f64 + self.bar_h())),
        };
        let window = b.build(target).ok()?;
        unsafe { hooks::round_corners(window.hwnd()) };
        self.next_id += 1;
        let key = self.next_id;
        let p = self.proxy.clone();
        let bh = self.bar_h();
        let s = window.inner_size().to_logical::<f64>(window.scale_factor());
        let bar = builder(&mut self.ctx, &self.env)
            .with_html(BAR_HTML)
            .with_bounds(rect(0.0, 0.0, s.width, bh))
            .with_incognito(private)
            .with_background_color(bgc)
            // Dropping a link on the toolbar would navigate it away and hand that page our IPC; swallow drops.
            .with_drag_drop_handler(|_| true)
            .with_ipc_handler(move |req| {
                if let Some(c) = parse_bar_cmd(req.body()) {
                    let _ = p.send_event(Ev::Cmd(key, c));
                }
            })
            .build_as_child(&window)
            .ok()?;
        if self.env.is_none() {
            self.env = Some(bar.environment());
        }
        let _ = unsafe { hooks::hook_keys(&bar.controller(), self.proxy.clone(), key) };
        unsafe {
            hooks::harden_bar(&bar.webview());
            hooks::mark_window(window.hwnd());
        }
        let geo = {
            let (p, s) = (window.outer_position().unwrap_or_default(), window.inner_size());
            (p.x, p.y, s.width, s.height)
        };
        let p = self.proxy.clone();
        let side = builder(&mut self.ctx, &self.env)
            .with_html(SIDE_HTML)
            .with_bounds(rect(0.0, bh, SIDE_W, s.height - bh))
            .with_incognito(private)
            .with_visible(false)
            .with_background_color(bgc)
            .with_drag_drop_handler(|_| true)
            .with_ipc_handler(move |req| {
                if let Some(c) = parse_bar_cmd(req.body()) {
                    let _ = p.send_event(Ev::Cmd(key, c));
                }
            })
            .build_as_child(&window)
            .ok()?;
        unsafe { hooks::harden_bar(&side.webview()) };
        self.wins.push(Win { key, window, bar, side, panels: vec![], panel: None, reveal: None, tabs: vec![], active: 0, private, fullscreen: false, filled: false, page_fs: None, fs_note: None, geo, strip_h: 0.0 });
        let wi = self.wins.len() - 1;
        let n = tabs.len();
        for (pinned, url) in tabs {
            self.add_tab(wi, url, pinned, None);
        }
        if n > 0 {
            self.activate(wi, active.min(n - 1));
        }
        self.layout(wi);
        self.refresh_strips();
        self.sync_sides();
        Some(wi)
    }

    /// Insert a tab (pinned tabs stay first); returns its index.
    fn add_tab(&mut self, wi: usize, url: String, pinned: bool, at: Option<usize>) -> usize {
        self.next_id += 1;
        let id = self.next_id;
        let tabs = &mut self.wins[wi].tabs;
        let tab = Tab { id, title: display_url(&url), url, favicon: String::new(), blocked: 0, pinned, zoom: 1.0, recorded: String::new(), view: None, hidden_at: None, loading: false, audio: false, muted: false, upgraded: None, painted: false };
        let at = at.unwrap_or(tabs.len()).min(tabs.len());
        tabs.insert(at, tab);
        self.normalize(wi);
        self.wins[wi].tabs.iter().position(|t| t.id == id).unwrap_or(0)
    }

    /// Keep pinned tabs first (stable), and keep `active` on the same tab.
    fn normalize(&mut self, wi: usize) {
        let w = &mut self.wins[wi];
        let active_id = w.tabs.get(w.active).map(|t| t.id);
        w.tabs.sort_by_key(|t| !t.pinned);
        if let Some(id) = active_id {
            w.active = w.tabs.iter().position(|t| t.id == id).unwrap_or(0);
        }
    }

    fn ensure_view(&mut self, wi: usize, ti: usize, load: bool) -> wry::Result<()> {
        if self.wins[wi].tabs[ti].view.is_some() {
            return Ok(());
        }
        let (id, private, key) = (self.wins[wi].tabs[ti].id, self.wins[wi].private, self.wins[wi].key);
        let (p1, p2) = (self.proxy.clone(), self.proxy.clone());
        let bounds = self.rects(wi).1;
        let view = builder(&mut self.ctx, &self.env)
            .with_bounds(bounds)
            .with_incognito(private)
            .with_https_scheme(true)
            .with_custom_protocol("rb".into(), |_, _| internal_response())
            .with_document_title_changed_handler(move |t| {
                let _ = p1.send_event(Ev::Title(id, t));
            })
            // Only our rb:// pages may talk to the browser; web pages' messages are dropped.
            .with_ipc_handler(move |req| {
                if req.uri().to_string().starts_with(INTERNAL) {
                    let _ = p2.send_event(Ev::Page(id, req.into_body()));
                }
            })
            .build_as_child(&self.wins[wi].window)?;
        unsafe {
            let (core, ctl) = (view.webview(), view.controller());
            let _ = hooks::on_request(&core, self.engine.clone(), self.settings.clone(), self.proxy.clone(), id);
            let _ = hooks::hook_tab(&core, &ctl, &self.proxy, id, self.settings.clone());
            hooks::strict_tracking(&core);
            let mbps = self.settings.borrow().net_mbps;
            if mbps > 0 {
                hooks::net_limit(&core, mbps);
            }
            let _ = hooks::hook_keys(&ctl, self.proxy.clone(), key);
            hooks::set_passwords(&core, !private && self.settings.borrow().passwords);
        }
        if load {
            view.load_url(&self.wins[wi].tabs[ti].url)?;
        }
        self.wins[wi].tabs[ti].view = Some(view);
        self.wins[wi].tabs[ti].painted = false;
        Ok(())
    }

    fn activate(&mut self, wi: usize, ti: usize) {
        // Page fullscreen belongs to one tab: switching or closing it ends fullscreen.
        if let Some(fs_tab) = self.wins[wi].page_fs
            && self.wins[wi].tabs.get(ti).is_none_or(|t| t.id != fs_tab)
        {
            if let Some(v) = self.wins[wi].tabs.iter().find(|t| t.id == fs_tab).and_then(|t| t.view.as_ref()) {
                let _ = v.evaluate_script("document.fullscreenElement && document.exitFullscreen()");
            }
            self.wins[wi].page_fs = None;
            self.toggle_fullscreen(wi, false);
        }
        self.wins[wi].active = ti;
        if let Err(e) = self.ensure_view(wi, ti, true) {
            self.wins[wi].tabs[ti].title = format!("Error: {e}");
        }
        self.apply_zoom(wi, ti);
        for (j, t) in self.wins[wi].tabs.iter_mut().enumerate() {
            if t.view.is_some() {
                t.hidden_at = if j == ti { None } else { t.hidden_at.or(Some(Instant::now())) };
            }
        }
        self.wins[wi].reveal = Some(Instant::now() + REVEAL_WAIT);
        self.show(wi);
        self.sync(wi);
        self.refresh_strips();
        self.save();
    }

    /// Put the active tab's view on screen. A view that hasn't drawn yet stays hidden behind the
    /// previous page until it paints (Ev::Content / NavDone) or REVEAL_WAIT passes: no blank flash.
    fn show(&mut self, wi: usize) {
        let bounds = self.rects(wi).1;
        let w = &mut self.wins[wi];
        let ti = w.active;
        let ready = w.tabs[ti].painted || w.reveal.is_none_or(|r| Instant::now() >= r);
        if let Some(v) = &w.tabs[ti].view {
            let _ = v.set_bounds(bounds);
            unsafe { hooks::set_background(&v.webview(), false) };
            if !ready {
                let _ = v.set_visible(false);
                return; // the old page stays up for now
            }
            let _ = v.set_visible(true); // WebView2 auto-resumes a suspended view when shown
            let _ = v.focus();
        }
        w.reveal = None;
        for (j, t) in w.tabs.iter().enumerate() {
            if j != ti && let Some(v) = &t.view {
                let _ = v.set_visible(false);
                unsafe { hooks::set_background(&v.webview(), true) };
            }
        }
    }

    /// Memory saver: free the renderer of tabs left in the background for DISCARD_AFTER.
    /// Kept: pinned tabs, tabs playing audio, and every tab while a download runs
    /// (a download belongs to the webview that started it).
    fn discard_idle(&mut self) {
        if !self.asks.is_empty() || self.downloads.iter().any(|d| d.info.state == "active" || d.info.state == "paused") {
            return;
        }
        for w in &self.wins {
            for (j, t) in w.tabs.iter().enumerate() {
                if self.discardable(w, j, DISCARD_AFTER)
                    && let Some(v) = &t.view
                {
                    unsafe { hooks::discard_if_clean(&v.webview(), &self.proxy, t.id) }; // -> Ev::Discard
                }
            }
        }
    }

    fn discardable(&self, w: &Win, j: usize, min_idle: std::time::Duration) -> bool {
        let t = &w.tabs[j];
        let idle = t.hidden_at.is_some_and(|h| h.elapsed() >= min_idle);
        j != w.active && idle && !t.pinned && !t.audio && t.view.as_ref().is_some_and(|v| !unsafe { hooks::playing_audio(&v.webview()) })
    }

    /// Toolbar puzzle button: pick an extension to open its popup, or manage them.
    fn ext_menu(&mut self, wi: usize, target: &EventLoopWindowTarget<Ev>) {
        let names: Vec<(u32, String)> = self.exts.iter().enumerate().filter(|(_, e)| e.2).map(|(i, e)| (i as u32 + 10, e.1.clone())).collect();
        let mut items: Vec<(u32, &str)> = names.iter().map(|(i, n)| (*i, n.as_str())).collect();
        if !items.is_empty() {
            items.push((0, ""));
        }
        items.push((1, "Manage extensions"));
        self.show_menu(wi, &items, false, target, Box::new(|app, wi, pick, _| match pick {
            0 => {}
            1 => {
                let url = app.settings.borrow().to_url("rb://settings");
                let n = app.add_tab(wi, url, false, None);
                app.activate(wi, n);
            }
            i => {
                if let Some(id) = app.exts.get((i - 10) as usize).map(|e| e.0.clone()) {
                    app.open_ext_popup(wi, &id);
                }
            }
        }));
    }

    /// WebView2 has no extension toolbar, so an extension's popup page opens as a tab.
    /// shortcut: popup runs as a full tab, not an anchored bubble; fine for Bitwarden's vault UI.
    fn open_ext_popup(&mut self, wi: usize, id: &str) {
        if !id.chars().all(|c| c.is_ascii_lowercase()) {
            return; // extension ids are a-p letters only
        }
        let tsv = std::fs::read_to_string(self.store.dir.join("extensions.tsv")).unwrap_or_default();
        let popup = tsv
            .lines()
            .filter_map(|l| l.split_once('\t'))
            .filter(|(i, _)| *i == id)
            .last()
            .and_then(|(_, folder)| std::fs::read_to_string(PathBuf::from(folder).join("manifest.json")).ok())
            .and_then(|m| serde_json::from_str::<serde_json::Value>(&m).ok())
            .and_then(|m| {
                ["action", "browser_action"].iter().find_map(|k| m[*k]["default_popup"].as_str().map(String::from))
            })
            .unwrap_or_else(|| "manifest.json".into());
        let url = format!("chrome-extension://{id}/{}", popup.trim_start_matches('/'));
        let n = self.add_tab(wi, url, false, None);
        self.activate(wi, n);
    }

    /// Open/close docked site `i` beside the page; its view is created once and kept.
    fn toggle_panel(&mut self, wi: usize, i: usize) {
        let Some(url) = self.settings.borrow().panels.get(i).cloned() else { return };
        let w = &mut self.wins[wi];
        if w.panel.as_deref() == Some(url.as_str()) {
            w.panel = None;
        } else {
            if !w.panels.iter().any(|p| p.0 == url) {
                let private = w.private;
                let bgc = self.bg(private);
                let view = builder(&mut self.ctx, &self.env)
                    .with_url(&url)
                    .with_incognito(private)
                    .with_visible(false)
                    .with_background_color(bgc)
                    .build_as_child(&self.wins[wi].window);
                let Ok(view) = view else { return };
                unsafe {
                    let core = view.webview();
                    let _ = hooks::on_request(&core, self.engine.clone(), self.settings.clone(), self.proxy.clone(), 0);
                    self.next_id += 1;
                    let _ = hooks::hook_ui(&core, &self.proxy, self.next_id);
                    hooks::strict_tracking(&core);
                    let mbps = self.settings.borrow().net_mbps;
                    if mbps > 0 {
                        hooks::net_limit(&core, mbps);
                    }
                }
                self.wins[wi].panels.push((url.clone(), view, self.next_id));
            }
            self.wins[wi].panel = Some(url);
        }
        self.layout(wi);
        self.sync_sides();
    }

    /// Webview backdrop before a page paints: matches the theme, so nothing flashes the wrong colour.
    fn night(&self, private: bool) -> bool {
        let t = &self.settings.borrow().theme;
        private || t == "dark" || (t == "auto" && hooks::system_dark())
    }

    fn bg(&self, private: bool) -> (u8, u8, u8, u8) {
        if self.night(private) { (16, 44, 77, 255) } else { (226, 241, 251, 255) }
    }

    /// Open a themed menu at the mouse. Items: (id, label); id 0 = separator. `del`: ids >= 1000 get a
    /// delete button that answers id + MENU_DEL. `cb` runs once with the choice (0 = dismissed).
    fn show_menu(&mut self, wi: usize, items: &[(u32, &str)], del: bool, target: &EventLoopWindowTarget<Ev>, cb: MenuCb) {
        if self.menu.is_none() {
            self.menu = self.make_menu(target);
        }
        let night = self.night(self.wins[wi].private);
        let owner = self.wins[wi].key;
        let Some(m) = &mut self.menu else { return };
        let list: Vec<String> = items.iter().map(|(i, l)| format!("[{i},{}]", js_str(l))).collect();
        let js = format!("show([{}],{del},{night})", list.join(","));
        m.at = hooks::cursor_pos();
        m.owner = owner;
        m.cb = Some(cb);
        if m.ready {
            let _ = m.view.evaluate_script(&js);
        } else {
            m.queued = Some(js);
        }
    }

    fn make_menu(&mut self, target: &EventLoopWindowTarget<Ev>) -> Option<Menu> {
        let window = WindowBuilder::new()
            .with_title("SimplyBrowse menu")
            .with_decorations(false)
            .with_undecorated_shadow(true)
            .with_visible(false)
            .with_resizable(false)
            .with_always_on_top(true)
            .with_skip_taskbar(true)
            .with_background_color(self.bg(false))
            .with_inner_size(tao::dpi::LogicalSize::new(240.0, 100.0))
            .build(target)
            .ok()?;
        unsafe { hooks::round_corners(window.hwnd()) };
        let p = self.proxy.clone();
        let view = builder(&mut self.ctx, &self.env)
            .with_html(MENU_HTML)
            .with_bounds(rect(0.0, 0.0, 240.0, 100.0))
            .with_drag_drop_handler(|_| true)
            .with_ipc_handler(move |req| {
                let _ = p.send_event(Ev::Menu(req.body().clone()));
            })
            .build_as_child(&window)
            .ok()?;
        Some(Menu { window, view, ready: false, queued: None, at: (0, 0), owner: 0, cb: None })
    }

    fn menu_msg(&mut self, msg: &str, target: &EventLoopWindowTarget<Ev>) {
        let Some(m) = &mut self.menu else { return };
        let (k, v) = msg.split_once(':').unwrap_or((msg, ""));
        match k {
            "ready" => {
                m.ready = true;
                if let Some(js) = m.queued.take() {
                    let _ = m.view.evaluate_script(&js);
                }
            }
            "sz" => {
                let Some((w, h)) = v.split_once(':').and_then(|(w, h)| Some((w.parse::<f64>().ok()?, h.parse::<f64>().ok()?))) else { return };
                let (x, y) = m.at;
                // Move first so the scale factor and monitor are the ones under the mouse.
                // shortcut: content was measured at the old monitor's scale; mixed-DPI setups may be a few px off.
                m.window.set_outer_position(PhysicalPosition::new(x, y));
                let sf = m.window.scale_factor();
                let (pw, ph) = ((w * sf) as i32, (h * sf) as i32);
                let (mut nx, mut ny) = (x, y);
                if let Some(mon) = m.window.current_monitor() {
                    let (mp, ms) = (mon.position(), mon.size());
                    nx = nx.min(mp.x + ms.width as i32 - pw).max(mp.x);
                    if ny + ph > mp.y + ms.height as i32 {
                        ny = (y - ph).max(mp.y); // no room below the mouse: open upward
                    }
                }
                m.window.set_outer_position(PhysicalPosition::new(nx, ny));
                m.window.set_inner_size(PhysicalSize::new(pw as u32, ph as u32));
                let _ = m.view.set_bounds(rect(0.0, 0.0, w, h));
                m.window.set_visible(true);
                m.window.set_focus();
                let _ = m.view.focus();
            }
            "pick" => {
                let n = v.parse().unwrap_or(0);
                m.window.set_visible(false);
                let (cb, owner) = (m.cb.take(), m.owner);
                if let Some(wi) = self.wins.iter().position(|w| w.key == owner) {
                    self.wins[wi].window.set_focus();
                    if let Some(cb) = cb {
                        cb(self, wi, n, target);
                    }
                }
            }
            _ => {}
        }
    }

    fn sync_sides(&self) {
        let s = self.settings.borrow();
        let list = format!("[{}]", s.panels.iter().map(|u| js_str(u)).collect::<Vec<_>>().join(","));
        for w in &self.wins {
            let open = w.panel.as_ref().and_then(|p| s.panels.iter().position(|u| u == p)).map_or(-1, |i| i as i64);
            let _ = w.side.evaluate_script(&format!("setPanels({list},{open},{},\"{}\")", w.private, s.theme));
        }
    }

    /// RAM meter in the toolbar, and the RAM limiter: over the limit, put the longest-hidden tab to sleep
    /// (one per tick, so pages get a chance to report unsaved input first).
    fn meter(&mut self) {
        let upd = update::STATUS.lock().unwrap().clone();
        if upd != self.upd {
            self.upd = upd;
            self.refresh_internal();
        }
        let mb = hooks::memory_mb();
        let limit = self.settings.borrow().ram_mb;
        for w in &self.wins {
            let _ = w.bar.evaluate_script(&format!("setRam({mb},{limit})"));
        }
        if limit == 0 || mb <= limit as u64 || !self.asks.is_empty() || self.downloads.iter().any(|d| d.info.state == "active" || d.info.state == "paused") {
            return;
        }
        let oldest = self
            .wins
            .iter()
            .flat_map(|w| (0..w.tabs.len()).filter(|&j| self.discardable(w, j, std::time::Duration::ZERO)).map(move |j| &w.tabs[j]))
            .min_by_key(|t| t.hidden_at);
        if let Some(t) = oldest
            && let Some(v) = &t.view
        {
            unsafe { hooks::discard_if_clean(&v.webview(), &self.proxy, t.id) };
        }
    }

    /// Toolbar RAM chip: limiter settings in one menu.
    fn gx_menu(&mut self, wi: usize, target: &EventLoopWindowTarget<Ev>) {
        let (ram, net, side) = {
            let s = self.settings.borrow();
            (s.ram_mb, s.net_mbps, s.sidebar)
        };
        let mark = |on: bool, l: &str| format!("{}{l}", if on { "\u{2713}" } else { "" });
        let rams = [(0, "RAM limit: off"), (1024, "RAM limit: 1 GB"), (2048, "RAM limit: 2 GB"), (4096, "RAM limit: 4 GB")];
        let nets = [(0, "Network limit: off"), (1, "Network limit: 1 Mbit/s"), (5, "Network limit: 5 Mbit/s"), (20, "Network limit: 20 Mbit/s")];
        let mut labels: Vec<(u32, String)> = rams.iter().enumerate().map(|(i, (v, l))| (10 + i as u32, mark(*v == ram, l))).collect();
        labels.push((0, String::new()));
        labels.extend(nets.iter().enumerate().map(|(i, (v, l))| (20 + i as u32, mark(*v == net, l))));
        labels.push((0, String::new()));
        labels.push((30, mark(side, "Sidebar")));
        labels.push((31, mark(self.settings.borrow().lockin, "Lock-in mode (no Shorts, Reels, TikTok)")));
        let items: Vec<(u32, &str)> = labels.iter().map(|(i, l)| (*i, l.as_str())).collect();
        self.show_menu(wi, &items, false, target, Box::new(move |app, _, pick, _| app.gx_pick(pick, &rams, &nets)));
    }

    fn gx_pick(&mut self, pick: u32, rams: &[(u32, &str)], nets: &[(u32, &str)]) {
        {
            let mut s = self.settings.borrow_mut();
            match pick {
                10..=13 => s.ram_mb = rams[(pick - 10) as usize].0,
                20..=23 => s.net_mbps = nets[(pick - 20) as usize].0,
                30 => s.sidebar = !s.sidebar,
                31 => s.lockin = !s.lockin,
                _ => return,
            }
            self.store.save_settings(&s);
        }
        if (20..=23).contains(&pick) {
            let mbps = self.settings.borrow().net_mbps;
            let views = self.wins.iter().flat_map(|w| w.tabs.iter().filter_map(|t| t.view.as_ref()).chain(w.panels.iter().map(|p| &p.1)));
            for v in views {
                unsafe { hooks::net_limit(&v.webview(), mbps) };
            }
        }
        for i in 0..self.wins.len() {
            self.layout(i);
        }
        self.next_meter = Instant::now(); // show the new limit right away
    }

    fn painted(&mut self, id: u32) {
        let Some((wi, ti)) = self.find_tab(id) else { return };
        if !self.wins[wi].tabs[ti].painted {
            self.wins[wi].tabs[ti].painted = true;
            if ti == self.wins[wi].active && self.wins[wi].reveal.is_some() {
                self.show(wi);
            }
        }
    }

    fn toggle_mute(&mut self, id: u32) {
        let Some((wi, ti)) = self.find_tab(id) else { return };
        let t = &mut self.wins[wi].tabs[ti];
        t.muted = !t.muted;
        if let Some(v) = &t.view {
            unsafe { hooks::set_muted(&v.webview(), t.muted) };
        }
        self.sync(wi);
    }

    /// Cosmetic filtering: hide the element slots network blocking leaves empty.
    fn cosmetic(&self, id: u32) {
        let Some((wi, ti)) = self.find_tab(id) else { return };
        let t = &self.wins[wi].tabs[ti];
        let s = self.settings.borrow();
        let h = host(&t.url);
        if !s.adblock || s.allow.contains(h) || s.allow_tmp.contains(h) || !is_web(&t.url) {
            return;
        }
        let r = self.engine.url_cosmetic_resources(&t.url);
        if r.hide_selectors.is_empty() {
            return;
        }
        let css = r.hide_selectors.iter().map(String::as_str).collect::<Vec<_>>().join(",") + "{display:none!important}";
        let js = format!(
            "(()=>{{const f=()=>{{if(document.getElementById('rb-cos'))return;const s=document.createElement('style');s.id='rb-cos';s.textContent={};(document.head||document.documentElement).append(s)}};document.documentElement?f():document.addEventListener('DOMContentLoaded',f)}})()",
            js_str(&css)
        );
        if let Some(v) = &t.view {
            let _ = v.evaluate_script(&js);
        }
    }

    /// What "clear" must also forget beyond the files: reopenable tabs, remembered warnings and fallbacks.
    fn forget_session_state(&mut self) {
        self.closed.clear();
        self.bad_certs.clear();
        self.settings.borrow_mut().https_fail.clear();
        self.downloads.retain(|d| d.info.state == "active" || d.info.state == "paused");
        self.refresh_downloads();
    }

    /// Open URLs as new tabs in the first normal window (command line / forwarded launch).
    fn open_urls(&mut self, urls: Vec<String>) {
        let Some(wi) = self.wins.iter().position(|w| !w.private) else { return };
        let mut last = None;
        for u in urls.into_iter().filter(|u| is_web(u) || u.starts_with("file:///")) {
            last = Some(self.add_tab(wi, u, false, None));
        }
        if let Some(ti) = last {
            self.activate(wi, ti);
        }
    }

    /// A second launch left its URLs in open.txt: open them, or a new window when it had none.
    fn open_forwarded(&mut self, target: &EventLoopWindowTarget<Ev>) {
        let path = self.store.dir.join("open.txt");
        let text = std::fs::read_to_string(&path).unwrap_or_default();
        let _ = std::fs::remove_file(&path);
        let urls: Vec<String> = text.lines().filter(|l| !l.is_empty()).map(String::from).collect();
        if urls.is_empty() || self.wins.iter().all(|w| w.private) {
            let home = self.settings.borrow().home.clone();
            self.open_window(target, false, Geo::Default, vec![(false, home)], 0);
        } else {
            self.open_urls(urls);
        }
        if let Some(w) = self.wins.iter().find(|w| !w.private) {
            w.window.set_minimized(false);
            w.window.set_focus();
        }
    }

    fn track_geo(&mut self, wi: usize) {
        let w = &mut self.wins[wi];
        let (p, s) = (w.window.outer_position().unwrap_or_default(), w.window.inner_size());
        // Minimized windows report (-32000, -32000) and a tiny size.
        if !w.fullscreen && !w.filled && !w.window.is_maximized() && !w.window.is_minimized() && p.x > -30000 {
            w.geo = (p.x, p.y, s.width, s.height);
        }
    }

    fn layout(&self, wi: usize) {
        let w = &self.wins[wi];
        let (bar, page) = self.rects(wi);
        let _ = w.bar.set_visible(!w.fullscreen || w.fs_note.is_some() || self.has_question(wi));
        let _ = w.bar.set_bounds(bar);
        if let Some(v) = w.tabs.get(w.active).and_then(|t| t.view.as_ref()) {
            let _ = v.set_bounds(page);
        }
        let (y, h) = (page.position.to_logical::<f64>(1.0).y, page.size.to_logical::<f64>(1.0).height);
        let shown = page.position.to_logical::<f64>(1.0).x > 0.0;
        let _ = w.side.set_visible(shown);
        let _ = w.side.set_bounds(rect(0.0, y, SIDE_W, h));
        for (u, v, _) in &w.panels {
            let on = shown && w.panel.as_deref() == Some(u.as_str());
            let _ = v.set_visible(on);
            if on {
                let _ = v.set_bounds(rect(SIDE_W, y, PANEL_W, h));
            }
        }
    }

    fn apply_zoom(&mut self, wi: usize, ti: usize) {
        let t = &self.wins[wi].tabs[ti];
        let z = self.settings.borrow().zoom.get(host(&t.url)).copied().unwrap_or(1.0);
        if (t.zoom - z).abs() > 0.001
            && let Some(v) = &t.view
        {
            let _ = unsafe { v.controller().SetZoomFactor(z) };
            self.wins[wi].tabs[ti].zoom = z;
        }
    }

    /// Chrome's zoom steps. Recorded here directly: WebView2 doesn't reliably raise ZoomFactorChanged
    /// for programmatic changes, so the event only covers Ctrl+wheel.
    fn zoom(&mut self, wi: usize, dir: i8) {
        const STEPS: [f64; 15] = [0.25, 0.33, 0.5, 0.67, 0.75, 0.8, 0.9, 1.0, 1.1, 1.25, 1.5, 1.75, 2.0, 3.0, 5.0];
        let ti = self.wins[wi].active;
        let cur = self.wins[wi].tabs[ti].zoom;
        let z = match dir {
            0 => 1.0,
            1 => STEPS.iter().copied().find(|s| *s > cur + 0.001).unwrap_or(5.0),
            _ => STEPS.iter().rev().copied().find(|s| *s < cur - 0.001).unwrap_or(0.25),
        };
        if let Some(v) = &self.wins[wi].tabs[ti].view {
            let _ = unsafe { v.controller().SetZoomFactor(z) };
        }
        self.record_zoom(wi, ti, z);
    }

    fn record_zoom(&mut self, wi: usize, ti: usize, z: f64) {
        let private = self.wins[wi].private;
        let t = &mut self.wins[wi].tabs[ti];
        t.zoom = z;
        if !private && is_web(&t.url) {
            let h = host(&t.url).to_string();
            let mut s = self.settings.borrow_mut();
            if (z - 1.0).abs() < 0.001 {
                s.zoom.remove(&h);
            } else {
                s.zoom.insert(h, z);
            }
            self.store.save_settings(&s);
        }
        self.sync(wi);
    }

    fn load(&mut self, wi: usize, ti: usize, url: String) {
        match &self.wins[wi].tabs[ti].view {
            // The address bar follows SourceChanged (what actually committed), not what was requested:
            // a navigation that never commits must not leave its URL over the old page.
            Some(v) => {
                let _ = v.load_url(&url);
                let _ = v.focus();
            }
            None => {
                self.wins[wi].tabs[ti].url = url;
                self.activate(wi, ti)
            }
        }
    }

    fn focus_bar(&self, wi: usize) {
        let _ = self.wins[wi].bar.focus();
        let _ = self.wins[wi].bar.evaluate_script("focusUrl()");
    }

    fn close_tab(&mut self, wi: usize, ti: usize) {
        let w = &mut self.wins[wi];
        let key = w.key;
        let mut tab = w.tabs.remove(ti);
        let view = tab.view.take();
        self.retire_tab(tab.id, view, key); // closes the WebView unless it is still downloading
        let w = &mut self.wins[wi];
        if !w.private && is_web(&tab.url) {
            self.closed.push(tab.url);
            if self.closed.len() > MAX_CLOSED {
                self.closed.remove(0);
            }
        }
        if w.tabs.is_empty() {
            self.close_window(wi, false);
            return;
        }
        let next = if ti < w.active || w.active == w.tabs.len() { w.active - 1 } else { w.active };
        self.activate(wi, next);
    }

    /// `via_x`: closed with the window button (session keeps it) vs. its last tab closing.
    fn close_window(&mut self, wi: usize, via_x: bool) {
        let normal_left = self.wins.iter().filter(|w| !w.private).count();
        let private = self.wins[wi].private;
        if !private && normal_left == 1 && via_x {
            self.save(); // last normal window: remember it for next launch
        }
        self.retire_window(wi);
        let w = self.wins.remove(wi);
        w.window.set_visible(false);
        drop(w);
        self.refresh_downloads();
        if !private && normal_left > 1 {
            self.save();
        }
    }

    /// Session = all normal windows, with geometry. Private windows never touch disk.
    fn save(&self) {
        let wins: Vec<SessWin> = self
            .wins
            .iter()
            .filter(|w| !w.private)
            .map(|w| {
                let (x, y, width, height) = w.geo;
                SessWin {
                    x,
                    y,
                    w: width,
                    h: height,
                    max: w.window.is_maximized(),
                    active: w.active,
                    tabs: w.tabs.iter().map(|t| (t.pinned, t.url.clone())).collect(),
                }
            })
            .collect();
        if !wins.is_empty() {
            self.store.save_session(&wins);
        }
    }

    /// Push full UI state to a window's toolbar.
    fn sync(&self, wi: usize) {
        let w = &self.wins[wi];
        let Some(t) = w.tabs.get(w.active) else { return };
        let s = self.settings.borrow();
        let _ = w.window.set_title(&format!("{} - SimplyBrowse", t.title));
        let lock = if self.bad_certs.contains(host(&t.url)) {
            "bad"
        } else if t.url.starts_with("https://") && !t.url.starts_with(INTERNAL) {
            "https"
        } else if t.url.starts_with("http://") {
            "http"
        } else {
            ""
        };
        let shield = s.adblock && !s.allow.contains(host(&t.url));
        let mut js = format!(
            "setState({{th:\"{}\",p:{},u:{},lock:\"{lock}\",b:{},z:{},star:{},sh:{shield},web:{},t:[",
            s.theme,
            w.private,
            js_str(&display_url(&t.url)),
            t.blocked,
            (t.zoom * 100.0).round(),
            self.store.is_bookmarked(&t.url),
            is_web(&t.url),
        );
        for (j, t) in w.tabs.iter().enumerate() {
            let sound = t.audio as u8 | (t.muted as u8) << 1; // bit 0 playing, bit 1 muted
            let _ = write!(js, "[{},{},{},{},{},{},{}],", t.id, js_str(&t.title), js_str(&t.favicon), j == w.active, t.pinned, sound, t.loading);
        }
        js.push_str("],bm:");
        if s.bookmarks_bar {
            js.push('[');
            for (title, url, folder) in &self.store.bookmarks {
                let _ = write!(js, "[{},{},{}],", js_str(title), js_str(url), js_str(folder));
            }
            js.push(']');
        } else {
            js.push_str("null");
        }
        js.push_str("})");
        let _ = w.bar.evaluate_script(&js);
    }

    fn sync_all(&self) {
        for wi in 0..self.wins.len() {
            self.sync(wi);
        }
    }

    fn internal_views(&self) -> impl Iterator<Item = &WebView> {
        self.wins.iter().flat_map(|w| &w.tabs).filter(|t| t.url.starts_with(INTERNAL)).filter_map(|t| t.view.as_ref())
    }

    /// Re-render every open rb:// page (settings, bookmarks, history, downloads).
    fn refresh_internal(&self) {
        let mut views = self.internal_views().peekable();
        if views.peek().is_none() {
            return;
        }
        let js = format!("render({})", self.internal_json());
        for v in views {
            let _ = v.evaluate_script(&js);
        }
    }

    fn refresh_downloads(&mut self) {
        let js = format!("renderDl({})", ask::downloads_json(&self.downloads));
        for v in self.internal_views() {
            let _ = v.evaluate_script(&js);
        }
        // Toolbar button: how many are running and their combined progress (-1 = size unknown).
        for (wi, w) in self.wins.iter().enumerate() {
            let active: Vec<_> = self.downloads_of(wi).filter(|d| d.info.state == "active").collect();
            let (got, total) = ask::totals(&active);
            let pct = if total > 0 { got * 100 / total } else { -1 };
            let _ = w.bar.evaluate_script(&format!("setDl({},{},{pct})", self.downloads_of(wi).count(), active.len()));
        }
        self.refresh_strips();
    }

    fn internal_json(&self) -> String {
        let s = self.settings.borrow();
        let mut j = format!(
            "{{s:{{theme:\"{}\",home:{},search:{},adblock:{},passwords:{},bmbar:{},lockin:{},asksave:{},allow:[",
            s.theme,
            js_str(&s.home),
            js_str(&s.search),
            s.adblock,
            s.passwords,
            s.bookmarks_bar,
            s.lockin,
            s.ask_save
        );
        for h in &s.allow {
            let _ = write!(j, "{},", js_str(h));
        }
        j.push_str("]},engines:[");
        for (n, _) in store::SEARCH {
            let _ = write!(j, "{},", js_str(n));
        }
        j.push_str("],b:[");
        for (t, u, f) in &self.store.bookmarks {
            let _ = write!(j, "[{},{},{}],", js_str(t), js_str(u), js_str(f));
        }
        j.push_str("],h:[");
        for v in self.store.history.iter().rev().take(HISTORY_SHOWN) {
            let _ = write!(j, "[{},{},{}],", v.time, js_str(&v.url), js_str(&v.title));
        }
        j.push_str("],imp:[");
        for src in import::sources() {
            let _ = write!(j, "{},", js_str(&src.label));
        }
        j.push_str("],ext:[");
        for (id, name, on) in &self.exts {
            let _ = write!(j, "[{},{},{}],", js_str(id), js_str(name), on);
        }
        let _ = write!(j, "],upd:{},dflt:{},d:{}}}", js_str(&self.upd), self.default_ok, ask::downloads_json(&self.downloads));
        j
    }

    fn toast_internal(&self, msg: &str) {
        let js = format!("extDone({})", js_str(msg));
        for v in self.internal_views() {
            let _ = v.evaluate_script(&js);
        }
    }

    fn open_page(&mut self, wi: usize, page: &str) {
        let url = format!("{INTERNAL}#{page}");
        if let Some(ti) = self.wins[wi].tabs.iter().position(|t| t.url == url) {
            self.activate(wi, ti);
        } else {
            let ti = self.add_tab(wi, url, false, None);
            self.activate(wi, ti);
        }
    }

    fn toggle_fullscreen(&mut self, wi: usize, on: bool) {
        let w = &mut self.wins[wi];
        w.fullscreen = on;
        // Leaving page/F11 fullscreen returns to windowed fullscreen if that was on.
        w.window.set_fullscreen((on || w.filled).then_some(Fullscreen::Borderless(None)));
        self.layout(wi);
    }

    fn handle(&mut self, ev: Ev, target: &EventLoopWindowTarget<Ev>) {
        match ev {
            Ev::Cmd(key, cmd) => {
                if let Some(wi) = self.wins.iter().position(|w| w.key == key) {
                    self.command(wi, cmd, target);
                }
            }
            Ev::Page(id, msg) => {
                if let Some((wi, ti)) = self.find_tab(id) {
                    self.page_message(wi, ti, &msg);
                }
            }
            Ev::CertError(id, uri) => {
                self.bad_certs.insert(host(&uri).to_string());
                if let Some((wi, _)) = self.find_tab(id) {
                    self.sync(wi);
                }
            }
            Ev::Url(id, url) => {
                let Some((wi, ti)) = self.find_tab(id) else { return };
                // Lock-in: checked on every URL change, so in-page jumps (YouTube -> Shorts) are caught too.
                // shortcut: the feed may flash for a moment before the block page loads; block at navigation start if that bugs people.
                if self.settings.borrow().lockin && Settings::brain_rot(&url) {
                    return self.load(wi, ti, format!("{INTERNAL}#locked:{url}"));
                }
                let t = &mut self.wins[wi].tabs[ti];
                t.url = url;
                t.blocked = 0;
                self.apply_zoom(wi, ti);
                if !self.wins[wi].private {
                    self.save();
                }
                if ti == self.wins[wi].active {
                    self.sync(wi);
                }
            }
            Ev::Title(id, title) => {
                let Some((wi, ti)) = self.find_tab(id) else { return };
                let title: String = title.chars().take(512).collect(); // page-controlled size
                let private = self.wins[wi].private;
                let t = &mut self.wins[wi].tabs[ti];
                t.title = title;
                if !private && is_web(&t.url) && t.recorded != t.url {
                    t.recorded = t.url.clone();
                    let (u, ti_) = (t.url.clone(), t.title.clone());
                    self.store.add_visit(&u, &ti_);
                }
                self.sync(wi);
            }
            Ev::Favicon(id, uri) => {
                let Some((wi, ti)) = self.find_tab(id) else { return };
                let ok = uri.starts_with("https://") || uri.starts_with("http://") || uri.starts_with("data:image/");
                self.wins[wi].tabs[ti].favicon = if ok { uri } else { String::new() };
                self.sync(wi);
            }
            Ev::Blocked(id) => {
                let Some((wi, ti)) = self.find_tab(id) else { return };
                let w = &mut self.wins[wi];
                w.tabs[ti].blocked += 1;
                if ti == w.active {
                    // Only the counter changes; skip the full redraw.
                    let _ = w.bar.evaluate_script(&format!("setBlocked({})", w.tabs[ti].blocked));
                }
            }
            Ev::Fullscreen(id, on) => {
                // Only the visible tab may take over the screen; entering shows a "press Esc" notice
                // so a page can't silently pose as the browser's own UI.
                let Some((wi, ti)) = self.find_tab(id) else { return };
                let w = &mut self.wins[wi];
                if ti != w.active || on == w.page_fs.is_some() {
                    return;
                }
                w.page_fs = on.then_some(id);
                w.fs_note = on.then(|| Instant::now() + FS_NOTE);
                if on {
                    let h = host(&w.tabs[ti].url).to_string();
                    let _ = w.bar.evaluate_script(&format!("fsNote({})", js_str(&h)));
                }
                self.toggle_fullscreen(wi, on);
            }
            Ev::CloseTab(id) => {
                self.orphan_downloads(id);
                if let Some((wi, ti)) = self.find_tab(id) {
                    self.close_tab(wi, ti);
                }
            }
            Ev::TabCrashed(id) => {
                self.drop_asks(id, true);
                if let Some((wi, ti)) = self.find_tab(id) {
                    let url = self.wins[wi].tabs[ti].url.clone();
                    if !url.starts_with(INTERNAL) {
                        self.load(wi, ti, format!("{INTERNAL}#crashed:{url}"));
                    }
                }
            }
            Ev::BrowserCrashed => {
                // Every webview is dead and the shared environment with them: restart cleanly from the session.
                // A process that was itself a restart and dies within 30 s would loop forever: stop there.
                let recent_restart = std::env::args().any(|a| a == "--restarted")
                    && START.get().is_some_and(|t| t.elapsed() < std::time::Duration::from_secs(30));
                if !self.restarting {
                    self.restarting = true;
                    self.save();
                    unsafe { hooks::release_instance(self.instance) };
                    if !recent_restart && let Ok(exe) = std::env::current_exe() {
                        let _ = std::process::Command::new(exe).args(["--restarted", "--after", &std::process::id().to_string()]).creation_flags(BREAKAWAY).spawn();
                    }
                    self.wins.clear();
                }
            }
            Ev::Zoom(id, z) => {
                if let Some((wi, ti)) = self.find_tab(id)
                    && (self.wins[wi].tabs[ti].zoom - z).abs() > 0.001
                {
                    self.record_zoom(wi, ti, z);
                }
            }
            Ev::NewWindow { opener, url, size, args, deferral } => {
                let ok = self.new_window(opener, url, size, &args, target);
                unsafe {
                    if !ok {
                        let _ = args.SetHandled(true);
                    }
                    let _ = deferral.Complete();
                }
            }
            Ev::Download(tab, args, defer) => self.download_starting(tab, args, defer),
            Ev::Permission(tab, args, host, what, defer) => self.permission(tab, args, host, what, defer),
            Ev::Dialog(tab, args, info, defer) => self.dialog(tab, args, info, defer),
            Ev::PageMenu(tab, items, args, defer) => self.page_menu(tab, items, args, defer, target),
            Ev::Redirect(id, url, upgraded_from) => {
                let Some((wi, ti)) = self.find_tab(id) else { return };
                let t = &mut self.wins[wi].tabs[ti];
                if upgraded_from.is_some() {
                    t.upgraded = upgraded_from;
                }
                if let Some(v) = &t.view {
                    let _ = v.load_url(&url);
                }
            }
            Ev::NavStart(id) => {
                self.drop_asks(id, false); // the old page's questions die with it
                let Some((wi, ti)) = self.find_tab(id) else { return };
                self.wins[wi].tabs[ti].loading = true;
                if ti == self.wins[wi].active {
                    self.sync(wi);
                }
            }
            Ev::NavDone(id, ok, https_broken) => {
                self.painted(id);
                let Some((wi, ti)) = self.find_tab(id) else { return };
                let t = &mut self.wins[wi].tabs[ti];
                t.loading = false;
                let upgraded = t.upgraded.take();
                // HTTPS-first fallback: the site has no working https, go back to http (shown as Not secure).
                if !ok && https_broken && let Some(http) = upgraded {
                    let h = host(&http).to_string();
                    self.bad_certs.remove(&h);
                    self.settings.borrow_mut().https_fail.insert(h);
                    if let Some(v) = &self.wins[wi].tabs[ti].view {
                        let _ = v.load_url(&http);
                    }
                }
                if ti == self.wins[wi].active {
                    self.sync(wi);
                }
            }
            Ev::Content(id) => {
                self.painted(id);
                self.cosmetic(id);
            }
            Ev::Menu(msg) => self.menu_msg(&msg, target),
            Ev::Wake => {} // OPEN_PENDING is handled at the top of the loop
            Ev::Extensions(mut v) => {
                // Only what the user installed: WebView2's built-ins (PDF viewer...) must not be removable here.
                let ours = std::fs::read_to_string(self.store.dir.join("extensions.tsv")).unwrap_or_default();
                v.retain(|e| ours.lines().any(|l| l.split('\t').next() == Some(&e.0)));
                self.exts = v;
                self.refresh_internal();
            }
            Ev::ExtAdded(r, folder) => {
                let msg = match r {
                    Ok(id) => {
                        use std::io::Write;
                        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(self.store.dir.join("extensions.tsv")) {
                            let _ = writeln!(f, "{id}\t{}", folder.display());
                        }
                        if let Some(w) = self.wins.first() {
                            unsafe { hooks::list_extensions(&w.bar.webview(), &self.proxy) };
                        }
                        "Extension added".to_string()
                    }
                    Err(e) => format!("Could not add extension: {}", e.trim()),
                };
                self.toast_internal(&msg);
            }
            Ev::Audio(id, on) => {
                let Some((wi, ti)) = self.find_tab(id) else { return };
                self.wins[wi].tabs[ti].audio = on;
                self.sync(wi);
            }
            Ev::Discard(id) => {
                let Some((wi, ti)) = self.find_tab(id) else { return };
                // Re-checked as "still in the background": the sweep or the RAM limiter chose it.
                if self.discardable(&self.wins[wi], ti, std::time::Duration::ZERO) {
                    let t = &mut self.wins[wi].tabs[ti];
                    t.view = None; // url/title/favicon stay; ensure_view reloads it on click
                    t.hidden_at = None;
                    t.loading = false;
                }
            }
            Ev::DownloadUpdate(id, state_changed) => self.download_update(id, state_changed),
        }
    }

    /// Give a popup / target=_blank a real webview (keeps window.opener). Sized requests get their own window.
    fn new_window(&mut self, opener: u32, url: String, size: Option<(u32, u32)>, args: &ICoreWebView2NewWindowRequestedEventArgs, target: &EventLoopWindowTarget<Ev>) -> bool {
        let Some((owi, oti)) = self.find_tab(opener) else { return false };
        let private = self.wins[owi].private;
        let (wi, ti) = match size {
            Some((w, h)) => {
                let Some(wi) = self.open_window(target, private, Geo::Popup(w, h), vec![], 0) else { return false };
                (wi, self.add_tab(wi, url, false, None))
            }
            None => (owi, self.add_tab(owi, url, false, Some(oti + 1))),
        };
        if self.ensure_view(wi, ti, false).is_err() {
            return false;
        }
        let Some(core) = self.wins[wi].tabs[ti].view.as_ref().map(|v| v.webview()) else { return false };
        let ok = unsafe { args.SetNewWindow(&core) }.is_ok();
        self.activate(wi, ti);
        ok
    }

    fn command(&mut self, wi: usize, cmd: Cmd, target: &EventLoopWindowTarget<Ev>) {
        let active = self.wins[wi].active;
        let home = self.settings.borrow().home.clone();
        match cmd {
            Cmd::Go(text) => {
                let url = self.settings.borrow().to_url(&text);
                self.load(wi, active, url);
            }
            Cmd::Home => self.load(wi, active, home),
            Cmd::Back | Cmd::Fwd | Cmd::Reload => {
                if let Some(core) = self.core(wi) {
                    let _ = unsafe {
                        match cmd {
                            Cmd::Back => core.GoBack(),
                            Cmd::Fwd => core.GoForward(),
                            _ if self.wins[wi].tabs[active].loading => core.Stop(),
                            _ => core.Reload(),
                        }
                    };
                }
            }
            Cmd::New => {
                let ti = self.add_tab(wi, home, false, None);
                self.activate(wi, ti);
                self.focus_bar(wi);
            }
            Cmd::NewWindow(private) => {
                self.open_window(target, private, Geo::Default, vec![(false, home)], 0);
            }
            Cmd::Close(id) => {
                let ti = id.map_or(Some(active), |id| self.wins[wi].tabs.iter().position(|t| t.id == id));
                if let Some(ti) = ti {
                    self.close_tab(wi, ti);
                }
            }
            Cmd::Switch(id) => {
                if let Some(ti) = self.wins[wi].tabs.iter().position(|t| t.id == id) {
                    self.activate(wi, ti);
                }
            }
            Cmd::Index(n) => {
                let len = self.wins[wi].tabs.len();
                let ti = if n == 8 { len - 1 } else { n };
                if ti < len {
                    self.activate(wi, ti);
                }
            }
            Cmd::Reopen => {
                if let Some(url) = self.closed.pop() {
                    let ti = self.add_tab(wi, url, false, None);
                    self.activate(wi, ti);
                }
            }
            Cmd::Next => {
                let len = self.wins[wi].tabs.len();
                self.activate(wi, (active + 1) % len);
            }
            Cmd::Prev => {
                let len = self.wins[wi].tabs.len();
                self.activate(wi, (active + len - 1) % len);
            }
            Cmd::Focus => self.focus_bar(wi),
            Cmd::Star => {
                let t = &self.wins[wi].tabs[active];
                if !is_web(&t.url) {
                    return;
                }
                let (url, title) = (t.url.clone(), t.title.clone());
                let bm = &mut self.store.bookmarks;
                match bm.iter().position(|(_, u, _)| *u == url) {
                    Some(i) => {
                        bm.remove(i);
                    }
                    None => bm.push((title, url, String::new())),
                }
                self.store.save_bookmarks();
                self.sync_all();
                self.refresh_internal();
            }
            Cmd::Page(p) => self.open_page(wi, p),
            Cmd::Find => {
                if let Some(core) = self.core(wi) {
                    let _ = unsafe { hooks::find(&core) };
                }
            }
            Cmd::Fullscreen => {
                let on = !self.wins[wi].fullscreen;
                self.toggle_fullscreen(wi, on);
            }
            Cmd::Shield => {
                let url = self.wins[wi].tabs[active].url.clone();
                if !is_web(&url) {
                    return;
                }
                {
                    let mut s = self.settings.borrow_mut();
                    let h = host(&url).to_string();
                    if self.wins[wi].private {
                        // Never write a private window's sites to disk.
                        if !s.allow_tmp.remove(&h) {
                            s.allow_tmp.insert(h);
                        }
                    } else {
                        if !s.allow.remove(&h) {
                            s.allow.insert(h);
                        }
                        self.store.save_settings(&s);
                    }
                }
                if let Some(core) = self.core(wi) {
                    let _ = unsafe { core.Reload() };
                }
                self.sync(wi);
                self.refresh_internal();
            }
            Cmd::Zoom(dir) => self.zoom(wi, dir),
            Cmd::Menu => self.app_menu(wi, target),
            Cmd::TabMenu(id) => self.tab_menu(wi, id, target),
            Cmd::Mute(id) => self.toggle_mute(id),
            Cmd::Ext => self.ext_menu(wi, target),
            Cmd::Gx => self.gx_menu(wi, target),
            Cmd::Panel(i) => self.toggle_panel(wi, i),
            Cmd::PanelAdd => {
                let url = self.wins[wi].tabs[self.wins[wi].active].url.clone();
                if url.starts_with("https://") && !url.starts_with(INTERNAL) {
                    let mut s = self.settings.borrow_mut();
                    if !s.panels.contains(&url) {
                        s.panels.push(url);
                        self.store.save_settings(&s);
                    }
                }
                self.sync_sides();
            }
            Cmd::PanelMenu(i) => self.show_menu(wi, &[(1, "Remove from sidebar")], false, target, Box::new(move |app, _, pick, _| {
                if pick == 1 {
                    let removed = {
                        let mut s = app.settings.borrow_mut();
                        let u = (i < s.panels.len()).then(|| s.panels.remove(i));
                        app.store.save_settings(&s);
                        u
                    };
                    for w in &mut app.wins {
                        w.panels.retain(|p| Some(&p.0) != removed.as_ref());
                        if w.panel.is_some() && w.panel == removed {
                            w.panel = None;
                        }
                    }
                    for i in 0..app.wins.len() {
                        app.layout(i);
                    }
                    app.sync_sides();
                }
            })),
            Cmd::Move(id, to) => {
                let w = &mut self.wins[wi];
                if let Some(from) = w.tabs.iter().position(|t| t.id == id) {
                    let active_id = w.tabs[w.active].id;
                    let tab = w.tabs.remove(from);
                    let to = to.min(w.tabs.len());
                    w.tabs.insert(to, tab);
                    w.active = w.tabs.iter().position(|t| t.id == active_id).unwrap_or(0);
                    self.normalize(wi);
                    self.sync(wi);
                    self.save();
                }
            }
            Cmd::Suggest(q) => {
                let mut js = String::from("setSuggest([");
                for u in self.store.suggest(&q) {
                    let _ = write!(js, "{},", js_str(&u));
                }
                js.push_str("])");
                let _ = self.wins[wi].bar.evaluate_script(&js);
            }
            Cmd::BmMenu(i) => self.bm_menu(wi, i, target),
            Cmd::BmFolder(f) => self.folder_open_menu(wi, f, target),
            Cmd::FolderMenu(f) => self.folder_menu(wi, f, target),
            Cmd::BmSync => self.sync(wi),
            Cmd::MakeDefault => {
                if let Ok(exe) = std::env::current_exe() {
                    std::thread::spawn(move || register_browser(&exe, true));
                }
            }
            Cmd::AskLater => {
                self.ask_off = true;
                self.relayout();
            }
            Cmd::Answer(id, verb, text) => self.answer(wi, id, &verb, &text),
            Cmd::Dl(action, id) => self.download_action(&action, id),
            Cmd::AskNever => {
                self.settings.borrow_mut().ask_default = false;
                self.store.save_settings(&self.settings.borrow());
                self.relayout();
            }
            Cmd::BmFile(i, f) => {
                // Name box input: one line, no tabs (the file is tab-separated), sane length.
                let f: String = f.trim().chars().filter(|c| !c.is_control()).take(60).collect();
                if let Some(b) = self.store.bookmarks.get_mut(i) {
                    b.2 = f;
                }
                self.bm_changed();
            }
            Cmd::BmRename(old, new) => {
                let new: String = new.trim().chars().filter(|c| !c.is_control()).take(60).collect();
                if !new.is_empty() {
                    for b in self.store.bookmarks.iter_mut().filter(|b| b.2 == old) {
                        b.2 = new.clone();
                    }
                }
                self.bm_changed();
            }
            Cmd::OpenBookmark(i, new_tab) => {
                let Some((_, url, _)) = self.store.bookmarks.get(i).cloned() else { return };
                if new_tab {
                    let ti = self.add_tab(wi, url, false, Some(active + 1));
                    self.activate(wi, ti);
                } else {
                    self.load(wi, active, url);
                }
            }
            Cmd::WinClose => self.close_window(wi, true),
            Cmd::WinMin => self.wins[wi].window.set_minimized(true),
            Cmd::WinFill => {
                let w = &mut self.wins[wi];
                if !w.fullscreen {
                    w.filled = !w.filled;
                    w.window.set_fullscreen(w.filled.then_some(Fullscreen::Borderless(None)));
                    self.layout(wi);
                }
            }
            Cmd::WinMax => {
                let w = &self.wins[wi].window;
                w.set_maximized(!w.is_maximized());
            }
            Cmd::Drag => {
                let _ = self.wins[wi].window.drag_window();
            }
            Cmd::ResizeTop => {
                let w = &self.wins[wi].window;
                if !w.is_maximized() {
                    let _ = w.drag_resize_window(ResizeDirection::North);
                }
            }
        }
    }

    fn app_menu(&mut self, wi: usize, target: &EventLoopWindowTarget<Ev>) {
        let items = [
            (1, "New tab\tCtrl+T"),
            (2, "New window\tCtrl+N"),
            (3, "New private window\tCtrl+Shift+N"),
            (0, ""),
            (4, "History\tCtrl+H"),
            (5, "Downloads\tCtrl+J"),
            (6, "Bookmarks\tCtrl+Shift+O"),
            (0, ""),
            (7, "Zoom in\tCtrl++"),
            (8, "Zoom out\tCtrl+-"),
            (9, "Reset zoom\tCtrl+0"),
            (10, "Find on page\tCtrl+F"),
            (11, "Print\tCtrl+P"),
            (12, "Full screen\tF11"),
            (13, "Developer tools\tF12"),
            (0, ""),
            (14, "Settings"),
            (15, "Close window"),
        ];
        self.show_menu(wi, &items, false, target, Box::new(|app, wi, choice, target| app.app_pick(wi, choice, target)));
    }

    fn app_pick(&mut self, wi: usize, choice: u32, target: &EventLoopWindowTarget<Ev>) {
        let cmd = match choice {
            1 => Cmd::New,
            2 => Cmd::NewWindow(false),
            3 => Cmd::NewWindow(true),
            4 => Cmd::Page("history"),
            5 => Cmd::Page("downloads"),
            6 => Cmd::Page("bookmarks"),
            7 => Cmd::Zoom(1),
            8 => Cmd::Zoom(-1),
            9 => Cmd::Zoom(0),
            10 => Cmd::Find,
            11 => {
                if let Some(core) = self.core(wi) {
                    let _ = unsafe { hooks::print(&core) };
                }
                return;
            }
            12 => Cmd::Fullscreen,
            13 => {
                if let Some(core) = self.core(wi) {
                    let _ = unsafe { core.OpenDevToolsWindow() };
                }
                return;
            }
            14 => Cmd::Page("settings"),
            15 => Cmd::WinClose,
            _ => return,
        };
        self.command(wi, cmd, target);
    }

    fn bm_changed(&mut self) {
        self.store.save_bookmarks();
        self.sync_all();
        self.refresh_internal();
    }

    fn folders(&self) -> Vec<String> {
        let mut f: Vec<String> = vec![];
        for b in &self.store.bookmarks {
            if !b.2.is_empty() && !f.contains(&b.2) {
                f.push(b.2.clone());
            }
        }
        f
    }

    /// Right-click a bookmark: open, file into a folder, delete.
    fn bm_menu(&mut self, wi: usize, i: usize, target: &EventLoopWindowTarget<Ev>) {
        let Some((_, url, cur)) = self.store.bookmarks.get(i).cloned() else { return };
        let folders = self.folders();
        let labels: Vec<String> = folders.iter().map(|f| format!("Move to \u{201c}{f}\u{201d}")).collect();
        let mut items: Vec<(u32, &str)> = vec![(1, "Open in new tab"), (0, "")];
        items.extend(folders.iter().zip(&labels).enumerate().filter(|(_, (f, _))| **f != cur).map(|(k, (_, l))| (10 + k as u32, l.as_str())));
        if !cur.is_empty() {
            items.push((2, "Move out of folder"));
        }
        items.extend([(3, "New folder\u{2026}"), (0, ""), (4, "Delete bookmark\tDel")]);
        self.show_menu(wi, &items, false, target, Box::new(move |app, wi, pick, target| {
            // Find it again by URL: the list may have changed while the menu was open.
            let Some(i) = app.store.bookmarks.iter().position(|b| b.1 == url) else { return };
            match pick {
                1 => app.command(wi, Cmd::OpenBookmark(i, true), target),
                2 => app.command(wi, Cmd::BmFile(i, String::new()), target),
                3 => {
                    let _ = app.wins[wi].bar.evaluate_script(&format!("askName('file',{i},'')"));
                    let _ = app.wins[wi].bar.focus();
                }
                4 => {
                    app.store.bookmarks.remove(i);
                    app.bm_changed();
                }
                k @ 10.. => {
                    if let Some(f) = folders.get((k - 10) as usize) {
                        app.store.bookmarks[i].2 = f.clone();
                        app.bm_changed();
                    }
                }
                _ => {}
            }
        }));
    }

    /// Click a folder on the bar: its bookmarks (x deletes one and keeps the menu open), then "open all".
    fn folder_open_menu(&mut self, wi: usize, folder: String, target: &EventLoopWindowTarget<Ev>) {
        let inside: Vec<String> = self.store.bookmarks.iter().filter(|b| b.2 == folder).map(|b| b.1.clone()).collect();
        if inside.is_empty() {
            return;
        }
        let labels: Vec<String> = self.store.bookmarks.iter().filter(|b| b.2 == folder).map(|b| if b.0.is_empty() { b.1.clone() } else { b.0.clone() }).collect();
        let mut items: Vec<(u32, &str)> = labels.iter().enumerate().map(|(k, l)| (1000 + k as u32, l.as_str())).collect();
        items.extend([(0, ""), (1, "Open all in new tabs")]);
        self.show_menu(wi, &items, true, target, Box::new(move |app, wi, pick, target| {
            let find = |app: &App, k: u32| inside.get(k as usize).and_then(|u| app.store.bookmarks.iter().position(|b| b.1 == *u));
            match pick {
                1 => app.open_all(wi, &folder),
                d if d >= MENU_DEL => {
                    if let Some(i) = find(app, d - MENU_DEL - 1000) {
                        app.store.bookmarks.remove(i);
                        app.bm_changed();
                        // Reopen in the same spot so several can be deleted in a row.
                        let at = app.menu.as_ref().map(|m| m.at);
                        app.folder_open_menu(wi, folder, target);
                        if let (Some(m), Some(at)) = (&mut app.menu, at) {
                            m.at = at;
                        }
                    }
                }
                k @ 1000.. => {
                    if let Some(i) = find(app, k - 1000) {
                        app.command(wi, Cmd::OpenBookmark(i, false), target);
                    }
                }
                _ => {}
            }
        }));
    }

    fn open_all(&mut self, wi: usize, folder: &str) {
        let urls: Vec<String> = self.store.bookmarks.iter().filter(|b| b.2 == folder).map(|b| b.1.clone()).collect();
        let first = urls.into_iter().map(|u| self.add_tab(wi, u, false, None)).min();
        if let Some(n) = first {
            self.activate(wi, n);
        }
    }

    /// Right-click a folder on the bar.
    fn folder_menu(&mut self, wi: usize, folder: String, target: &EventLoopWindowTarget<Ev>) {
        let n = self.store.bookmarks.iter().filter(|b| b.2 == folder).count();
        let del = format!("Delete folder and its {n} bookmark{}", if n == 1 { "" } else { "s" });
        let items = [(1, "Open all in new tabs"), (2, "Rename folder\u{2026}"), (0, ""), (3, "Remove folder, keep bookmarks"), (4, del.as_str())];
        self.show_menu(wi, &items, false, target, Box::new(move |app, wi, pick, _| match pick {
            1 => app.open_all(wi, &folder),
            2 => {
                let _ = app.wins[wi].bar.evaluate_script(&format!("askName('rename',{},{})", js_str(&folder), js_str(&folder)));
                let _ = app.wins[wi].bar.focus();
            }
            3 => {
                for b in app.store.bookmarks.iter_mut().filter(|b| b.2 == folder) {
                    b.2.clear();
                }
                app.bm_changed();
            }
            4 => {
                app.store.bookmarks.retain(|b| b.2 != folder);
                app.bm_changed();
            }
            _ => {}
        }));
    }

    fn tab_menu(&mut self, wi: usize, id: u32, target: &EventLoopWindowTarget<Ev>) {
        let Some(ti) = self.wins[wi].tabs.iter().position(|t| t.id == id) else { return };
        let pinned = self.wins[wi].tabs[ti].pinned;
        let items = [
            (1, "Reload"),
            (2, "Duplicate"),
            (3, if pinned { "Unpin" } else { "Pin" }),
            (6, if self.wins[wi].tabs[ti].muted { "Unmute site" } else { "Mute site" }),
            (0, ""),
            (4, "Close tab"),
            (5, "Close other tabs"),
        ];
        self.show_menu(wi, &items, false, target, Box::new(move |app, wi, pick, _| app.tab_pick(wi, id, pinned, pick)));
    }

    fn tab_pick(&mut self, wi: usize, id: u32, pinned: bool, pick: u32) {
        // The tab may have moved or closed while the menu was open.
        let Some(ti) = self.wins[wi].tabs.iter().position(|t| t.id == id) else { return };
        match pick {
            1 => {
                if let Some(v) = &self.wins[wi].tabs[ti].view {
                    let _ = unsafe { v.webview().Reload() };
                }
            }
            2 => {
                let url = self.wins[wi].tabs[ti].url.clone();
                let n = self.add_tab(wi, url, false, Some(ti + 1));
                self.activate(wi, n);
            }
            3 => {
                self.wins[wi].tabs[ti].pinned = !pinned;
                self.normalize(wi);
                self.sync(wi);
                self.save();
            }
            4 => self.close_tab(wi, ti),
            6 => self.toggle_mute(id),
            5 => {
                self.wins[wi].tabs.retain(|t| t.id == id);
                self.activate(wi, 0);
            }
            _ => {}
        }
    }

    /// Messages from rb:// pages (already origin-checked).
    fn page_message(&mut self, wi: usize, ti: usize, msg: &str) {
        let (cmd, arg) = msg.split_once(':').unwrap_or((msg, ""));
        match cmd {
            "get" => {
                if let Some(v) = &self.wins[wi].tabs[ti].view {
                    let _ = v.evaluate_script(&format!("render({})", self.internal_json()));
                }
                return;
            }
            "go" if is_web(arg) => return self.load(wi, ti, arg.to_string()),
            "open" if is_web(arg) => {
                let n = self.add_tab(wi, arg.to_string(), false, Some(ti + 1));
                return self.activate(wi, n);
            }
            "rmbm" => {
                if let Ok(i) = arg.parse::<usize>()
                    && i < self.store.bookmarks.len()
                {
                    self.store.bookmarks.remove(i);
                    self.bm_changed();
                }
            }
            "clearhistory" => {
                self.store.clear_history();
                self.forget_session_state();
            }
            "extadd" => {
                let hwnd = self.wins[wi].window.hwnd();
                if let Some(file) = unsafe { hooks::pick_extension_file(hwnd) } {
                    match ext_folder(&self.store.dir, &file) {
                        Ok(folder) => unsafe { hooks::add_extension(&self.wins[wi].bar.webview(), &self.proxy, folder) },
                        Err(e) => self.toast_internal(&e),
                    }
                }
                return;
            }
            "extrm" | "exton" | "extoff" => {
                let on = match cmd { "exton" => Some(true), "extoff" => Some(false), _ => None };
                unsafe { hooks::change_extension(&self.wins[wi].bar.webview(), &self.proxy, arg.to_string(), on) };
                return;
            }
            "extopen" => return self.open_ext_popup(wi, arg),
            "restartapp" => {
                self.save();
                unsafe { hooks::release_instance(self.instance) };
                if let Ok(exe) = std::env::current_exe() {
                    let _ = std::process::Command::new(exe).args(["--after", &std::process::id().to_string()]).creation_flags(BREAKAWAY).spawn();
                }
                self.restarting = true;
                self.wins.clear();
                return;
            }
            "registerbrowser" => {
                if let Ok(exe) = std::env::current_exe() {
                    std::thread::spawn(move || register_browser(&exe, true));
                }
                return;
            }
            "import" => {
                let Some(src) = arg.parse::<usize>().ok().and_then(|i| import::sources().into_iter().nth(i)) else { return };
                let scratch = self.store.dir.join("import-history.tmp");
                let visits = import::history(&src.dir, &scratch, store::MAX_HISTORY);
                let (nb, nh) = self.store.import(import::bookmarks(&src.dir), visits);
                self.sync_all();
                self.refresh_internal();
                if let Some(v) = self.wins.get(wi).and_then(|w| w.tabs.get(ti)).and_then(|t| t.view.as_ref()) {
                    let msg = format!("{}: {nb} new bookmarks, {nh} new history entries", src.label);
                    let _ = v.evaluate_script(&format!("importDone({})", js_str(&msg)));
                }
                return;
            }
            "clearall" => {
                self.store.clear_history();
                self.forget_session_state();
                // Clear the normal profile; a private window's bar would only clear the InPrivate one.
                if let Some(w) = self.wins.iter().find(|w| !w.private) {
                    let _ = w.bar.clear_all_browsing_data();
                }
            }
            "set" => {
                let (k, v) = arg.split_once(':').unwrap_or((arg, ""));
                {
                    let mut s = self.settings.borrow_mut();
                    match k {
                        "home" if is_web(v) => s.home = v.into(),
                        "search" if store::SEARCH.iter().any(|(n, _)| *n == v) => s.search = v.into(),
                        "adblock" => s.adblock = v == "1",
                        "passwords" => s.passwords = v == "1",
                        "bmbar" => s.bookmarks_bar = v == "1",
                        "lockin" => s.lockin = v == "1",
                        "asksave" => s.ask_save = v == "1",
                        "theme" if ["auto", "light", "dark"].contains(&v) => s.theme = v.into(),
                        "allowrm" => {
                            s.allow.remove(v);
                        }
                        _ => return,
                    }
                    self.store.save_settings(&s);
                }
                if k == "theme" {
                    for i in 0..self.wins.len() {
                        self.sync(i);
                    }
                    self.sync_sides();
                    self.refresh_internal();
                }
                if k == "passwords" {
                    let on = self.settings.borrow().passwords;
                    for w in self.wins.iter().filter(|w| !w.private) {
                        for v in w.tabs.iter().filter_map(|t| t.view.as_ref()) {
                            unsafe { hooks::set_passwords(&v.webview(), on) };
                        }
                    }
                }
                for wi in 0..self.wins.len() {
                    self.layout(wi);
                }
                self.sync_all();
            }
            "dl" => {
                let (action, id) = arg.split_once(':').unwrap_or((arg, ""));
                if let Ok(id) = id.parse() {
                    self.download_action(action, id);
                }
                return;
            }
            _ => return,
        }
        self.refresh_internal();
    }
}

static START: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();

/// A picked .zip is unpacked into <data>/Extensions/<name>; a picked manifest.json loads its folder in place.
fn ext_folder(data: &std::path::Path, file: &std::path::Path) -> Result<PathBuf, String> {
    if file.file_name().is_some_and(|n| n.eq_ignore_ascii_case("manifest.json")) {
        return file.parent().map(PathBuf::from).ok_or_else(|| "Bad path".into());
    }
    let stem: String = file.file_stem().unwrap_or_default().to_string_lossy().chars().filter(|c| c.is_ascii_alphanumeric() || "-_.".contains(*c)).collect();
    let root = data.join("Extensions");
    let mut dest = root.join(&stem);
    let mut n = 2;
    while dest.exists() {
        dest = root.join(format!("{stem}-{n}"));
        n += 1;
    }
    std::fs::create_dir_all(&dest).map_err(|e| e.to_string())?;
    let tar = PathBuf::from(std::env::var_os("SystemRoot").unwrap_or_else(|| "C:\\Windows".into())).join(r"System32\tar.exe");
    let ok = std::process::Command::new(tar).arg("-xf").arg(file).arg("-C").arg(&dest).creation_flags(0x0800_0000).status().is_ok_and(|s| s.success());
    // The zip may hold the files at its root or inside one folder.
    let found = if dest.join("manifest.json").exists() {
        Some(dest.clone())
    } else {
        std::fs::read_dir(&dest).ok().and_then(|d| d.flatten().map(|e| e.path()).find(|p| p.join("manifest.json").exists()))
    };
    match found {
        Some(f) if ok => Ok(f),
        _ => {
            let _ = std::fs::remove_dir_all(&dest);
            Err("That file isn't an unpacked browser extension (no manifest.json inside)".into())
        }
    }
}

/// CREATE_BREAKAWAY_FROM_JOB: processes we hand off to must survive our kill-on-close job.
const BREAKAWAY: u32 = 0x0100_0000;

fn explorer() -> PathBuf {
    // Absolute path: a bare "explorer" would also search the exe's own folder (binary planting).
    PathBuf::from(std::env::var_os("SystemRoot").unwrap_or_else(|| "C:\\Windows".into())).join("explorer.exe")
}

fn is_executable(path: &str) -> bool {
    const RUNS: [&str; 22] = ["exe", "msi", "msix", "appx", "bat", "cmd", "com", "ps1", "js", "jse", "vbs", "vbe", "wsf", "hta", "scr", "lnk", "url", "reg", "jar", "cpl", "msc", "pif"];
    let ext = path.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase()).unwrap_or_default();
    RUNS.contains(&ext.as_str())
}

/// Register with Windows as a browser (per user, no admin). Windows then lets the user pick it in
/// Settings > Default apps; apps can't make themselves the default. `open`: show that page, on our app.
/// Key and ProgId names keep the old "SimplyBrowse" ids so an existing default choice keeps working;
/// only the names people see say SimplyBrowse.
fn register_browser(exe: &std::path::Path, open: bool) {
    let exe = exe.display().to_string();
    let base = r"HKCU\Software\Clients\StartMenuInternet\SimpleBrowse";
    let cmd = format!("\"{exe}\" \"%1\"");
    let icon = format!("{exe},0");
    let keys: Vec<(String, &str, String)> = vec![
        (base.into(), "", "SimplyBrowse".into()),
        (format!(r"{base}\Capabilities"), "ApplicationName", "SimplyBrowse".into()),
        (format!(r"{base}\Capabilities"), "ApplicationDescription", "Fast private browser with ad blocking".into()),
        (format!(r"{base}\Capabilities"), "ApplicationIcon", icon.clone()),
        (format!(r"{base}\Capabilities\URLAssociations"), "http", "SimpleBrowseURL".into()),
        (format!(r"{base}\Capabilities\URLAssociations"), "https", "SimpleBrowseURL".into()),
        (format!(r"{base}\Capabilities\FileAssociations"), ".html", "SimpleBrowseHTML".into()),
        (format!(r"{base}\Capabilities\FileAssociations"), ".htm", "SimpleBrowseHTML".into()),
        // Marks us as a web browser; without it Settings lists the app but none of its link types.
        (format!(r"{base}\Capabilities\Startmenu"), "StartMenuInternet", "SimpleBrowse".into()),
        (base.into(), "RegVersion", REG_VERSION.into()),
        (format!(r"{base}\DefaultIcon"), "", icon.clone()),
        (format!(r"{base}\shell\open\command"), "", format!("\"{exe}\"")),
        (r"HKCU\Software\RegisteredApplications".into(), "SimpleBrowse", r"Software\Clients\StartMenuInternet\SimpleBrowse\Capabilities".into()),
        (r"HKCU\Software\Classes\SimpleBrowseURL".into(), "", "SimplyBrowse URL".into()),
        (r"HKCU\Software\Classes\SimpleBrowseURL".into(), "URL Protocol", String::new()),
        (r"HKCU\Software\Classes\SimpleBrowseURL\DefaultIcon".into(), "", icon.clone()),
        (r"HKCU\Software\Classes\.htm\OpenWithProgids".into(), "SimpleBrowseHTML", String::new()),
        (r"HKCU\Software\Classes\.html\OpenWithProgids".into(), "SimpleBrowseHTML", String::new()),
        // Which app owns these ProgIDs: Default apps hides associations it can't tie to an app.
        (r"HKCU\Software\Classes\SimpleBrowseURL\Application".into(), "ApplicationName", "SimplyBrowse".into()),
        (r"HKCU\Software\Classes\SimpleBrowseURL\Application".into(), "ApplicationIcon", icon.clone()),
        (r"HKCU\Software\Classes\SimpleBrowseURL\Application".into(), "ApplicationDescription", "Fast private browser with ad blocking".into()),
        (r"HKCU\Software\Classes\SimpleBrowseHTML\Application".into(), "ApplicationName", "SimplyBrowse".into()),
        (r"HKCU\Software\Classes\SimpleBrowseHTML\Application".into(), "ApplicationIcon", icon.clone()),
        (r"HKCU\Software\Classes\SimpleBrowseHTML\Application".into(), "ApplicationDescription", "Fast private browser with ad blocking".into()),
        (r"HKCU\Software\Classes\SimpleBrowseURL\shell\open\command".into(), "", cmd.clone()),
        (r"HKCU\Software\Classes\SimpleBrowseHTML".into(), "", "SimplyBrowse HTML Document".into()),
        (r"HKCU\Software\Classes\SimpleBrowseHTML\DefaultIcon".into(), "", icon),
        (r"HKCU\Software\Classes\SimpleBrowseHTML\shell\open\command".into(), "", cmd),
    ];
    let reg = PathBuf::from(std::env::var_os("SystemRoot").unwrap_or_else(|| "C:\\Windows".into())).join(r"System32\reg.exe");
    for (key, name, val) in keys {
        let mut c = std::process::Command::new(&reg);
        c.args(["add", &key, "/f", "/t", "REG_SZ", "/d", &val]).creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        if name.is_empty() { c.arg("/ve"); } else { c.args(["/v", name]); }
        let _ = c.status();
    }
    // Tell Explorer and Settings the associations changed, or they keep showing the old list.
    unsafe {
        use windows::Win32::UI::Shell::{SHCNE_ASSOCCHANGED, SHCNF_IDLIST, SHChangeNotify};
        SHChangeNotify(SHCNE_ASSOCCHANGED, SHCNF_IDLIST, None, None);
    }
    if open {
        let _ = std::process::Command::new(explorer()).creation_flags(BREAKAWAY).arg("ms-settings:defaultapps?registeredAppUser=SimpleBrowse").spawn();
    }
}

/// Bump when register_browser writes something new, so installed copies re-register on their next start.
const REG_VERSION: &str = "2";

/// Register with Windows on every start (quietly) when we aren't yet, or were under the old name or another
/// exe path (moved, renamed). Then we're listed in Default apps and "Open with"; picking us stays the user's click.
fn ensure_registration() {
    let Ok(exe) = std::env::current_exe() else { return };
    let base = r"Software\Clients\StartMenuInternet\SimpleBrowse";
    if hooks::reg_str(base, "RegVersion").as_deref() != Some(REG_VERSION) || hooks::reg_str(&format!(r"{base}\shell\open\command"), "") != Some(format!("\"{}\"", exe.display())) {
        std::thread::spawn(move || register_browser(&exe, false));
    }
}

fn parse_bar_cmd(msg: &str) -> Option<Cmd> {
    Some(match msg {
        "back" => Cmd::Back,
        "fwd" => Cmd::Fwd,
        "reload" => Cmd::Reload,
        "home" => Cmd::Home,
        "new" => Cmd::New,
        "reopen" => Cmd::Reopen,
        "star" => Cmd::Star,
        "shield" => Cmd::Shield,
        "ext" => Cmd::Ext,
        "gx" => Cmd::Gx,
        "paneladd" => Cmd::PanelAdd,
        "zoomreset" => Cmd::Zoom(0),
        "menu" => Cmd::Menu,
        "makedefault" => Cmd::MakeDefault,
        "downloads" => Cmd::Page("downloads"),
        "asklater" => Cmd::AskLater,
        "asknever" => Cmd::AskNever,
        "wclose" => Cmd::WinClose,
        "wmin" => Cmd::WinMin,
        "wmax" => Cmd::WinMax,
        "wfs" => Cmd::WinFill,
        "drag" => Cmd::Drag,
        "resizetop" => Cmd::ResizeTop,
        m => {
            let (k, v) = m.split_once(':')?;
            match k {
                "go" => Cmd::Go(v.into()),
                "q" => Cmd::Suggest(v.into()),
                "close" => Cmd::Close(Some(v.parse().ok()?)),
                "switch" => Cmd::Switch(v.parse().ok()?),
                "tabmenu" => Cmd::TabMenu(v.parse().ok()?),
                "panel" => Cmd::Panel(v.parse().ok()?),
                "panelmenu" => Cmd::PanelMenu(v.parse().ok()?),
                "mute" => Cmd::Mute(v.parse().ok()?),
                "bm" => Cmd::OpenBookmark(v.parse().ok()?, false),
                "bmnew" => Cmd::OpenBookmark(v.parse().ok()?, true),
                "bmmenu" => Cmd::BmMenu(v.parse().ok()?),
                "bmfolder" => Cmd::BmFolder(v.into()),
                "foldermenu" => Cmd::FolderMenu(v.into()),
                "ans" => {
                    let mut p = v.splitn(3, ':');
                    Cmd::Answer(p.next()?.parse().ok()?, p.next()?.into(), p.next().unwrap_or("").into())
                }
                "dl" => {
                    let (action, id) = v.split_once(':')?;
                    Cmd::Dl(action.into(), id.parse().ok()?)
                }
                "bmsync" => Cmd::BmSync,
                "bmfile" => {
                    let (i, f) = v.split_once(':')?;
                    Cmd::BmFile(i.parse().ok()?, f.into())
                }
                "bmrename" => {
                    let (a, b) = v.split_once('\t')?;
                    Cmd::BmRename(a.into(), b.into())
                }
                "move" => {
                    let (id, to) = v.split_once(':')?;
                    Cmd::Move(id.parse().ok()?, to.parse().ok()?)
                }
                _ => return None,
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use hooks::{Mods, shortcut, should_block};

    #[test]
    fn blocks_ads_not_pages() {
        let e = load_engine();
        let src = "https://www.example.com/";
        assert!(should_block(&e, "https://securepubads.g.doubleclick.net/tag/js/gpt.js", src, "script"));
        assert!(should_block(&e, "https://www.google-analytics.com/analytics.js", src, "script"));
        assert!(!should_block(&e, "https://www.example.com/app.js", src, "script"));
    }

    #[test]
    fn bar_commands() {
        assert_eq!(parse_bar_cmd("close:7"), Some(Cmd::Close(Some(7))));
        assert_eq!(parse_bar_cmd("move:3:0"), Some(Cmd::Move(3, 0)));
        assert_eq!(parse_bar_cmd("switch:x"), None);
        assert_eq!(parse_bar_cmd("evil"), None);
    }

    #[test]
    fn shortcuts() {
        let m = |ctrl, shift, alt| Mods { ctrl, shift, alt };
        assert_eq!(shortcut(m(true, true, false), 0x54), Some(Cmd::Reopen));
        assert_eq!(shortcut(m(true, true, false), 0x4E), Some(Cmd::NewWindow(true)));
        assert_eq!(shortcut(m(true, false, false), 0x39), Some(Cmd::Index(8)));
        assert_eq!(shortcut(m(false, false, true), 0x44), Some(Cmd::Focus));
        assert_eq!(shortcut(m(false, false, false), 0x54), None);
        assert_eq!(shortcut(m(true, false, false), 0xBB), Some(Cmd::Zoom(1)));
        assert_eq!(shortcut(m(true, false, false), 0x6D), Some(Cmd::Zoom(-1)));
    }
}
