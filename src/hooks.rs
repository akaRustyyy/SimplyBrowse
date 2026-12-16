//! WebView2 COM event hooks. Each forwards to the event loop as an `Ev`; no app state is touched here.
//! Handlers use the `sender` argument instead of capturing their own webview: a captured clone would be a
//! COM reference cycle and leak closed tabs.

use std::{cell::RefCell, rc::Rc};

use adblock::{Engine, request::Request};
use tao::event_loop::EventLoopProxy;
use webview2_com::{Microsoft::Web::WebView2::Win32::*, *};
use windows::{
    Win32::{
        Foundation::{HWND, POINT},
        UI::{
            Input::KeyboardAndMouse::{GetKeyState, VK_CONTROL, VK_MENU, VK_SHIFT},
            WindowsAndMessaging::*,
        },
    },
    core::{BOOL, HSTRING, Interface, PWSTR},
};

use crate::{Cmd, Ev, store::Settings};

type Proxy = EventLoopProxy<Ev>;
type R = windows::core::Result<()>;

fn pwstr(f: impl FnOnce(&mut PWSTR) -> R) -> windows::core::Result<String> {
    let mut p = PWSTR::null();
    f(&mut p)?;
    Ok(take_pwstr(p))
}

/// Ad blocking: answer 403 to requests the engine blocks, unless shields are off globally or for the page's site.
pub unsafe fn on_request(core: &ICoreWebView2, engine: Rc<Engine>, settings: Rc<RefCell<Settings>>, proxy: Proxy, id: u32) -> R {
    unsafe {
        let env = core.cast::<ICoreWebView2_2>()?.Environment()?;
        // Also cover service/shared workers, which the plain filter misses (they could fetch trackers unblocked).
        match core.cast::<ICoreWebView2_22>() {
            Ok(c) => c.AddWebResourceRequestedFilterWithRequestSourceKinds(
                &HSTRING::from("*"),
                COREWEBVIEW2_WEB_RESOURCE_CONTEXT_ALL,
                COREWEBVIEW2_WEB_RESOURCE_REQUEST_SOURCE_KINDS_ALL,
            )?,
            Err(_) => core.AddWebResourceRequestedFilter(&HSTRING::from("*"), COREWEBVIEW2_WEB_RESOURCE_CONTEXT_ALL)?,
        }
        let mut t = Default::default();
        core.add_WebResourceRequested(
            &WebResourceRequestedEventHandler::create(Box::new(move |sender, args| {
                let (Some(sender), Some(args)) = (sender, args) else { return Ok(()) };
                // Global Privacy Control: tell every site not to sell or share this user's data.
                if let Ok(h) = args.Request().and_then(|r| r.Headers()) {
                    let _ = h.SetHeader(&HSTRING::from("Sec-GPC"), &HSTRING::from("1"));
                }
                let source = pwstr(|p| sender.Source(p))?;
                {
                    let s = settings.borrow();
                    let h = crate::store::host(&source);
                    if !s.adblock || s.allow.contains(h) || s.allow_tmp.contains(h) {
                        return Ok(());
                    }
                }
                let url = pwstr(|p| args.Request()?.Uri(p))?;
                let mut ctx = COREWEBVIEW2_WEB_RESOURCE_CONTEXT::default();
                args.ResourceContext(&mut ctx)?;
                if should_block(&engine, &url, &source, kind(ctx)) {
                    let resp = env.CreateWebResourceResponse(None, 403, &HSTRING::from("Blocked"), &HSTRING::new())?;
                    args.SetResponse(&resp)?;
                    let _ = proxy.send_event(Ev::Blocked(id));
                }
                Ok(())
            })),
            &mut t,
        )
    }
}

pub fn should_block(engine: &Engine, url: &str, source: &str, kind: &str) -> bool {
    // Unparseable URLs (data:, blob:) pass.
    Request::new(url, source, kind, "GET").is_ok_and(|r| engine.check_network_request(&r).should_block())
}

fn kind(c: COREWEBVIEW2_WEB_RESOURCE_CONTEXT) -> &'static str {
    match c {
        COREWEBVIEW2_WEB_RESOURCE_CONTEXT_DOCUMENT => "document",
        COREWEBVIEW2_WEB_RESOURCE_CONTEXT_STYLESHEET => "stylesheet",
        COREWEBVIEW2_WEB_RESOURCE_CONTEXT_IMAGE => "image",
        COREWEBVIEW2_WEB_RESOURCE_CONTEXT_MEDIA => "media",
        COREWEBVIEW2_WEB_RESOURCE_CONTEXT_FONT => "font",
        COREWEBVIEW2_WEB_RESOURCE_CONTEXT_SCRIPT => "script",
        COREWEBVIEW2_WEB_RESOURCE_CONTEXT_XML_HTTP_REQUEST
        | COREWEBVIEW2_WEB_RESOURCE_CONTEXT_FETCH
        | COREWEBVIEW2_WEB_RESOURCE_CONTEXT_EVENT_SOURCE => "xmlhttprequest",
        COREWEBVIEW2_WEB_RESOURCE_CONTEXT_WEBSOCKET => "websocket",
        COREWEBVIEW2_WEB_RESOURCE_CONTEXT_PING => "ping",
        _ => "other",
    }
}

/// Every per-tab event in one place.
pub unsafe fn hook_tab(core: &ICoreWebView2, ctl: &ICoreWebView2Controller, proxy: &Proxy, id: u32, settings: Rc<RefCell<Settings>>) -> R {
    unsafe {
        let mut t = Default::default();

        // Top-level navigations: HTTPS-first and tracking-parameter stripping (cancel + re-navigate),
        // otherwise report loading started.
        let p = proxy.clone();
        core.add_NavigationStarting(
            &NavigationStartingEventHandler::create(Box::new(move |_, a| {
                let Some(a) = a else { return Ok(()) };
                let url = pwstr(|x| a.Uri(x))?;
                let mut redirected = BOOL::default();
                a.IsRedirected(&mut redirected)?;
                if redirected.as_bool() && url.starts_with("http://") {
                    // The server sent us back to http: it has no working https; don't loop.
                    settings.borrow_mut().https_fail.insert(crate::store::host(&url).to_string());
                }
                match crate::store::rewrite_url(&url, &settings.borrow().https_fail) {
                    Some(new) => {
                        a.SetCancel(true)?;
                        let upgraded = url.starts_with("http://") && new.starts_with("https://");
                        let _ = p.send_event(Ev::Redirect(id, new, upgraded.then_some(url)));
                    }
                    None => {
                        let _ = p.send_event(Ev::NavStart(id));
                    }
                }
                Ok(())
            })),
            &mut t,
        )?;

        let p = proxy.clone();
        core.add_NavigationCompleted(
            &NavigationCompletedEventHandler::create(Box::new(move |_, a| {
                let Some(a) = a else { return Ok(()) };
                let mut ok = BOOL::default();
                a.IsSuccess(&mut ok)?;
                let mut st = COREWEBVIEW2_WEB_ERROR_STATUS::default();
                a.WebErrorStatus(&mut st)?;
                // Errors where plain http might still work (vs. user cancel / DNS failure).
                let https_broken = matches!(
                    st,
                    COREWEBVIEW2_WEB_ERROR_STATUS_CERTIFICATE_COMMON_NAME_IS_INCORRECT
                        | COREWEBVIEW2_WEB_ERROR_STATUS_CERTIFICATE_EXPIRED
                        | COREWEBVIEW2_WEB_ERROR_STATUS_CLIENT_CERTIFICATE_CONTAINS_ERRORS
                        | COREWEBVIEW2_WEB_ERROR_STATUS_CERTIFICATE_REVOKED
                        | COREWEBVIEW2_WEB_ERROR_STATUS_CERTIFICATE_IS_INVALID
                        | COREWEBVIEW2_WEB_ERROR_STATUS_SERVER_UNREACHABLE
                        | COREWEBVIEW2_WEB_ERROR_STATUS_TIMEOUT
                        | COREWEBVIEW2_WEB_ERROR_STATUS_CONNECTION_ABORTED
                        | COREWEBVIEW2_WEB_ERROR_STATUS_CONNECTION_RESET
                        | COREWEBVIEW2_WEB_ERROR_STATUS_CANNOT_CONNECT
                        | COREWEBVIEW2_WEB_ERROR_STATUS_UNKNOWN
                );
                let _ = p.send_event(Ev::NavDone(id, ok.as_bool(), https_broken));
                Ok(())
            })),
            &mut t,
        )?;

        // New document starting: time to inject cosmetic ad-hiding CSS.
        let p = proxy.clone();
        core.add_ContentLoading(
            &ContentLoadingEventHandler::create(Box::new(move |_, _| {
                let _ = p.send_event(Ev::Content(id));
                Ok(())
            })),
            &mut t,
        )?;

        if let Ok(c8) = core.cast::<ICoreWebView2_8>() {
            let p = proxy.clone();
            c8.add_IsDocumentPlayingAudioChanged(
                &IsDocumentPlayingAudioChangedEventHandler::create(Box::new(move |s, _| {
                    if let Some(s) = s {
                        let _ = p.send_event(Ev::Audio(id, playing_audio(&s)));
                    }
                    Ok(())
                })),
                &mut t,
            )?;
        }

        // URL changes, including pushState navigations that never fire a page load.
        let p = proxy.clone();
        core.add_SourceChanged(
            &SourceChangedEventHandler::create(Box::new(move |s, _| {
                if let Some(s) = s {
                    let _ = p.send_event(Ev::Url(id, pwstr(|x| s.Source(x))?));
                }
                Ok(())
            })),
            &mut t,
        )?;

        let p = proxy.clone();
        core.add_ContainsFullScreenElementChanged(
            &ContainsFullScreenElementChangedEventHandler::create(Box::new(move |s, _| {
                if let Some(s) = s {
                    let mut on = BOOL::default();
                    s.ContainsFullScreenElement(&mut on)?;
                    let _ = p.send_event(Ev::Fullscreen(id, on.as_bool()));
                }
                Ok(())
            })),
            &mut t,
        )?;

        // Bad TLS certificate: WebView2 shows its own warning page; we also flag the host so the lock icon agrees.
        if let Ok(c) = core.cast::<ICoreWebView2_14>() {
            let p = proxy.clone();
            c.add_ServerCertificateErrorDetected(
                &ServerCertificateErrorDetectedEventHandler::create(Box::new(move |_, a| {
                    if let Some(a) = a {
                        let _ = p.send_event(Ev::CertError(id, pwstr(|x| a.RequestUri(x))?));
                    }
                    Ok(())
                })),
                &mut t,
            )?;
        }

        // window.close() from the page.
        let p = proxy.clone();
        core.add_WindowCloseRequested(
            &WindowCloseRequestedEventHandler::create(Box::new(move |_, _| {
                let _ = p.send_event(Ev::CloseTab(id));
                Ok(())
            })),
            &mut t,
        )?;

        let p = proxy.clone();
        core.add_ProcessFailed(
            &ProcessFailedEventHandler::create(Box::new(move |_, args| {
                let Some(args) = args else { return Ok(()) };
                let mut k = COREWEBVIEW2_PROCESS_FAILED_KIND::default();
                args.ProcessFailedKind(&mut k)?;
                let ev = match k {
                    COREWEBVIEW2_PROCESS_FAILED_KIND_BROWSER_PROCESS_EXITED => Ev::BrowserCrashed,
                    // Not RENDER_PROCESS_UNRESPONSIVE: a busy page may recover, and replacing it loses unsaved work.
                    COREWEBVIEW2_PROCESS_FAILED_KIND_RENDER_PROCESS_EXITED => Ev::TabCrashed(id),
                    _ => return Ok(()), // iframe / helper processes: WebView2 recovers on its own
                };
                let _ = p.send_event(ev);
                Ok(())
            })),
            &mut t,
        )?;

        // Popups and target=_blank. Non-user-initiated ones are blocked; the rest get a real WebView via
        // SetNewWindow so window.opener (sign-in popups) keeps working.
        let p = proxy.clone();
        core.add_NewWindowRequested(
            &NewWindowRequestedEventHandler::create(Box::new(move |_, args| {
                let Some(args) = args else { return Ok(()) };
                let mut user = BOOL::default();
                args.IsUserInitiated(&mut user)?;
                if !user.as_bool() {
                    return args.SetHandled(true); // popup blocker
                }
                let url = pwstr(|x| args.Uri(x))?;
                let f = args.WindowFeatures()?;
                let mut has_size = BOOL::default();
                f.HasSize(&mut has_size)?;
                let size = if has_size.as_bool() {
                    let (mut w, mut h) = (0u32, 0u32);
                    f.Width(&mut w)?;
                    f.Height(&mut h)?;
                    Some((w.clamp(200, 3000), h.clamp(150, 2000))) // page-controlled: keep it sane
                } else {
                    None
                };
                let deferral = args.GetDeferral()?;
                let _ = p.send_event(Ev::NewWindow { opener: id, url, size, args, deferral });
                Ok(())
            })),
            &mut t,
        )?;

        let p = proxy.clone();
        ctl.add_ZoomFactorChanged(
            &ZoomFactorChangedEventHandler::create(Box::new(move |c, _| {
                if let Some(c) = c {
                    let mut z = 1.0;
                    c.ZoomFactor(&mut z)?;
                    let _ = p.send_event(Ev::Zoom(id, z));
                }
                Ok(())
            })),
            &mut t,
        )?;

        if let Ok(c15) = core.cast::<ICoreWebView2_15>() {
            let p = proxy.clone();
            c15.add_FaviconChanged(
                &FaviconChangedEventHandler::create(Box::new(move |s, _| {
                    if let Some(s) = s.and_then(|s| s.cast::<ICoreWebView2_15>().ok()) {
                        let _ = p.send_event(Ev::Favicon(id, pwstr(|x| s.FaviconUri(x))?));
                    }
                    Ok(())
                })),
                &mut t,
            )?;
        }

        hook_ui(core, proxy, id)
    }
}

/// Releases the page when dropped, however the question ends: a deferral that is never completed hangs it.
pub struct Defer(ICoreWebView2Deferral);

impl Drop for Defer {
    fn drop(&mut self) {
        let _ = unsafe { self.0.Complete() };
    }
}

pub struct DialogInfo {
    pub url: String,
    pub kind: &'static str,
    pub text: String,
    pub default: String,
}

/// One right-click menu line; an empty label is a separator.
pub struct MenuEntry {
    pub label: String,
    pub command: i32,
    pub children: Vec<MenuEntry>,
}

pub const MULTI: &str = "download several files";

/// Everything WebView2 would show in its own pop-ups goes to our strip and menu instead (ask.rs):
/// downloads, permission requests, page dialogs, the right-click menu.
pub unsafe fn hook_ui(core: &ICoreWebView2, proxy: &Proxy, id: u32) -> R {
    unsafe {
        let mut t = Default::default();
        if let Ok(c4) = core.cast::<ICoreWebView2_4>() {
            let p = proxy.clone();
            c4.add_DownloadStarting(
                &DownloadStartingEventHandler::create(Box::new(move |_, args| {
                    let Some(args) = args else { return Ok(()) };
                    args.SetHandled(true)?;
                    let defer = Defer(args.GetDeferral()?);
                    let _ = p.send_event(Ev::Download(id, args, defer));
                    Ok(())
                })),
                &mut t,
            )?;
        }

        let p = proxy.clone();
        core.add_PermissionRequested(
            &PermissionRequestedEventHandler::create(Box::new(move |_, args| {
                let Some(args) = args else { return Ok(()) };
                let mut kind = COREWEBVIEW2_PERMISSION_KIND::default();
                args.PermissionKind(&mut kind)?;
                let what = match kind {
                    COREWEBVIEW2_PERMISSION_KIND_MICROPHONE => "use your microphone",
                    COREWEBVIEW2_PERMISSION_KIND_CAMERA => "use your camera",
                    COREWEBVIEW2_PERMISSION_KIND_GEOLOCATION => "know your location",
                    COREWEBVIEW2_PERMISSION_KIND_NOTIFICATIONS => "show notifications",
                    COREWEBVIEW2_PERMISSION_KIND_CLIPBOARD_READ => "read what you copied",
                    COREWEBVIEW2_PERMISSION_KIND_MULTIPLE_AUTOMATIC_DOWNLOADS => MULTI,
                    COREWEBVIEW2_PERMISSION_KIND_FILE_READ_WRITE => "change files on your PC",
                    COREWEBVIEW2_PERMISSION_KIND_LOCAL_FONTS => "see the fonts on your PC",
                    COREWEBVIEW2_PERMISSION_KIND_MIDI_SYSTEM_EXCLUSIVE_MESSAGES => "control your MIDI devices",
                    COREWEBVIEW2_PERMISSION_KIND_WINDOW_MANAGEMENT => "manage windows on all your screens",
                    _ => return Ok(()), // autoplay, sensors: the engine's own default
                };
                let url = pwstr(|x| args.Uri(x))?;
                let defer = Defer(args.GetDeferral()?);
                let _ = p.send_event(Ev::Permission(id, args, crate::store::host(&url).to_string(), what, defer));
                Ok(())
            })),
            &mut t,
        )?;

        core.Settings()?.SetAreDefaultScriptDialogsEnabled(false)?;
        let p = proxy.clone();
        core.add_ScriptDialogOpening(
            &ScriptDialogOpeningEventHandler::create(Box::new(move |_, args| {
                let Some(args) = args else { return Ok(()) };
                let mut kind = COREWEBVIEW2_SCRIPT_DIALOG_KIND::default();
                args.Kind(&mut kind)?;
                let cap = |s: String| s.chars().take(2000).collect::<String>();
                let info = DialogInfo {
                    url: pwstr(|x| args.Uri(x))?,
                    kind: match kind {
                        COREWEBVIEW2_SCRIPT_DIALOG_KIND_CONFIRM => "confirm",
                        COREWEBVIEW2_SCRIPT_DIALOG_KIND_PROMPT => "prompt",
                        COREWEBVIEW2_SCRIPT_DIALOG_KIND_BEFOREUNLOAD => "leave",
                        _ => "alert",
                    },
                    text: cap(pwstr(|x| args.Message(x))?),
                    default: cap(pwstr(|x| args.DefaultText(x))?),
                };
                let defer = Defer(args.GetDeferral()?);
                let _ = p.send_event(Ev::Dialog(id, args, info, defer));
                Ok(())
            })),
            &mut t,
        )?;

        if let Ok(c11) = core.cast::<ICoreWebView2_11>() {
            let p = proxy.clone();
            c11.add_ContextMenuRequested(
                &ContextMenuRequestedEventHandler::create(Box::new(move |_, args| {
                    let Some(args) = args else { return Ok(()) };
                    let items = menu_entries(&args.MenuItems()?)?;
                    args.SetHandled(true)?;
                    let defer = Defer(args.GetDeferral()?);
                    let _ = p.send_event(Ev::PageMenu(id, items, args, defer));
                    Ok(())
                })),
                &mut t,
            )?;
        }
        Ok(())
    }
}

unsafe fn menu_entries(list: &ICoreWebView2ContextMenuItemCollection) -> windows::core::Result<Vec<MenuEntry>> {
    unsafe {
        let mut n = 0;
        list.Count(&mut n)?;
        let mut out: Vec<MenuEntry> = vec![];
        for i in 0..n {
            let it = list.GetValueAtIndex(i)?;
            let mut kind = COREWEBVIEW2_CONTEXT_MENU_ITEM_KIND::default();
            it.Kind(&mut kind)?;
            if kind == COREWEBVIEW2_CONTEXT_MENU_ITEM_KIND_SEPARATOR {
                // Never first or doubled (greyed-out items around it are left out).
                if out.last().is_some_and(|e| !e.label.is_empty()) {
                    out.push(MenuEntry { label: String::new(), command: -1, children: vec![] });
                }
                continue;
            }
            let (mut on, mut checked, mut command) = (BOOL::default(), BOOL::default(), -1);
            it.IsEnabled(&mut on)?;
            // "&Copy" marks the keyboard letter, "&&" is a real ampersand.
            let mut label = pwstr(|x| it.Label(x))?.replace("&&", "\u{1}").replace('&', "").replace('\u{1}', "&").replace('\t', " ");
            if !on.as_bool() || label.is_empty() {
                continue;
            }
            let _ = it.IsChecked(&mut checked);
            it.CommandId(&mut command)?;
            if checked.as_bool() {
                label.insert_str(0, "✓ ");
            }
            let children = if kind == COREWEBVIEW2_CONTEXT_MENU_ITEM_KIND_SUBMENU { menu_entries(&it.Children()?)? } else { vec![] };
            let key = if children.is_empty() { pwstr(|x| it.ShortcutKeyDescription(x))? } else { "›".into() };
            if !key.is_empty() {
                label = format!("{label}\t{key}");
            }
            out.push(MenuEntry { label, command, children });
        }
        if out.last().is_some_and(|e| e.label.is_empty()) {
            out.pop();
        }
        Ok(out)
    }
}

/// `remember`: WebView2 keeps the answer for this site; otherwise it asks again next time.
pub unsafe fn answer_permission(args: &ICoreWebView2PermissionRequestedEventArgs, allow: bool, remember: bool) {
    unsafe {
        if let Ok(a) = args.cast::<ICoreWebView2PermissionRequestedEventArgs3>() {
            let _ = a.SetSavesInProfile(remember);
        }
        let _ = args.SetState(if allow { COREWEBVIEW2_PERMISSION_STATE_ALLOW } else { COREWEBVIEW2_PERMISSION_STATE_DENY });
    }
}

/// Windows' own "Save as" window (it asks before replacing a file).
pub unsafe fn pick_save(hwnd: isize, dir: &std::path::Path, name: &str) -> Option<std::path::PathBuf> {
    use windows::Win32::{
        System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance, CoTaskMemFree},
        UI::Shell::{FileSaveDialog, IFileSaveDialog, IShellItem, SHCreateItemFromParsingName, SIGDN_FILESYSPATH},
    };
    use windows::core::HSTRING;
    unsafe {
        let d: IFileSaveDialog = CoCreateInstance(&FileSaveDialog, None, CLSCTX_INPROC_SERVER).ok()?;
        if let Ok(f) = SHCreateItemFromParsingName::<_, _, IShellItem>(&HSTRING::from(dir), None) {
            let _ = d.SetFolder(&f);
        }
        d.SetFileName(&HSTRING::from(name)).ok()?;
        d.Show(Some(HWND(hwnd as _))).ok()?;
        let p = d.GetResult().ok()?.GetDisplayName(SIGDN_FILESYSPATH).ok()?;
        let s = p.to_string().ok();
        CoTaskMemFree(Some(p.0 as _));
        s.map(Into::into)
    }
}

pub unsafe fn hook_download(op: &ICoreWebView2DownloadOperation, proxy: &Proxy, id: u32) -> R {
    unsafe {
        let mut t = Default::default();
        let p = proxy.clone();
        op.add_BytesReceivedChanged(
            &BytesReceivedChangedEventHandler::create(Box::new(move |_, _| {
                let _ = p.send_event(Ev::DownloadUpdate(id, false));
                Ok(())
            })),
            &mut t,
        )?;
        let p = proxy.clone();
        op.add_StateChanged(
            &StateChangedEventHandler::create(Box::new(move |_, _| {
                let _ = p.send_event(Ev::DownloadUpdate(id, true));
                Ok(())
            })),
            &mut t,
        )
    }
}

pub struct DlInfo {
    pub url: String,
    pub path: String,
    pub received: i64,
    pub total: i64,
    pub state: &'static str,
    /// Why it stopped by itself (empty: it didn't, or the user stopped it).
    pub broke: &'static str,
}

pub unsafe fn download_info(op: &ICoreWebView2DownloadOperation) -> windows::core::Result<DlInfo> {
    unsafe {
        let (mut received, mut total) = (0i64, 0i64);
        op.BytesReceived(&mut received)?;
        op.TotalBytesToReceive(&mut total)?;
        let mut st = COREWEBVIEW2_DOWNLOAD_STATE::default();
        op.State(&mut st)?;
        let mut why = COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON::default();
        if st == COREWEBVIEW2_DOWNLOAD_STATE_INTERRUPTED {
            op.InterruptReason(&mut why)?;
        }
        Ok(DlInfo {
            broke: match why {
                COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_NONE
                | COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_USER_CANCELED
                | COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_USER_PAUSED
                | COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_USER_SHUTDOWN => "",
                COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_FILE_NO_SPACE => "the disk is full",
                COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_FILE_ACCESS_DENIED => "Windows won't allow saving in that folder",
                COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_FILE_MALICIOUS
                | COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_FILE_BLOCKED_BY_POLICY
                | COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_FILE_SECURITY_CHECK_FAILED => "blocked as unsafe",
                COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_NETWORK_FAILED
                | COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_NETWORK_TIMEOUT
                | COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_NETWORK_DISCONNECTED => "the connection dropped",
                _ => "the site stopped sending it",
            },
            url: pwstr(|x| op.Uri(x))?,
            path: pwstr(|x| op.ResultFilePath(x))?,
            received,
            total,
            state: match st {
                COREWEBVIEW2_DOWNLOAD_STATE_COMPLETED => "done",
                COREWEBVIEW2_DOWNLOAD_STATE_INTERRUPTED => {
                    // Pause() leaves a download interrupted-but-resumable.
                    let mut resumable = BOOL::default();
                    let _ = op.CanResume(&mut resumable);
                    if resumable.as_bool() { "paused" } else { "failed" }
                }
                _ => "active",
            },
        })
    }
}

/// Browser shortcuts, caught natively so page scripts can't fake them. `win` = window key.
pub unsafe fn hook_keys(ctl: &ICoreWebView2Controller, proxy: Proxy, win: u32) -> R {
    unsafe {
        let mut t = Default::default();
        ctl.add_AcceleratorKeyPressed(
            &AcceleratorKeyPressedEventHandler::create(Box::new(move |_, args| {
                let Some(args) = args else { return Ok(()) };
                let mut kind = COREWEBVIEW2_KEY_EVENT_KIND::default();
                args.KeyEventKind(&mut kind)?;
                let mut status = COREWEBVIEW2_PHYSICAL_KEY_STATUS::default();
                args.PhysicalKeyStatus(&mut status)?;
                let down = kind == COREWEBVIEW2_KEY_EVENT_KIND_KEY_DOWN || kind == COREWEBVIEW2_KEY_EVENT_KIND_SYSTEM_KEY_DOWN;
                if !down || status.WasKeyDown.as_bool() {
                    return Ok(()); // key-up and auto-repeat
                }
                let mut vk = 0u32;
                args.VirtualKey(&mut vk)?;
                let held = |k: i32| GetKeyState(k) < 0;
                let m = Mods { ctrl: held(VK_CONTROL.0 as i32), shift: held(VK_SHIFT.0 as i32), alt: held(VK_MENU.0 as i32) };
                if let Some(cmd) = shortcut(m, vk) {
                    args.SetHandled(true)?;
                    let _ = proxy.send_event(Ev::Cmd(win, cmd));
                }
                Ok(())
            })),
            &mut t,
        )
    }
}

#[derive(Clone, Copy)]
pub struct Mods {
    pub ctrl: bool,
    pub shift: bool,
    pub alt: bool,
}

/// Our shortcuts. WebView2 itself keeps Ctrl+P print, F5, F12, Alt+arrows; zoom keys are ours so per-site zoom is recorded.
pub fn shortcut(m: Mods, vk: u32) -> Option<Cmd> {
    let Mods { ctrl, shift, alt } = m;
    Some(match (ctrl, shift, alt, vk) {
        (true, false, false, 0x54) => Cmd::New,           // Ctrl+T
        (true, true, false, 0x54) => Cmd::Reopen,         // Ctrl+Shift+T
        (true, false, false, 0x57) | (true, false, false, 0x73) => Cmd::Close(None), // Ctrl+W, Ctrl+F4
        (true, false, false, 0x4E) => Cmd::NewWindow(false), // Ctrl+N
        (true, true, false, 0x4E) => Cmd::NewWindow(true),   // Ctrl+Shift+N
        (true, false, false, 0x09) => Cmd::Next,          // Ctrl+Tab
        (true, true, false, 0x09) => Cmd::Prev,           // Ctrl+Shift+Tab
        (true, false, false, 0x31..=0x39) => Cmd::Index((vk - 0x31) as usize), // Ctrl+1..9
        (true, false, false, 0x4C) | (false, false, true, 0x44) | (false, false, false, 0x75) => Cmd::Focus, // Ctrl+L, Alt+D, F6
        (true, false, false, 0x44) => Cmd::Star,          // Ctrl+D
        (true, false, false, 0x48) => Cmd::Page("history"),   // Ctrl+H
        (true, false, false, 0x4A) => Cmd::Page("downloads"), // Ctrl+J
        (true, true, false, 0x4F) => Cmd::Page("bookmarks"),  // Ctrl+Shift+O
        (true, false, false, 0x46) => Cmd::Find,          // Ctrl+F
        (false, false, false, 0x74) | (true, false, false, 0x52) => Cmd::Reload, // F5, Ctrl+R (page, never the toolbar)
        (false, false, false, 0x7A) => Cmd::Fullscreen,   // F11
        (false, false, true, 0x24) => Cmd::Home,          // Alt+Home
        (true, _, false, 0xBB | 0x6B) => Cmd::Zoom(1),    // Ctrl+= / Ctrl+numpad+
        (true, false, false, 0xBD | 0x6D) => Cmd::Zoom(-1), // Ctrl+- / Ctrl+numpad-
        (true, false, false, 0x30 | 0x60) => Cmd::Zoom(0),  // Ctrl+0
        _ => return None,
    })
}

/// The toolbar is privileged UI: no context menu (Reload would blank it), no zoom, no DevTools,
/// no browser keys (F5 etc. are routed to the page by hook_keys instead).
pub unsafe fn harden_bar(core: &ICoreWebView2) {
    unsafe {
        if let Ok(s) = core.Settings() {
            let _ = s.SetAreDefaultContextMenusEnabled(false);
            let _ = s.SetIsZoomControlEnabled(false);
            let _ = s.SetAreDevToolsEnabled(false);
            if let Ok(s3) = s.cast::<ICoreWebView2Settings3>() {
                let _ = s3.SetAreBrowserAcceleratorKeysEnabled(false);
            }
        }
    }
}

/// Strict tracking prevention (Edge's highest level) for the profile this webview uses.
pub unsafe fn strict_tracking(core: &ICoreWebView2) {
    unsafe {
        if let Ok(p) = core.cast::<ICoreWebView2_13>().and_then(|c| c.Profile()).and_then(|p| p.cast::<ICoreWebView2Profile3>()) {
            let _ = p.SetPreferredTrackingPreventionLevel(COREWEBVIEW2_TRACKING_PREVENTION_LEVEL_STRICT);
        }
    }
}

pub unsafe fn set_muted(core: &ICoreWebView2, on: bool) {
    unsafe {
        if let Ok(c) = core.cast::<ICoreWebView2_8>() {
            let _ = c.SetIsMuted(on);
        }
    }
}

/// Memory saver asks first: a tab with typed-but-unsent form text is kept alive.
pub unsafe fn discard_if_clean(core: &ICoreWebView2, proxy: &Proxy, id: u32) {
    const DIRTY: &str = "[...document.querySelectorAll('textarea,input:not([type=hidden]):not([type=checkbox]):not([type=radio]):not([type=submit]):not([type=button])')].some(e => e.value && e.value !== e.defaultValue)";
    let p = proxy.clone();
    unsafe {
        let _ = core.ExecuteScript(
            &HSTRING::from(DIRTY),
            &ExecuteScriptCompletedHandler::create(Box::new(move |_, r| {
                if r == "false" {
                    let _ = p.send_event(Ev::Discard(id));
                }
                Ok(())
            })),
        );
    }
}

pub unsafe fn playing_audio(core: &ICoreWebView2) -> bool {
    let mut on = BOOL::default();
    unsafe { core.cast::<ICoreWebView2_8>().and_then(|w| w.IsDocumentPlayingAudio(&mut on)).is_ok() && on.as_bool() }
}

/// Hidden tabs: freeze timers (skipped while playing audio) and trim memory. Best effort.
pub unsafe fn set_background(core: &ICoreWebView2, hidden: bool) {
    unsafe {
        if let Ok(w) = core.cast::<ICoreWebView2_19>() {
            let _ = w.SetMemoryUsageTargetLevel(if hidden {
                COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_LOW
            } else {
                COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_NORMAL
            });
        }
        if hidden && let Ok(w) = core.cast::<ICoreWebView2_3>() {
            let _ = w.TrySuspend(&TrySuspendCompletedHandler::create(Box::new(|_, _| Ok(()))));
        }
    }
}

pub unsafe fn set_passwords(core: &ICoreWebView2, on: bool) {
    unsafe {
        if let Ok(s) = core.Settings().and_then(|s| s.cast::<ICoreWebView2Settings4>()) {
            let _ = s.SetIsPasswordAutosaveEnabled(on);
            let _ = s.SetIsGeneralAutofillEnabled(on);
        }
    }
}

pub unsafe fn find(core: &ICoreWebView2) -> R {
    unsafe {
        let env = core.cast::<ICoreWebView2_2>()?.Environment()?.cast::<ICoreWebView2Environment15>()?;
        let opts = env.CreateFindOptions()?;
        opts.SetFindTerm(&HSTRING::new())?;
        opts.SetSuppressDefaultFindDialog(false)?; // show WebView2's own find bar
        core.cast::<ICoreWebView2_28>()?.Find()?.Start(&opts, &FindStartCompletedHandler::create(Box::new(|_| Ok(()))))
    }
}

pub unsafe fn print(core: &ICoreWebView2) -> R {
    unsafe { core.cast::<ICoreWebView2_16>()?.ShowPrintUI(COREWEBVIEW2_PRINT_DIALOG_KIND_BROWSER) }
}

/// Mouse position in screen pixels.
pub fn cursor_pos() -> (i32, i32) {
    let mut pt = POINT::default();
    let _ = unsafe { GetCursorPos(&mut pt) };
    (pt.x, pt.y)
}

pub unsafe fn is_foreground(hwnd: isize) -> bool {
    unsafe { GetForegroundWindow().0 as isize == hwnd }
}

/// Windows 11 rounded corners on our frameless window (no-op on Windows 10).
pub unsafe fn round_corners(hwnd: isize) {
    use windows::Win32::Graphics::Dwm::{DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND, DwmSetWindowAttribute};
    unsafe {
        let pref = DWMWCP_ROUND;
        let _ = DwmSetWindowAttribute(
            HWND(hwnd as _),
            DWMWA_WINDOW_CORNER_PREFERENCE,
            &pref as *const _ as _,
            std::mem::size_of_val(&pref) as u32,
        );
    }
}

// ---- Single instance: a named mutex, and a posted message telling the running copy to read open.txt.

use windows::Win32::Foundation::{CloseHandle, ERROR_ALREADY_EXISTS, GetLastError, HANDLE, LPARAM, WPARAM};

/// Some(lock) when we are the first instance; None when another one is already running.
pub unsafe fn single_instance() -> Option<HANDLE> {
    unsafe {
        match windows::Win32::System::Threading::CreateMutexW(None, false, windows::core::w!("Local\\SimpleBrowse.Instance")) {
            Ok(h) if GetLastError() == ERROR_ALREADY_EXISTS => {
                let _ = CloseHandle(h);
                None
            }
            Ok(h) => Some(h),
            Err(_) => Some(HANDLE::default()), // can't tell: run rather than refuse to start
        }
    }
}

pub unsafe fn release_instance(h: HANDLE) {
    if !h.is_invalid() {
        unsafe {
            let _ = CloseHandle(h);
        }
    }
}

pub unsafe fn open_message() -> u32 {
    unsafe { RegisterWindowMessageW(windows::core::w!("SimpleBrowse.Open")) }
}

/// Tag our top-level windows so a second launch can find us.
pub unsafe fn mark_window(hwnd: isize) {
    unsafe {
        let _ = SetPropW(HWND(hwnd as _), windows::core::w!("SimpleBrowse"), Some(HANDLE(1 as _)));
    }
}

pub unsafe fn notify_running() {
    unsafe extern "system" fn each(h: HWND, l: LPARAM) -> BOOL {
        unsafe {
            if !GetPropW(h, windows::core::w!("SimpleBrowse")).is_invalid() {
                *(l.0 as *mut HWND) = h;
                return false.into();
            }
        }
        true.into()
    }
    unsafe {
        let mut found = HWND::default();
        let _ = EnumWindows(Some(each), LPARAM(&mut found as *mut HWND as isize));
        if !found.is_invalid() {
            let _ = AllowSetForegroundWindow(ASFW_ANY);
            // We were just launched by the user's click, so Windows lets *us* raise a window; the running copy
            // asking for focus itself is often refused (it would only flash in the taskbar).
            use windows::Win32::UI::WindowsAndMessaging::{IsIconic, SW_RESTORE, SetForegroundWindow, ShowWindow};
            if IsIconic(found).as_bool() {
                let _ = ShowWindow(found, SW_RESTORE);
            }
            let _ = SetForegroundWindow(found);
            let _ = PostMessageW(Some(found), open_message(), WPARAM(0), LPARAM(0));
        }
    }
}

// ---- Extensions (WebView2 profile API). Installed extensions persist in the profile.

fn profile7(core: &ICoreWebView2) -> windows::core::Result<ICoreWebView2Profile7> {
    unsafe { core.cast::<ICoreWebView2_13>()?.Profile()?.cast() }
}

/// -> Ev::Extensions(id, name, enabled)
pub unsafe fn list_extensions(core: &ICoreWebView2, proxy: &Proxy) {
    let p = proxy.clone();
    let Ok(prof) = profile7(core) else { return };
    unsafe {
        let _ = prof.GetBrowserExtensions(&ProfileGetBrowserExtensionsCompletedHandler::create(Box::new(move |_, list| {
            let mut v = Vec::new();
            if let Some(l) = list {
                let mut n = 0;
                l.Count(&mut n)?;
                for i in 0..n {
                    let e = l.GetValueAtIndex(i)?;
                    let mut on = BOOL::default();
                    let _ = e.IsEnabled(&mut on);
                    v.push((pwstr(|s| e.Id(s))?, pwstr(|s| e.Name(s))?, on.as_bool()));
                }
            }
            let _ = p.send_event(Ev::Extensions(v));
            Ok(())
        })));
    }
}

/// Load an unpacked extension folder -> Ev::ExtAdded(Ok(id) | Err(message), folder)
pub unsafe fn add_extension(core: &ICoreWebView2, proxy: &Proxy, folder: std::path::PathBuf) {
    let p = proxy.clone();
    let f = folder.clone();
    let r = profile7(core).and_then(|prof| unsafe {
        prof.AddBrowserExtension(
            &HSTRING::from(folder.as_path()),
            &ProfileAddBrowserExtensionCompletedHandler::create(Box::new(move |hr, ext| {
                let id = match (hr, ext) {
                    (Ok(()), Some(e)) => pwstr(|s| e.Id(s)).map_err(|e| e.message()),
                    (Err(e), _) => Err(e.message()),
                    _ => Err("not loaded".into()),
                };
                let _ = p.send_event(Ev::ExtAdded(id, f));
                Ok(())
            })),
        )
    });
    if let Err(e) = r {
        let _ = proxy.send_event(Ev::ExtAdded(Err(e.message()), folder));
    }
}

/// Remove (on = None) or enable/disable one extension, then re-list.
pub unsafe fn change_extension(core: &ICoreWebView2, proxy: &Proxy, id: String, on: Option<bool>) {
    let (p, c) = (proxy.clone(), core.clone());
    let Ok(prof) = profile7(core) else { return };
    unsafe {
        let _ = prof.GetBrowserExtensions(&ProfileGetBrowserExtensionsCompletedHandler::create(Box::new(move |_, list| {
            let Some(l) = list else { return Ok(()) };
            let mut n = 0;
            l.Count(&mut n)?;
            for i in 0..n {
                let e = l.GetValueAtIndex(i)?;
                if pwstr(|s| e.Id(s))? != id {
                    continue;
                }
                let (p1, c1) = (p.clone(), c.clone());
                let done = move || list_extensions(&c1, &p1);
                match on {
                    None => e.Remove(&BrowserExtensionRemoveCompletedHandler::create(Box::new(move |_| {
                        done();
                        Ok(())
                    })))?,
                    Some(on) => e.Enable(on, &BrowserExtensionEnableCompletedHandler::create(Box::new(move |_| {
                        done();
                        Ok(())
                    })))?,
                }
            }
            Ok(())
        })));
    }
}

/// Native "Open" dialog for a .zip or an unpacked extension's manifest.json.
pub unsafe fn pick_extension_file(hwnd: isize) -> Option<std::path::PathBuf> {
    use windows::Win32::{
        System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance, CoTaskMemFree},
        UI::Shell::{Common::COMDLG_FILTERSPEC, FileOpenDialog, IFileOpenDialog, SIGDN_FILESYSPATH},
    };
    use windows::core::w;
    unsafe {
        let d: IFileOpenDialog = CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER).ok()?;
        let f = [COMDLG_FILTERSPEC { pszName: w!("Extension (.zip or manifest.json)"), pszSpec: w!("*.zip;manifest.json") }];
        d.SetFileTypes(&f).ok()?;
        d.SetTitle(w!("Add extension")).ok()?;
        d.Show(Some(HWND(hwnd as _))).ok()?;
        let p = d.GetResult().ok()?.GetDisplayName(SIGDN_FILESYSPATH).ok()?;
        let s = p.to_string().ok();
        CoTaskMemFree(Some(p.0 as _));
        s.map(Into::into)
    }
}

/// Put this process in a kill-on-close job: the WebView2 processes it starts inherit the job,
/// so they always die with SimplyBrowse (even after a crash or a Task Manager kill).
pub unsafe fn tie_children() {
    use windows::Win32::System::{JobObjects::*, Threading::GetCurrentProcess};
    unsafe {
        let Ok(job) = CreateJobObjectW(None, None) else { return };
        let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        // BREAKAWAY_OK: the crash restart and the files we open in other apps must outlive us.
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE | JOB_OBJECT_LIMIT_BREAKAWAY_OK;
        let _ = SetInformationJobObject(job, JobObjectExtendedLimitInformation, &info as *const _ as _, size_of_val(&info) as u32);
        let _ = AssignProcessToJobObject(job, GetCurrentProcess());
        JOB.store(job.0 as isize, std::sync::atomic::Ordering::Relaxed);
        // The handle is never closed on purpose: Windows closes it when we exit, which kills the job.
    }
}

static JOB: std::sync::atomic::AtomicIsize = std::sync::atomic::AtomicIsize::new(0);

/// RAM of SimplyBrowse plus every WebView2 process it started (they all live in our job), in MB.
/// Private working set: the number Task Manager's Memory column shows.
pub fn memory_mb() -> u64 {
    use windows::Win32::System::{
        JobObjects::{JobObjectBasicProcessIdList, QueryInformationJobObject},
        ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS, PROCESS_MEMORY_COUNTERS_EX2},
        Threading::{OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION},
    };
    let job = JOB.load(std::sync::atomic::Ordering::Relaxed);
    if job == 0 {
        return 0;
    }
    // Header (two u32 = one usize) then the ids.
    let mut buf = [0usize; 257];
    unsafe {
        if QueryInformationJobObject(Some(HANDLE(job as _)), JobObjectBasicProcessIdList, buf.as_mut_ptr() as _, size_of_val(&buf) as u32, None).is_err() {
            return 0;
        }
        let n = (buf[0] >> 32) as usize; // NumberOfProcessIdsInList
        let mut total = 0u64;
        for &pid in &buf[1..=n.min(256)] {
            let Ok(h) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid as u32) else { continue };
            let mut c = PROCESS_MEMORY_COUNTERS_EX2 { cb: size_of::<PROCESS_MEMORY_COUNTERS_EX2>() as u32, ..Default::default() };
            if GetProcessMemoryInfo(h, &mut c as *mut _ as *mut PROCESS_MEMORY_COUNTERS, c.cb).is_ok() {
                total += c.PrivateWorkingSetSize as u64;
            }
            let _ = CloseHandle(h);
        }
        total >> 20
    }
}

/// Network limiter for one tab or panel via DevTools emulation (0 = unlimited).
pub unsafe fn net_limit(core: &ICoreWebView2, mbps: u32) {
    let bps = if mbps == 0 { -1 } else { mbps as i64 * 125_000 }; // Mbit/s -> bytes/s
    let call = |m: &str, p: String| unsafe {
        let _ = core.CallDevToolsProtocolMethod(&HSTRING::from(m), &HSTRING::from(p), &CallDevToolsProtocolMethodCompletedHandler::create(Box::new(|_, _| Ok(()))));
    };
    if mbps > 0 {
        call("Network.enable", "{}".into());
    }
    call("Network.emulateNetworkConditions", format!(r#"{{"offline":false,"latency":0,"downloadThroughput":{bps},"uploadThroughput":{bps}}}"#));
}

/// Restart handoff: wait (max 15 s) for the previous SimplyBrowse to exit, so its WebView2
/// processes (killed with it by the job) are gone before we start our own on the same profile.
pub fn wait_for_exit(pid: u32) {
    use windows::Win32::System::Threading::{OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject};
    unsafe {
        if let Ok(h) = OpenProcess(PROCESS_SYNCHRONIZE, false, pid) {
            let _ = WaitForSingleObject(h, 15_000);
            let _ = CloseHandle(h);
        }
    }
}

/// Windows "app mode" is dark (Settings > Personalization > Colors).
/// A REG_SZ value under HKCU ("" = the key's default value).
pub fn reg_str(key: &str, name: &str) -> Option<String> {
    use windows::Win32::System::Registry::{HKEY_CURRENT_USER, RRF_RT_REG_SZ, RegGetValueW};
    let mut buf = [0u16; 1024];
    let mut n = (buf.len() * 2) as u32;
    let name = (!name.is_empty()).then(|| HSTRING::from(name));
    let ok = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            &HSTRING::from(key),
            name.as_ref().map_or(windows::core::PCWSTR::null(), |n| windows::core::PCWSTR(n.as_ptr())),
            RRF_RT_REG_SZ,
            None,
            Some(buf.as_mut_ptr() as _),
            Some(&mut n),
        )
    }
    .is_ok();
    ok.then(|| String::from_utf16_lossy(&buf[..(n as usize / 2).saturating_sub(1)]))
}

/// Does Windows open https links with us? (Newer Windows 11 builds keep the choice under UserChoiceLatest.)
pub fn is_default_browser() -> bool {
    ["UserChoiceLatest", "UserChoice"].iter().find_map(|k| reg_str(&format!(r"Software\Microsoft\Windows\Shell\Associations\UrlAssociations\https\{k}"), "ProgId"))
        .is_some_and(|p| p == "SimpleBrowseURL")
}

pub fn system_dark() -> bool {
    use windows::Win32::System::Registry::{HKEY_CURRENT_USER, RRF_RT_REG_DWORD, RegGetValueW};
    let mut v = 1u32;
    let mut n = 4u32;
    unsafe {
        let _ = RegGetValueW(
            HKEY_CURRENT_USER,
            windows::core::w!(r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize"),
            windows::core::w!("AppsUseLightTheme"),
            RRF_RT_REG_DWORD,
            None,
            Some(&mut v as *mut u32 as _),
            Some(&mut n),
        );
    }
    v == 0
}
