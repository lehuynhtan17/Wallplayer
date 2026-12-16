//! Remembers answers from the web, so the same question is not asked twice.
//!
//! - On disk (kept up to 30 days): lyrics, word timings, translations, YouTube captions,
//!   music-video lookups. A song played again costs no request at all.
//! - In memory (15 minutes): search results, so typing the same search again is instant.
//!
//! "Nothing found" is remembered too, but only for 2 days and only when no request failed
//! on the way (a failure is not an answer).
//! Same code on Windows, Linux and macOS; the folder is the app's cache folder
//! (`%LOCALAPPDATA%\com.tan.wallplayer\web-cache`, `~/.cache/…`, `~/Library/Caches/…`).

use std::collections::HashMap;
use std::future::Future;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::de::DeserializeOwned;
use serde::Serialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

pub const DAY: Duration = Duration::from_secs(24 * 3600);
/// How long a found answer is kept on disk.
pub const KEEP: Duration = Duration::from_secs(30 * 24 * 3600);
/// How long "nothing found" is kept.
pub const KEEP_EMPTY: Duration = Duration::from_secs(2 * 24 * 3600);
/// How long a search result is kept in memory.
pub const RECENT: Duration = Duration::from_secs(15 * 60);

const MAX_FILES: usize = 4000;
const MAX_RECENT: usize = 300;

static DIR: Mutex<Option<PathBuf>> = Mutex::new(None);
static MEM: Mutex<Option<HashMap<String, (Instant, Value)>>> = Mutex::new(None);

/// Called once at start with the app's cache folder. Old files are cleared in the background.
pub fn init(dir: Option<PathBuf>) {
    let Some(dir) = dir.map(|d| d.join("web-cache")) else { return };
    if std::fs::create_dir_all(&dir).is_err() {
        return;
    }
    *DIR.lock().unwrap_or_else(|e| e.into_inner()) = Some(dir.clone());
    std::thread::spawn(move || prune(&dir));
}

fn now_secs() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

fn file(key: &str) -> Option<PathBuf> {
    let dir = DIR.lock().unwrap_or_else(|e| e.into_inner()).clone()?;
    let h = Sha256::digest(key.as_bytes());
    let name: String = h.iter().take(16).map(|b| format!("{b:02x}")).collect();
    Some(dir.join(format!("{name}.json")))
}

/// (age, value) of a saved answer.
fn read(key: &str) -> Option<(Duration, Value)> {
    let raw = std::fs::read(file(key)?).ok()?;
    let v: Value = serde_json::from_slice(&raw).ok()?;
    // the key is stored too: a different question with the same short hash is not an answer
    if v.get("k")?.as_str()? != key {
        return None;
    }
    let at = v.get("t")?.as_u64()?;
    Some((Duration::from_secs(now_secs().saturating_sub(at)), v.get("v")?.clone()))
}

fn write(key: &str, value: &Value) {
    let Some(path) = file(key) else { return };
    let body = json!({"k": key, "t": now_secs(), "v": value});
    let tmp = path.with_extension("tmp");
    if std::fs::write(&tmp, body.to_string()).is_ok() {
        let _ = std::fs::rename(&tmp, &path);
    }
}

/// Drop answers older than `KEEP`, then the oldest ones above `MAX_FILES`.
fn prune(dir: &PathBuf) {
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    let mut files: Vec<(SystemTime, PathBuf)> = Vec::new();
    for e in rd.flatten() {
        let p = e.path();
        let Ok(m) = e.metadata().and_then(|m| m.modified()) else { continue };
        if m.elapsed().map(|a| a > KEEP).unwrap_or(false) || p.extension().map(|x| x == "tmp").unwrap_or(false) {
            let _ = std::fs::remove_file(&p);
        } else {
            files.push((m, p));
        }
    }
    if files.len() > MAX_FILES {
        files.sort_by_key(|f| f.0);
        let extra = files.len() - MAX_FILES * 3 / 4;
        for (_, p) in files.into_iter().take(extra) {
            let _ = std::fs::remove_file(p);
        }
    }
}

/// The answer to `key`: from disk when known, else from `ask` (and saved for next time).
/// `empty` says whether an answer means "nothing found" (kept `KEEP_EMPTY` only, and only
/// when no request failed while asking).
pub async fn remember<T, F>(key: &str, keep: Duration, empty: impl Fn(&T) -> bool, ask: F) -> Result<T, String>
where
    T: Serialize + DeserializeOwned,
    F: Future<Output = Result<T, String>>,
{
    if let Some((age, v)) = read(key) {
        if let Ok(t) = serde_json::from_value::<T>(v) {
            let limit = if empty(&t) { KEEP_EMPTY.min(keep) } else { keep };
            if age < limit {
                return Ok(t);
            }
        }
    }
    let fails = crate::net::failures();
    let r = ask.await;
    if let Ok(t) = &r {
        if !empty(t) || crate::net::failures() == fails {
            if let Ok(v) = serde_json::to_value(t) {
                write(key, &v);
            }
        }
    }
    r
}

/// A saved answer to `key` not older than `keep`, without asking anything.
pub fn peek<T: DeserializeOwned>(key: &str, keep: Duration) -> Option<T> {
    let (age, v) = read(key)?;
    (age < keep).then(|| serde_json::from_value(v).ok()).flatten()
}

/// Saves an answer for `peek`.
pub fn save<T: Serialize>(key: &str, value: &T) {
    if let Ok(v) = serde_json::to_value(value) {
        write(key, &v);
    }
}

/// A search answered in the last `RECENT`.
pub fn recent<T: DeserializeOwned>(key: &str) -> Option<T> {
    let mut g = MEM.lock().unwrap_or_else(|e| e.into_inner());
    let m = g.get_or_insert_with(HashMap::new);
    match m.get(key) {
        Some((at, v)) if at.elapsed() < RECENT => serde_json::from_value(v.clone()).ok(),
        Some(_) => {
            m.remove(key);
            None
        }
        None => None,
    }
}

pub fn keep_recent<T: Serialize>(key: &str, value: &T) {
    let Ok(v) = serde_json::to_value(value) else { return };
    let mut g = MEM.lock().unwrap_or_else(|e| e.into_inner());
    let m = g.get_or_insert_with(HashMap::new);
    if m.len() >= MAX_RECENT {
        m.retain(|_, (at, _)| at.elapsed() < RECENT);
        if m.len() >= MAX_RECENT {
            if let Some(oldest) = m.iter().min_by_key(|(_, (at, _))| *at).map(|(k, _)| k.clone()) {
                m.remove(&oldest);
            }
        }
    }
    m.insert(key.to_string(), (Instant::now(), v));
}

/// Same text typed differently ("Hello ", "hello") → same key.
pub fn norm_key(parts: &[&str]) -> String {
    parts.iter().map(|p| p.trim().to_lowercase()).collect::<Vec<_>>().join("|")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remembers_answers_not_failures() {
        let dir = std::env::temp_dir().join(format!("wp-cache-test-{}", std::process::id()));
        init(Some(dir.clone()));
        let rt = tokio::runtime::Builder::new_current_thread().build().unwrap();
        rt.block_on(async {
            // an answer is kept: the second call does not ask
            let a: Result<Option<String>, String> = remember("k1", KEEP, |v: &Option<String>| v.is_none(), async { Ok(Some("la la".into())) }).await;
            assert_eq!(a.unwrap().as_deref(), Some("la la"));
            let b: Result<Option<String>, String> = remember("k1", KEEP, |v: &Option<String>| v.is_none(), async { panic!("asked twice") }).await;
            assert_eq!(b.unwrap().as_deref(), Some("la la"));
            // an error is not kept
            let c: Result<Option<String>, String> = remember("k2", KEEP, |v: &Option<String>| v.is_none(), async { Err("offline".into()) }).await;
            assert!(c.is_err());
            let d: Result<Option<String>, String> = remember("k2", KEEP, |v: &Option<String>| v.is_none(), async { Ok(Some("found".into())) }).await;
            assert_eq!(d.unwrap().as_deref(), Some("found"));
            // "nothing found" is kept when no request failed…
            let e: Result<Option<String>, String> = remember("k3", KEEP, |v: &Option<String>| v.is_none(), async { Ok(None) }).await;
            assert!(e.unwrap().is_none());
            let f: Result<Option<String>, String> = remember("k3", KEEP, |v: &Option<String>| v.is_none(), async { panic!("asked twice") }).await;
            assert!(f.unwrap().is_none());
        });
        // memory cache
        keep_recent("s|abc", &vec![1, 2, 3]);
        assert_eq!(recent::<Vec<i32>>("s|abc"), Some(vec![1, 2, 3]));
        assert_eq!(norm_key(&["Search", " Sơn Tùng "]), "search|sơn tùng");
        let _ = std::fs::remove_dir_all(dir);
    }
}
