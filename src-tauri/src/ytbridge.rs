//! YouTube requests sent by Wallplayer's own web engine.
//!
//! Two hidden, almost empty pages (`music.youtube.com/robots.txt`, `www.youtube.com/robots.txt`)
//! live in Wallplayer's web view, the same engine and cookie store as its YouTube players and
//! sign-in window. Every YouTube request (search, playlists, transcript, page config…) is sent from
//! there with `fetch()`, so YouTube gets exactly what it gets from YouTube Music in a browser:
//! the engine's own connection (HTTP/2, TLS), the user's own cookies, no YouTube script running.
//!
//! Rust hands the request over with `eval` and collects the answer by asking the page again until
//! it has arrived (no IPC is opened to youtube.com). Same code on Windows, Linux and macOS.
//! When a page cannot be opened, `call` says so (`Down`) and net.rs asks YouTube directly.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tauri::webview::PageLoadEvent;
use tauri::{AppHandle, Manager, Url, WebviewUrl, WebviewWindow, WebviewWindowBuilder};

static APP: OnceLock<AppHandle> = OnceLock::new();
static NEXT: AtomicU64 = AtomicU64::new(1);
static READY: [AtomicBool; 2] = [AtomicBool::new(false), AtomicBool::new(false)];
/// After a page could not be opened, try again only after this.
static DOWN_UNTIL: Mutex<[Option<Instant>; 2]> = Mutex::new([None, None]);

/// Called once from `setup`.
pub fn init(app: &AppHandle) {
    let _ = APP.set(app.clone());
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Site {
    Music,
    Www,
}

impl Site {
    fn i(self) -> usize {
        match self {
            Site::Music => 0,
            Site::Www => 1,
        }
    }
    fn label(self) -> &'static str {
        match self {
            Site::Music => "ytbridge-music",
            Site::Www => "ytbridge-www",
        }
    }
    pub fn host(self) -> &'static str {
        match self {
            Site::Music => "music.youtube.com",
            Site::Www => "www.youtube.com",
        }
    }
    pub fn origin(self) -> &'static str {
        match self {
            Site::Music => "https://music.youtube.com",
            Site::Www => "https://www.youtube.com",
        }
    }
}

/// One request, as `fetch()` gets it. Cookies are the browser's own (never set here).
#[derive(Serialize)]
pub struct Req<'a> {
    pub method: &'a str,
    pub url: &'a str,
    pub headers: Vec<(&'a str, String)>,
    pub body: Option<String>,
}

/// The answer. `redirected`: YouTube sent the request elsewhere (its "unusual traffic" page).
#[derive(Deserialize, Default, Debug)]
pub struct Resp {
    #[serde(default)]
    pub status: u16,
    #[serde(default)]
    pub text: String,
    #[serde(default)]
    pub redirected: bool,
    #[serde(default)]
    pub retry: Option<String>,
    #[serde(default)]
    pub error: Option<String>,
}

/// The page could not be used (not opened, not loaded, reloaded): ask YouTube another way.
#[derive(Debug)]
pub struct Down(pub String);

/// Kept in the page; defined again (no-op) with every request, so a reloaded page still works.
const HELPER: &str = r#"window.__wpb||(window.__wpb=(()=>{const done=new Map();return{
start(id,r){const now=Date.now();for(const[k,v]of done)if(now-v.t>120000)done.delete(k);
(async()=>{let out;try{const h=new Headers();for(const[k,v]of r.headers)h.set(k,v);
const res=await fetch(r.url,{method:r.method,headers:h,body:r.body==null?undefined:r.body,credentials:'include',cache:'no-store',redirect:'manual',referrer:location.origin+'/'});
if(res.type==='opaqueredirect'||(res.status>=300&&res.status<400))out={status:res.status||302,redirected:true,text:''};
else out={status:res.status,retry:res.headers.get('retry-after'),text:await res.text()};
}catch(e){out={error:String((e&&e.message)||e)}}
done.set(id,{t:Date.now(),v:JSON.stringify(out)})})();return 1},
take(id){const v=done.get(id);if(!v)return null;done.delete(id);return v.v}}})());"#;

fn opening(site: Site) -> &'static tokio::sync::Mutex<()> {
    static M: OnceLock<[tokio::sync::Mutex<()>; 2]> = OnceLock::new();
    &M.get_or_init(|| [tokio::sync::Mutex::new(()), tokio::sync::Mutex::new(())])[site.i()]
}

fn build(app: &AppHandle, site: Site) -> Result<WebviewWindow, String> {
    let url = Url::parse(&format!("{}/robots.txt", site.origin())).map_err(|e| e.to_string())?;
    let host = site.host();
    let i = site.i();
    eprintln!("[bridge] opening {host}");
    WebviewWindowBuilder::new(app, site.label(), WebviewUrl::External(url))
        .title("Wallplayer")
        .inner_size(320.0, 240.0)
        .visible(false)
        .focused(false)
        .skip_taskbar(true)
        .user_agent(crate::accounts::ua())
        .additional_browser_args(crate::accounts::BROWSER_ARGS)
        // it never leaves its own page
        .on_navigation(move |u| u.host_str() == Some(host))
        .on_page_load(move |_w, p| match p.event() {
            PageLoadEvent::Started => READY[i].store(false, Ordering::SeqCst),
            PageLoadEvent::Finished => {
                let ok = p.url().host_str() == Some(host);
                READY[i].store(ok, Ordering::SeqCst);
                if ok {
                    eprintln!("[bridge] {host} ready");
                }
            }
        })
        .build()
        .map_err(|e| e.to_string())
}

/// The bridge page of `site`, opened (once) and loaded.
async fn ensure(site: Site) -> Result<WebviewWindow, Down> {
    let app = APP.get().ok_or_else(|| Down("not started".into()))?;
    let _one_at_a_time = opening(site).lock().await;
    if let Some(until) = DOWN_UNTIL.lock().unwrap_or_else(|e| e.into_inner())[site.i()] {
        if Instant::now() < until {
            return Err(Down("could not be opened lately".into()));
        }
    }
    let w = match app.get_webview_window(site.label()) {
        Some(w) => w,
        // never closed afterwards: tearing a web view down can take the shared engine with it
        None => build(app, site).map_err(Down)?,
    };
    let deadline = Instant::now() + Duration::from_secs(20);
    while !READY[site.i()].load(Ordering::SeqCst) {
        if Instant::now() > deadline {
            DOWN_UNTIL.lock().unwrap_or_else(|e| e.into_inner())[site.i()] = Some(Instant::now() + Duration::from_secs(300));
            eprintln!("[bridge] {} did not load", site.host());
            return Err(Down("page did not load".into()));
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    if WIPE[site.i()].swap(false, Ordering::SeqCst) && w.eval(WIPE_JS).is_ok() {
        eprintln!("[bridge] {} storage cleared", site.host());
    }
    Ok(w)
}

/// Runs `js` in the page and returns its result, JSON-encoded by the engine.
async fn eval_get(w: &WebviewWindow, js: String) -> Result<String, String> {
    let (tx, rx) = tokio::sync::oneshot::channel::<String>();
    let tx = Mutex::new(Some(tx));
    w.eval_with_callback(js, move |s| {
        if let Some(t) = tx.lock().unwrap_or_else(|e| e.into_inner()).take() {
            let _ = t.send(s);
        }
    })
    .map_err(|e| e.to_string())?;
    match tokio::time::timeout(Duration::from_secs(5), rx).await {
        Ok(Ok(s)) => Ok(s),
        _ => Err("the page did not answer".into()),
    }
}

/// Opens the YouTube Music page at app start, so the first search does not wait for it.
pub async fn warm() {
    let _ = ensure(Site::Music).await;
}

/// Set by `accounts::fresh_youtube_once`: the next time each page is ready, YouTube's own storage
/// on that site (local storage, databases, caches) is emptied, with its visitor cookies.
static WIPE: [AtomicBool; 2] = [AtomicBool::new(false), AtomicBool::new(false)];
const WIPE_JS: &str = "try{localStorage.clear();sessionStorage.clear()}catch(e){}\
try{indexedDB.databases&&indexedDB.databases().then(l=>l.forEach(d=>d.name&&indexedDB.deleteDatabase(d.name)))}catch(e){}\
try{self.caches&&caches.keys().then(k=>k.forEach(n=>caches.delete(n)))}catch(e){}";

pub fn wipe_storage_next() {
    WIPE[0].store(true, Ordering::SeqCst);
    WIPE[1].store(true, Ordering::SeqCst);
}

/// Sends `req` from `site`'s page and waits for the answer (at most 20 s).
pub async fn call(site: Site, req: &Req<'_>) -> Result<Resp, Down> {
    let w = ensure(site).await?;
    let id = NEXT.fetch_add(1, Ordering::Relaxed);
    let js = format!("{HELPER}\nwindow.__wpb.start({id},{});", serde_json::to_string(req).map_err(|e| Down(e.to_string()))?);
    eval_get(&w, js).await.map_err(Down)?;
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut wait = Duration::from_millis(40);
    loop {
        tokio::time::sleep(wait).await;
        wait = (wait + Duration::from_millis(40)).min(Duration::from_millis(200));
        let raw = eval_get(&w, format!("window.__wpb?window.__wpb.take({id}):'\\u0000gone'")).await.map_err(Down)?;
        match serde_json::from_str::<Value>(&raw) {
            Ok(Value::String(s)) if s == "\u{0}gone" => return Err(Down("the page was reloaded".into())),
            Ok(Value::String(s)) => {
                return serde_json::from_str::<Resp>(&s).map_err(|e| Down(format!("unreadable answer: {e}")));
            }
            _ => {}
        }
        if Instant::now() > deadline {
            return Ok(Resp { error: Some("YouTube took too long to answer".into()), ..Default::default() });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wipe_script_parses_as_one_line() {
        assert!(!WIPE_JS.contains('\n') && WIPE_JS.contains("localStorage.clear()"));
    }

    #[test]
    fn request_shape() {
        let r = Req {
            method: "POST",
            url: "https://music.youtube.com/youtubei/v1/search?prettyPrint=false",
            headers: vec![("Content-Type", "application/json".into())],
            body: Some("{\"query\":\"a\"}".into()),
        };
        let v: Value = serde_json::from_str(&serde_json::to_string(&r).unwrap()).unwrap();
        // the page reads headers as [name, value] pairs
        assert_eq!(v["headers"][0][0], "Content-Type");
        assert_eq!(v["headers"][0][1], "application/json");
        assert_eq!(v["body"], "{\"query\":\"a\"}");
        let a: Resp = serde_json::from_str(r#"{"status":429,"retry":"120","text":""}"#).unwrap();
        assert_eq!((a.status, a.retry.as_deref()), (429, Some("120")));
        let b: Resp = serde_json::from_str(r#"{"error":"Failed to fetch"}"#).unwrap();
        assert!(b.error.is_some() && b.status == 0);
    }
}
