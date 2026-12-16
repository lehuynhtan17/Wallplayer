//! TikTok channel.
//!
//! TikTok has no public feed API. So an off-screen TikTok page (with your own TikTok session: the same
//! WebView2 cookies as the sign-in window) opens For You or a search, and a small script in that page
//! collects the videos TikTok's own site receives. The skin plays each video in TikTok's official embed
//! player (www.tiktok.com/player/v1/<id>). The page stays muted and paused; it is never closed at
//! runtime (closing a busy WebView2 window can take the shared engine down), only emptied.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::Serialize;
use serde_json::Value;
use tauri::webview::NewWindowResponse;
use tauri::{AppHandle, Emitter, Manager, Url, WebviewUrl, WebviewWindow, WebviewWindowBuilder, WindowEvent};
#[cfg(windows)]
use webview2_com::Microsoft::Web::WebView2::Win32::{
    ICoreWebView2_2, COREWEBVIEW2_WEB_RESOURCE_CONTEXT, COREWEBVIEW2_WEB_RESOURCE_CONTEXT_IMAGE, COREWEBVIEW2_WEB_RESOURCE_CONTEXT_MEDIA,
};
#[cfg(windows)]
use webview2_com::{ExecuteScriptCompletedHandler, WebResourceRequestedEventHandler};
#[cfg(windows)]
use windows_core::{Interface, HSTRING};
#[cfg(windows)]
use windows::Win32::Foundation::HWND;
#[cfg(windows)]
use windows::Win32::UI::WindowsAndMessaging::{GetWindowLongPtrW, SetWindowLongPtrW, GWL_EXSTYLE, WS_EX_TOOLWINDOW};

const LABEL: &str = "tiktok-feed";
/// A second off-screen TikTok page, on the video you act on (like, save, comments).
const ACT: &str = "tiktok-act";
/// A third one, on the profile you open (its details and its videos).
const USER: &str = "tiktok-user";
const OFF: f64 = -32000.0;
/// The hidden pages load no videos or pictures (only TikTok's lists), so the video you watch gets the
/// whole connection; off while a page is on screen for TikTok's check (its puzzle is a picture).
static QUIET: AtomicBool = AtomicBool::new(true);
/// Counts every time a page is put on screen or away, so a watcher knows when it is out of date.
static SHOWN: AtomicU64 = AtomicU64::new(0);

/// One TikTok video, as the skin needs it.
#[derive(Serialize, Clone, Debug, Default)]
pub struct Clip {
    pub id: String,
    pub desc: String,
    pub cover: String,
    pub duration: f64,
    pub width: f64,
    pub height: f64,
    pub author: String,
    pub nick: String,
    pub avatar: String,
    pub music: String,
    pub likes: f64,
    pub comments: f64,
    pub shares: f64,
    pub plays: f64,
    pub saves: f64,
    /// you liked it / saved it (signed in)
    pub liked: bool,
    pub saved: bool,
}

/// One comment under a video.
#[derive(Serialize, Clone, Debug, Default)]
pub struct Comment {
    pub id: String,
    pub text: String,
    pub likes: f64,
    pub replies: f64,
    pub time: f64,
    pub nick: String,
    pub user: String,
    pub avatar: String,
}

/// A TikTok account, as its profile shows it.
#[derive(Serialize, Clone, Debug, Default)]
pub struct Profile {
    pub name: String,
    pub nick: String,
    pub avatar: String,
    pub bio: String,
    pub verified: bool,
    pub private: bool,
    pub following: f64,
    pub followers: f64,
    pub likes: f64,
    pub videos: f64,
}

/// What the page collected since the last call.
#[derive(Serialize, Default)]
pub struct Take {
    pub clips: Vec<Clip>,
    /// on a profile page: that account
    pub user: Option<Profile>,
    /// TikTok says there are more videos to load
    pub more: bool,
    /// TikTok shows a "verify you are human" check in the page
    pub captcha: bool,
    pub ready: bool,
}

/// Runs in the TikTok page before TikTok's own scripts. It reads the answers of the feed / search
/// requests the site makes (it changes nothing in them), keeps every video silent and still, and lets
/// Wallplayer take the list and ask for more (by scrolling the page).
const HOOK: &str = r#"(() => {
  if (window.top !== window || !/(^|\.)tiktok\.com$/.test(location.hostname) || window.__wptt) return;
  // "puzzle only": while the page is shown for TikTok's check (the app sets window.name), everything but the check is
  // hidden. If no check shows up within 12 s the whole page comes back (see fullView), so nothing is ever blank.
  if (window.name === 'wp-check'){
    const st = document.createElement('style'); st.id = 'wp-focus';
    st.textContent = 'html,body{background:#1c1c1e !important} body *{visibility:hidden !important} [id*="captcha" i],[class*="captcha" i],[id*="captcha" i] *,[class*="captcha" i] *{visibility:visible !important}';
    (document.head || document.documentElement).appendChild(st);
    setTimeout(() => { if (!document.querySelector('[id*="captcha" i],[class*="captcha" i]')){ st.remove(); window.__wpFull = true } }, 12000);
  }
  const Q = [], seen = new Set(), C = []; let more = true, res = null, prof = null;
  // video lists of every page (For You, Following, Friends, a profile: …/item_list/; a search: …/full/), comments,
  // like / save answers, a profile's details
  const LIST = /\/api\/[\w\/-]*?(item_list|search\/(item|general)\/full)\//, OTHER = /\/api\/(comment\/list|commit\/item\/digg|item\/collect|user\/detail)\//;
  const WANT = {test: u => LIST.test(u) || OTHER.test(u)};
  // a profile page (/@name): its own videos only (not reposts or suggestions)
  const who = () => { const m = location.pathname.match(/^\/@([\w.]+)\/?$/); return m ? m[1].toLowerCase() : '' };
  const st = (s, s2, k) => +((s && s[k] != null ? s[k] : s2 && s2[k]) || 0) || 0;
  const pu = i => { if (!i || !i.user || !i.user.uniqueId) return null; const u = i.user, s = i.stats, s2 = i.statsV2;
    return {name: String(u.uniqueId), nick: String(u.nickname || ''), avatar: String(u.avatarLarger || u.avatarMedium || u.avatarThumb || ''), bio: String(u.signature || ''),
      verified: !!u.verified, private: !!u.privateAccount, following: st(s, s2, 'followingCount'), followers: st(s, s2, 'followerCount'),
      likes: st(s, s2, 'heartCount') || st(s, s2, 'heart'), videos: st(s, s2, 'videoCount')} };
  const ssr = () => { try { const e = document.getElementById('__UNIVERSAL_DATA_FOR_REHYDRATION__'); if (!e) return null;
    const j = JSON.parse(e.textContent), d = j && j.__DEFAULT_SCOPE__ && j.__DEFAULT_SCOPE__['webapp.user-detail']; return pu(d && d.userInfo) } catch(e){ return null } };
  const num = (s, s2, k) => +((s && s[k] != null ? s[k] : s2 && s2[k]) || 0) || 0;
  const pick = it => {
    if (!it || !it.id || !it.video || it.isAd || it.imagePost || it.liveRoomInfo) return null;
    const v = it.video, a = it.author || {}, m = it.music || {}, s = it.stats, s2 = it.statsV2;
    if (!(+v.duration > 0)) return null;
    return {id: String(it.id), desc: String(it.desc || ''), cover: String(v.cover || v.originCover || ''), duration: +v.duration || 0,
      width: +v.width || 0, height: +v.height || 0, author: String(a.uniqueId || ''), nick: String(a.nickname || ''),
      avatar: String(a.avatarThumb || a.avatarMedium || ''), music: String(m.title || ''),
      likes: num(s, s2, 'diggCount'), comments: num(s, s2, 'commentCount'), shares: num(s, s2, 'shareCount'), plays: num(s, s2, 'playCount'),
      saves: num(s, s2, 'collectCount'), liked: !!it.digged, saved: !!it.collected};
  };
  const cm = c => { const u = c.user || {}, av = (u.avatar_thumb && u.avatar_thumb.url_list) || [];
    return {id: String(c.cid || ''), item: String(c.aweme_id || ''), text: String(c.text || ''), likes: +c.digg_count || 0, replies: +c.reply_comment_total || 0,
      time: +c.create_time || 0, nick: String(u.nickname || ''), user: String(u.unique_id || ''), avatar: String(av[0] || '')} };
  const eat = (url, body) => {
    if (!WANT.test(url)) return;
    let j = body; if (typeof j === 'string'){ try { j = JSON.parse(j) } catch(e){ return } }
    if (!j || typeof j !== 'object') return;
    if (/comment\/list/.test(url)){ for (const c of j.comments || []) C.push(cm(c)); return }
    if (/commit\/item\/digg|item\/collect/.test(url)){ res = {ok: j.status_code === 0 || j.statusCode === 0}; return }
    if (/user\/detail/.test(url)){ const p = pu(j.userInfo); if (p) prof = p; return }
    const raw = j.itemList || j.item_list || (Array.isArray(j.data) ? j.data.map(d => d && d.item).filter(Boolean) : []);
    if ('hasMore' in j) more = !!j.hasMore; else if ('has_more' in j) more = !!j.has_more;
    const mine = who();
    for (const it of raw || []){ const c = pick(it); if (c && !seen.has(c.id) && (!mine || c.author.toLowerCase() === mine)){ seen.add(c.id); Q.push(c) } }
  };
  try {
    const F = window.fetch;
    if (F) window.fetch = new Proxy(F, {apply(t, self, args){
      const p = Reflect.apply(t, self, args);
      try { const a = args[0], url = typeof a === 'string' ? a : (a && a.url) || String(a);
        if (WANT.test(url)) p.then(r => r.clone().text()).then(x => eat(url, x)).catch(() => {}) } catch(e){}
      return p }});
    const XP = XMLHttpRequest.prototype;
    XP.open = new Proxy(XP.open, {apply(t, self, args){ try { self.__wpu = String(args[1]) } catch(e){} return Reflect.apply(t, self, args) }});
    XP.send = new Proxy(XP.send, {apply(t, self, args){
      try { if (self.__wpu && WANT.test(self.__wpu)) self.addEventListener('load', () => { try { eat(self.__wpu, self.responseType === 'json' ? self.response : self.responseText) } catch(e){} }) } catch(e){}
      return Reflect.apply(t, self, args) }});
  } catch(e){}
  try { HTMLMediaElement.prototype.play = function(){ try { this.muted = true; this.pause() } catch(e){} return Promise.resolve() } } catch(e){}
  setInterval(() => { document.querySelectorAll('video,audio').forEach(v => { try { v.muted = true; if (!v.paused) v.pause() } catch(e){} }) }, 2000);
  Object.defineProperty(window, '__wptt', {enumerable: false, value: {
    take(){ const clips = Q.splice(0, Q.length);
      const captcha = [...document.querySelectorAll('[id*="captcha" i],[class*="captcha" i]')].some(e => e.offsetWidth > 150 && e.offsetHeight > 120);
      const me = who(); if (me && !(prof && prof.name.toLowerCase() === me)) prof = ssr() || prof;
      return {clips, more, captcha, ready: document.readyState !== 'loading', user: me && prof && prof.name.toLowerCase() === me ? prof : null} },
    // the video page (second window): press its like / save / comments button
    find(kind, id){
      const sel = {like: '[data-e2e="like-icon"],[data-e2e="browse-like-icon"]', save: '[data-e2e="favorite-icon"],[data-e2e="browse-favorite-icon"],[data-e2e="undefined-icon"]',
        comment: '[data-e2e="comment-icon"],[data-e2e="browse-comment-icon"]'}[kind];
      const all = [...document.querySelectorAll(sel)].filter(b => b.offsetParent !== null || b.getClientRects().length);
      const mine = id && all.find(b => { const box = b.closest('article,section,[id^="one-column-item"],[class*="ItemContainer"],[class*="VideoWrapper"]');
        return box && box.querySelector('[href*="' + id + '"],[id*="' + id + '"],[data-video-id="' + id + '"]') });
      return mine || all[0] || null },
    has(id){ return (!id || location.pathname.indexOf(id) >= 0) && !!this.find('like', id) },
    act(kind, id){ const b = this.find(kind, id); if (!b) return false;
      res = null; this.before = b.outerHTML; this.b = b; b.click(); return true },
    check(){ return [...document.querySelectorAll('[id*="captcha" i],[class*="captcha" i]')].some(e => e.offsetWidth > 150 && e.offsetHeight > 120) },
    fullView(){ return !!window.__wpFull },
    acted(){ if (res) return {done: true, ok: res.ok}; const b = this.b; return {done: false, changed: !!(b && b.isConnected && b.outerHTML !== this.before)} },
    openComments(id){ if (C.some(c => c.item === id)) return true; const b = this.find('comment', id); if (b) b.click();
      // the side panel may open on "You may like": pick its Comments tab
      setTimeout(() => { const t = [...document.querySelectorAll('[role="tab"],[data-e2e*="comment-tab"],[class*="TabItem"]')].find(e => /comment|bình luận/i.test(e.textContent || '') || /comment/i.test(e.getAttribute('data-e2e') || ''));
        if (t && t.getAttribute('aria-selected') !== 'true') t.click() }, 700);
      // and if the page still has not asked TikTok for them, ask (TikTok's own request code signs it)
      setTimeout(() => { if (!C.some(c => c.item === id)) fetch('/api/comment/list/?aid=1988&count=30&cursor=0&aweme_id=' + id, {credentials: 'include'}).catch(() => {}) }, 2600);
      return !!b },
    comments(item){ return C.filter(c => !item || c.item === item) },
    more(){ const s = [document.scrollingElement, ...document.querySelectorAll('div,main')].filter(e => e && e.scrollHeight > e.clientHeight + 200 && (e === document.scrollingElement || /(auto|scroll)/.test(getComputedStyle(e).overflowY)));
      s.forEach(e => { e.scrollTop = e.scrollHeight });
      const a = document.querySelectorAll('article,[data-e2e="search_video-item"]'); if (a.length) a[a.length - 1].scrollIntoView({block: 'end'}) }
  }});
})();"#;

fn url_for(mode: &str, query: &str) -> String {
    let q = query.trim();
    match mode {
        "search" if !q.is_empty() => format!("https://www.tiktok.com/search/video?q={}", urlencoding::encode(q)),
        "following" => "https://www.tiktok.com/following".to_string(),
        "friends" => "https://www.tiktok.com/friends".to_string(),
        _ => "https://www.tiktok.com/foryou".to_string(),
    }
}

/// A TikTok user name as TikTok allows it (letters, digits, "_" and ".").
fn user_name(name: &str) -> Option<&str> {
    let n = name.trim().trim_start_matches('@');
    (!n.is_empty() && n.len() <= 32 && n.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '.')).then_some(n)
}

fn label_of(page: Option<&str>) -> &'static str {
    if page == Some("user") { USER } else { LABEL }
}

/// Answer the hidden page's video and picture requests with nothing (see QUIET).
/// (Windows only: WebKit has no such hook; there the hidden page just loads them.)
#[cfg(not(windows))]
fn quiet(_w: &WebviewWindow) {}

#[cfg(windows)]
fn quiet(w: &WebviewWindow) {
    let _ = w.with_webview(|wv| unsafe {
        let Ok(core) = wv.controller().CoreWebView2() else { return };
        let Ok(env) = core.cast::<ICoreWebView2_2>().and_then(|c| c.Environment()) else { return };
        for ctx in [COREWEBVIEW2_WEB_RESOURCE_CONTEXT_MEDIA, COREWEBVIEW2_WEB_RESOURCE_CONTEXT_IMAGE] {
            let _ = core.AddWebResourceRequestedFilter(&HSTRING::from("*"), ctx);
        }
        let handler = WebResourceRequestedEventHandler::create(Box::new(move |_sender, args| {
            let Some(args) = args else { return Ok(()) };
            if !QUIET.load(Ordering::Relaxed) {
                return Ok(());
            }
            let mut ctx = COREWEBVIEW2_WEB_RESOURCE_CONTEXT::default();
            args.ResourceContext(&mut ctx)?;
            if ctx == COREWEBVIEW2_WEB_RESOURCE_CONTEXT_MEDIA || ctx == COREWEBVIEW2_WEB_RESOURCE_CONTEXT_IMAGE {
                if let Ok(r) = env.CreateWebResourceResponse(None, 204, &HSTRING::from("No Content"), &HSTRING::from("")) {
                    let _ = args.SetResponse(&r);
                }
            }
            Ok(())
        }));
        let mut token = 0i64;
        let _ = core.add_WebResourceRequested(&handler, &mut token);
    });
}

/// Out of sight and out of Alt+Tab, but still "on screen" for TikTok's page so it keeps loading.
pub(crate) fn tuck(w: &WebviewWindow) {
    let _ = w.set_always_on_top(false);
    let _ = w.set_decorations(false);
    let _ = w.set_position(tauri::LogicalPosition::new(OFF, OFF));
    let _ = w.set_skip_taskbar(true);
    #[cfg(windows)]
    tool_window(w, true);
}

/// Windows: a "tool window" has no taskbar button and no Alt+Tab entry.
#[cfg(windows)]
fn tool_window(w: &WebviewWindow, on: bool) {
    if let Ok(h) = w.hwnd() {
        unsafe {
            let hwnd = HWND(h.0 as *mut core::ffi::c_void);
            let ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
            let bit = WS_EX_TOOLWINDOW.0 as isize;
            SetWindowLongPtrW(hwnd, GWL_EXSTYLE, if on { ex | bit } else { ex & !bit });
        }
    }
}

/// Bring a page on screen as a real window (title bar, ✕, taskbar button, on top) so the person can answer
/// TikTok's check and close it. (Before 1.0.22 it was a bare, borderless window with nothing to close.)
fn present(w: &WebviewWindow) {
    #[cfg(windows)]
    tool_window(w, false);
    let _ = w.set_decorations(true);
    let _ = w.set_skip_taskbar(false);
    let _ = w.set_title("TikTok · quick check");
    let _ = w.set_size(tauri::LogicalSize::new(480.0, 640.0)); // the check alone; see HOOK "puzzle only"
    let _ = w.center();
    let _ = w.set_always_on_top(true);
    let _ = w.show();
    let _ = w.set_focus();
}

/// Which page a window is, as the skin names it.
fn name_of(label: &str) -> &'static str {
    match label { ACT => "video", USER => "user", _ => "feed" }
}

/// Put a page away again (✕, Done, the check was answered, or too long): back out of sight, quiet again,
/// and tell the skin so it can try again.
fn away(w: &WebviewWindow) {
    SHOWN.fetch_add(1, Ordering::SeqCst);
    QUIET.store(true, Ordering::Relaxed);
    let _ = w.set_title("Wallplayer · TikTok");
    let _ = w.eval("window.name = ''");
    tuck(w);
    let _ = w.app_handle().emit("tiktok-check-done", name_of(w.label()));
}

/// Every window of ours that is not the main page may only go to TikTok's own sites: a link, a pop-up or an
/// "open in the app" redirect must never open a second window or leave TikTok.
fn tiktok_host(u: &Url) -> bool {
    match u.scheme() {
        "about" => true,
        "http" | "https" => u.host_str().map_or(false, |h| {
            ["tiktok.com", "tiktokv.com", "tiktokcdn.com", "tiktokcdn-us.com", "tiktokw.us", "byteoversea.com", "ibytedtos.com", "musical.ly", "ttwstatic.com"]
                .iter()
                .any(|d| h == *d || h.ends_with(&format!(".{d}")))
        }),
        _ => false,
    }
}

/// Open For You ("foryou"), Following ("following"), Friends ("friends") or a search ("search") in the
/// off-screen page.
pub fn feed(app: &AppHandle, mode: &str, query: &str) -> Result<(), String> {
    page(app, LABEL, &url_for(mode, query))
}

/// Open someone's profile (its details and videos) in its own off-screen page; "" empties that page.
pub fn user(app: &AppHandle, name: &str) -> Result<(), String> {
    if name.trim().is_empty() {
        if let (Some(w), Ok(u)) = (app.get_webview_window(USER), Url::parse("about:blank")) {
            let _ = w.navigate(u);
        }
        return Ok(());
    }
    let n = user_name(name).ok_or("Not a TikTok user name")?;
    page(app, USER, &format!("https://www.tiktok.com/@{n}"))
}

fn page(app: &AppHandle, label: &str, url: &str) -> Result<(), String> {
    let u = Url::parse(url).map_err(|e| e.to_string())?;
    if let Some(w) = app.get_webview_window(label) {
        return w.navigate(u).map_err(|e| e.to_string());
    }
    let w = WebviewWindowBuilder::new(app, label, WebviewUrl::External(u))
        .title(if label == USER { "Wallplayer · TikTok profile" } else { "Wallplayer · TikTok" })
        .inner_size(480.0, 860.0)
        .position(OFF, OFF)
        .decorations(false)
        .skip_taskbar(true)
        .focused(false)
        .user_agent(crate::accounts::ua())
        .additional_browser_args(crate::accounts::BROWSER_ARGS)
        .initialization_script(HOOK)
        .on_new_window(|_, _| NewWindowResponse::Deny)
        .on_navigation(tiktok_host)
        .build()
        .map_err(|e| e.to_string())?;
    tuck(&w);
    quiet(&w);
    let w2 = w.clone();
    w.on_window_event(move |e| {
        if let WindowEvent::CloseRequested { api, .. } = e {
            api.prevent_close();
            away(&w2);
        }
    });
    crate::guard::watch(&w, false);
    Ok(())
}

/// Leaving the TikTok channel: empty the page (it stays, for next time).
pub fn stop(app: &AppHandle) {
    SHOWN.fetch_add(1, Ordering::SeqCst); // a check window still on screen is put away too
    QUIET.store(true, Ordering::Relaxed);
    for label in [LABEL, ACT, USER] {
        if let Some(w) = app.get_webview_window(label) {
            tuck(&w);
            if let Ok(u) = Url::parse("about:blank") {
                let _ = w.navigate(u);
            }
        }
    }
    *ACT_ITEM.lock().unwrap_or_else(|e| e.into_inner()) = String::new();
}

/// Scroll the page ("user": the profile page) so TikTok loads the next videos.
pub fn more(app: &AppHandle, page: Option<&str>) {
    if let Some(w) = app.get_webview_window(label_of(page)) {
        let _ = w.eval("window.__wptt && window.__wptt.more()");
    }
}

/// Bring a TikTok page on screen so you can answer TikTok's check yourself ("video": the page of the
/// video you act on; "user": the profile page; otherwise the feed page); `false` puts it away again.
/// It is a normal window you can close, it closes itself once the check is gone, and after 3 minutes.
pub fn show(app: &AppHandle, on: bool, page: &str) {
    let label = match page { "video" => ACT, "user" => USER, _ => LABEL };
    let Some(w) = app.get_webview_window(label) else { return };
    if !on {
        away(&w);
        return;
    }
    for other in [LABEL, ACT, USER] {
        if other != label {
            if let Some(o) = app.get_webview_window(other) {
                tuck(&o);
            }
        }
    }
    QUIET.store(false, Ordering::Relaxed);
    let _ = w.eval("window.name = 'wp-check'; location.reload()");
    present(&w);
    let gen = SHOWN.fetch_add(1, Ordering::SeqCst) + 1;
    let app2 = app.clone();
    tauri::async_runtime::spawn(async move {
        let start = std::time::Instant::now();
        let mut clear = 0;
        let mut big = false;
        loop {
            tokio::time::sleep(Duration::from_millis(1500)).await;
            if SHOWN.load(Ordering::SeqCst) != gen {
                return; // put away by someone else (✕, Done, another page)
            }
            let Some(w) = app2.get_webview_window(label) else { return };
            if start.elapsed() > Duration::from_secs(180) {
                crate::guard::log(&app2, "tiktok: the check window was put away after 3 minutes");
                away(&w);
                return;
            }
            if start.elapsed() < Duration::from_secs(6) {
                continue; // the page is still reloading
            }
            if !big && run(&app2, label, "!!(window.__wptt && window.__wptt.fullView())").await.as_deref() == Some("true") {
                // no puzzle appeared: show the whole page, big enough to read and use
                big = true;
                let _ = w.set_size(tauri::LogicalSize::new(1000.0, 760.0));
                let _ = w.center();
            }
            let wants = run(&app2, label, "!!(window.__wptt && window.__wptt.check())").await;
            clear = if wants.as_deref() == Some("false") { clear + 1 } else { 0 };
            if clear >= 2 {
                away(&w);
                return;
            }
        }
    });
}

fn https(v: &Value, k: &str) -> String {
    let s = v.get(k).and_then(|x| x.as_str()).unwrap_or("");
    if s.starts_with("https://") { s.to_string() } else { String::new() }
}

fn text(v: &Value, k: &str, max: usize) -> String {
    v.get(k).and_then(|x| x.as_str()).unwrap_or("").chars().take(max).collect()
}

fn num(v: &Value, k: &str) -> f64 {
    v.get(k).and_then(|x| x.as_f64()).filter(|x| x.is_finite() && *x >= 0.0).unwrap_or(0.0)
}

fn parse(res: &str) -> Take {
    let Ok(v) = serde_json::from_str::<Value>(res) else { return Take::default() };
    if !v.is_object() {
        return Take::default();
    }
    let clips = v
        .get("clips")
        .and_then(|c| c.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|c| {
                    let id = c.get("id")?.as_str()?;
                    if id.len() < 8 || id.len() > 25 || !id.bytes().all(|b| b.is_ascii_digit()) {
                        return None;
                    }
                    Some(Clip {
                        id: id.to_string(),
                        desc: text(c, "desc", 400),
                        cover: https(c, "cover"),
                        duration: num(c, "duration"),
                        width: num(c, "width"),
                        height: num(c, "height"),
                        author: text(c, "author", 64),
                        nick: text(c, "nick", 80),
                        avatar: https(c, "avatar"),
                        music: text(c, "music", 120),
                        likes: num(c, "likes"),
                        comments: num(c, "comments"),
                        shares: num(c, "shares"),
                        plays: num(c, "plays"),
                        saves: num(c, "saves"),
                        liked: c.get("liked").and_then(|x| x.as_bool()).unwrap_or(false),
                        saved: c.get("saved").and_then(|x| x.as_bool()).unwrap_or(false),
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    let user = v.get("user").filter(|u| u.is_object()).and_then(|u| {
        let name = user_name(u.get("name")?.as_str()?)?.to_string();
        Some(Profile {
            name,
            nick: text(u, "nick", 80),
            avatar: https(u, "avatar"),
            bio: text(u, "bio", 400),
            verified: u.get("verified").and_then(|x| x.as_bool()).unwrap_or(false),
            private: u.get("private").and_then(|x| x.as_bool()).unwrap_or(false),
            following: num(u, "following"),
            followers: num(u, "followers"),
            likes: num(u, "likes"),
            videos: num(u, "videos"),
        })
    });
    Take {
        clips,
        user,
        more: v.get("more").and_then(|x| x.as_bool()).unwrap_or(true),
        captcha: v.get("captcha").and_then(|x| x.as_bool()).unwrap_or(false),
        ready: v.get("ready").and_then(|x| x.as_bool()).unwrap_or(false),
    }
}

/// Run a script in one of the TikTok pages and get its result (JSON), or None.
#[cfg(target_os = "linux")]
pub(crate) async fn run(app: &AppHandle, label: &str, js: &str) -> Option<String> {
    use javascriptcore::ValueExt;
    use webkit2gtk::WebViewExt;
    let w = app.get_webview_window(label)?;
    let (tx, rx) = tokio::sync::oneshot::channel::<String>();
    let tx = Arc::new(Mutex::new(Some(tx)));
    let js = js.to_string();
    w.with_webview(move |wv| {
        let tx2 = tx.clone();
        wv.inner().evaluate_javascript(&js, None, None, None::<&gio::Cancellable>, move |r| {
            // the result as JSON, like WebView2's ExecuteScript ("null" for undefined)
            let json = r.ok().and_then(|v| v.to_json(0)).map(|s| s.to_string()).unwrap_or_else(|| "null".into());
            if let Some(t) = tx2.lock().ok().and_then(|mut g| g.take()) {
                let _ = t.send(json);
            }
        });
    })
    .ok()?;
    match tokio::time::timeout(Duration::from_secs(4), rx).await {
        Ok(Ok(res)) => Some(res),
        _ => None,
    }
}

/// Run a script in one of the TikTok pages and get its result (JSON), or None. Every script here is
/// an expression: WebKit returns its JSON text as a string.
#[cfg(target_os = "macos")]
pub(crate) async fn run(app: &AppHandle, label: &str, js: &str) -> Option<String> {
    use objc2::runtime::AnyObject;
    use objc2_foundation::{NSError, NSString};
    use objc2_web_kit::WKWebView;
    let w = app.get_webview_window(label)?;
    let (tx, rx) = tokio::sync::oneshot::channel::<String>();
    let tx = Arc::new(Mutex::new(Some(tx)));
    let js = format!("(() => {{ const r = ({js}); return r === undefined ? 'null' : JSON.stringify(r) }})()");
    w.with_webview(move |wv| unsafe {
        let view: &WKWebView = &*(wv.inner() as *const WKWebView);
        let tx2 = tx.clone();
        let done = block2::RcBlock::new(move |res: *mut AnyObject, _err: *mut NSError| {
            let text = if res.is_null() {
                "null".to_string()
            } else {
                (*res).downcast_ref::<NSString>().map(|s| s.to_string()).unwrap_or_else(|| "null".into())
            };
            if let Some(t) = tx2.lock().ok().and_then(|mut g| g.take()) {
                let _ = t.send(text);
            }
        });
        view.evaluateJavaScript_completionHandler(&NSString::from_str(&js), Some(&done));
    })
    .ok()?;
    match tokio::time::timeout(Duration::from_secs(4), rx).await {
        Ok(Ok(res)) => Some(res),
        _ => None,
    }
}

#[cfg(windows)]
pub(crate) async fn run(app: &AppHandle, label: &str, js: &str) -> Option<String> {
    let w = app.get_webview_window(label)?;
    let (tx, rx) = tokio::sync::oneshot::channel::<String>();
    let tx = Arc::new(Mutex::new(Some(tx)));
    let js = windows_core::HSTRING::from(js);
    w.with_webview(move |wv| unsafe {
        let Ok(core) = wv.controller().CoreWebView2() else { return };
        let tx2 = tx.clone();
        let handler = ExecuteScriptCompletedHandler::create(Box::new(move |_err, res| {
            if let Some(t) = tx2.lock().ok().and_then(|mut g| g.take()) {
                let _ = t.send(res);
            }
            Ok(())
        }));
        let _ = core.ExecuteScript(&js, &handler);
    })
    .ok()?;
    match tokio::time::timeout(Duration::from_secs(4), rx).await {
        Ok(Ok(res)) => Some(res),
        _ => None,
    }
}

/// The videos the page ("user": the profile page) collected since the last call.
pub async fn take(app: &AppHandle, page: Option<&str>) -> Result<Take, String> {
    Ok(run(app, label_of(page), "window.__wptt ? window.__wptt.take() : null").await.map(|r| parse(&r)).unwrap_or_default())
}

static ACT_ITEM: Mutex<String> = Mutex::new(String::new());

/// Open the video's own page in the second off-screen window and wait for its buttons.
async fn item(app: &AppHandle, author: &str, id: &str) -> Result<(), String> {
    if id.is_empty() || !id.bytes().all(|b| b.is_ascii_digit()) || author.chars().any(|c| !(c.is_alphanumeric() || c == '.' || c == '_')) {
        return Err("Not a TikTok video".into());
    }
    let url = format!("https://www.tiktok.com/@{author}/video/{id}");
    let same = *ACT_ITEM.lock().unwrap_or_else(|e| e.into_inner()) == id;
    if !same {
        let u = Url::parse(&url).map_err(|e| e.to_string())?;
        if let Some(w) = app.get_webview_window(ACT) {
            w.navigate(u).map_err(|e| e.to_string())?;
        } else {
            let w = WebviewWindowBuilder::new(app, ACT, WebviewUrl::External(u))
                .title("Wallplayer · TikTok video")
                .inner_size(1280.0, 900.0)
                .position(OFF, OFF)
                .decorations(false)
                .skip_taskbar(true)
                .focused(false)
                .user_agent(crate::accounts::ua())
                .additional_browser_args(crate::accounts::BROWSER_ARGS)
                .initialization_script(HOOK)
                .on_new_window(|_, _| NewWindowResponse::Deny)
                .on_navigation(tiktok_host)
                .build()
                .map_err(|e| e.to_string())?;
            tuck(&w);
            quiet(&w);
            let w2 = w.clone();
            w.on_window_event(move |e| {
                if let WindowEvent::CloseRequested { api, .. } = e {
                    api.prevent_close();
                    away(&w2);
                }
            });
            crate::guard::watch(&w, false);
        }
        *ACT_ITEM.lock().unwrap_or_else(|e| e.into_inner()) = id.to_string();
        tokio::time::sleep(Duration::from_millis(1200)).await;
    }
    let js = format!("!!(window.__wptt && window.__wptt.has('{id}'))");
    for _ in 0..40 {
        if run(app, ACT, &js).await.as_deref() == Some("true") {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(400)).await;
    }
    *ACT_ITEM.lock().unwrap_or_else(|e| e.into_inner()) = String::new();
    let url = run(app, ACT, "location.href").await.unwrap_or_default();
    crate::guard::log(app, &format!("tiktok: the video page has no buttons ({id}, now at {url})"));
    Err("TikTok did not open that video".into())
}

/// Like or save a video (kind "like" / "save") with your TikTok account: presses that button on the
/// video's own TikTok page. Each call flips it (liked ↔ not liked). Ok(true) when TikTok took it.
pub async fn act(app: &AppHandle, author: &str, id: &str, kind: &str) -> Result<bool, String> {
    item(app, author, id).await?;
    let k = if kind == "save" { "save" } else { "like" };
    if run(app, ACT, "!!(window.__wptt && window.__wptt.check())").await.as_deref() == Some("true") {
        crate::guard::log(app, "tiktok: the video page wants a check");
        return Err("check".into());
    }
    if run(app, ACT, &format!("window.__wptt.act('{k}', '{id}')")).await.as_deref() != Some("true") {
        crate::guard::log(app, &format!("tiktok: no {k} button for {id}"));
        return Err("TikTok's button is not there".into());
    }
    for _ in 0..25 {
        tokio::time::sleep(Duration::from_millis(300)).await;
        let Some(r) = run(app, ACT, "window.__wptt.acted()").await else { continue };
        let v: Value = serde_json::from_str(&r).unwrap_or(Value::Null);
        if v.get("done").and_then(|x| x.as_bool()) == Some(true) {
            let ok = v.get("ok").and_then(|x| x.as_bool()).unwrap_or(false);
            crate::guard::log(app, &format!("tiktok: {k} {id}: TikTok answered {}", if ok { "ok" } else { "no" }));
            return Ok(ok);
        }
        if v.get("changed").and_then(|x| x.as_bool()) == Some(true) {
            // the button changed; give TikTok's answer a moment, else trust the button
            tokio::time::sleep(Duration::from_millis(900)).await;
            if let Some(r2) = run(app, ACT, "window.__wptt.acted()").await {
                let v2: Value = serde_json::from_str(&r2).unwrap_or(Value::Null);
                if v2.get("done").and_then(|x| x.as_bool()) == Some(true) {
                    return Ok(v2.get("ok").and_then(|x| x.as_bool()).unwrap_or(false));
                }
            }
            crate::guard::log(app, &format!("tiktok: {k} {id}: the button changed"));
            return Ok(true);
        }
    }
    if run(app, ACT, "!!(window.__wptt && window.__wptt.check())").await.as_deref() == Some("true") {
        crate::guard::log(app, "tiktok: the video page wants a check");
        return Err("check".into());
    }
    crate::guard::log(app, &format!("tiktok: {k} {id}: no answer from TikTok"));
    Ok(false)
}

/// The first comments under a video (opens its comment panel on the video's TikTok page).
pub async fn comments(app: &AppHandle, author: &str, id: &str) -> Result<Vec<Comment>, String> {
    item(app, author, id).await?;
    if run(app, ACT, &format!("window.__wptt.openComments('{id}')")).await.as_deref() != Some("true") {
        crate::guard::log(app, &format!("tiktok: no comment button for {id}"));
    }
    let js = format!("window.__wptt.comments('{id}')");
    for _ in 0..24 {
        tokio::time::sleep(Duration::from_millis(400)).await;
        let Some(r) = run(app, ACT, &js).await else { continue };
        let list: Vec<Value> = serde_json::from_str(&r).unwrap_or_default();
        if !list.is_empty() {
            let mut seen = std::collections::HashSet::new();
            return Ok(list
                .iter()
                .filter(|c| seen.insert(text(c, "id", 40)))
                .take(40)
                .map(|c| Comment {
                    id: text(c, "id", 40),
                    text: text(c, "text", 600),
                    likes: num(c, "likes"),
                    replies: num(c, "replies"),
                    time: num(c, "time"),
                    nick: text(c, "nick", 80),
                    user: text(c, "user", 64),
                    avatar: https(c, "avatar"),
                })
                .collect());
        }
    }
    if run(app, ACT, "!!(window.__wptt && window.__wptt.check())").await.as_deref() == Some("true") {
        crate::guard::log(app, "tiktok: the video page wants a check");
        return Err("check".into());
    }
    crate::guard::log(app, &format!("tiktok: no comments came for {id}"));
    Ok(Vec::new())
}
