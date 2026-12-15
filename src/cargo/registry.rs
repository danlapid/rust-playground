// crates.io: the sparse index and `.crate` downloads.

use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap};
use std::future::Future;
use std::pin::Pin;
use std::rc::Rc;

use futures_util::future::{FutureExt, LocalBoxFuture, Shared};
use serde::{Deserialize, Serialize};

use crate::hash::sha256;
use crate::rpc::date_now_ms;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IndexDep {
    /// The name the dependent uses (differs from `package` when renamed).
    pub name: String,
    pub req: String,
    #[serde(default)]
    pub features: Vec<String>,
    #[serde(default)]
    pub optional: bool,
    #[serde(default = "default_true")]
    pub default_features: bool,
    #[serde(default)]
    pub target: Option<String>,
    #[serde(default)]
    pub kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub package: Option<String>,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IndexEntry {
    pub name: String,
    pub vers: String,
    #[serde(default)]
    pub deps: Vec<IndexDep>,
    #[serde(default)]
    pub cksum: String,
    #[serde(default)]
    pub features: BTreeMap<String, Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub features2: Option<BTreeMap<String, Vec<String>>>,
    #[serde(default)]
    pub yanked: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub links: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rust_version: Option<String>,
}

pub type BoxFut<'a, T> = Pin<Box<dyn Future<Output = T> + 'a>>;

/// Where index files and `.crate` files are kept between requests (R2 in the Worker).
pub trait BlobCache {
    fn get<'a>(&'a self, key: &'a str) -> BoxFut<'a, Result<Option<Vec<u8>>, String>>;
    fn put<'a>(&'a self, key: &'a str, value: &'a [u8]) -> BoxFut<'a, Result<(), String>>;
}

pub trait Registry {
    fn versions(&self, name: &str) -> BoxFut<'_, Result<Rc<Vec<IndexEntry>>, String>>;
    fn prefetch(&self, name: &str) {
        let _ = name;
    }
    fn download<'a>(&'a self, entry: &'a IndexEntry) -> BoxFut<'a, Result<Vec<u8>, String>>;
}

pub fn index_path(name: &str) -> String {
    let n = name.to_ascii_lowercase();
    match n.len() {
        0..=2 => format!("{}/{n}", n.len()),
        3 => format!("3/{}/{n}", &n[..1]),
        _ => format!("{}/{}/{n}", &n[..2], &n[2..4]),
    }
}

/// Index files are kept this long before being fetched again (10 minutes).
const INDEX_TTL_MS: f64 = 10.0 * 60_000.0;

type SharedEntries = Shared<LocalBoxFuture<'static, Result<Rc<Vec<IndexEntry>>, String>>>;

pub struct CratesIo {
    cache: Option<Rc<dyn BlobCache>>,
    index: RefCell<HashMap<String, SharedEntries>>,
}

impl CratesIo {
    pub fn new(cache: Option<Rc<dyn BlobCache>>) -> Self {
        Self {
            cache,
            index: RefCell::new(HashMap::new()),
        }
    }

    fn get_or_start_index(&self, name: &str) -> SharedEntries {
        if let Some(existing) = self.index.borrow().get(name) {
            return existing.clone();
        }
        let cache = self.cache.clone();
        let name_owned = name.to_string();
        let fut: LocalBoxFuture<'static, Result<Rc<Vec<IndexEntry>>, String>> =
            Box::pin(async move { fetch_index(cache, &name_owned).await.map(Rc::new) });
        let shared = fut.shared();
        self.index
            .borrow_mut()
            .insert(name.to_string(), shared.clone());
        shared
    }
}

impl Registry for CratesIo {
    fn versions(&self, name: &str) -> BoxFut<'_, Result<Rc<Vec<IndexEntry>>, String>> {
        let shared = self.get_or_start_index(name);
        Box::pin(shared)
    }

    fn prefetch(&self, name: &str) {
        let shared = self.get_or_start_index(name);
        #[cfg(target_arch = "wasm32")]
        {
            wasm_bindgen_futures::spawn_local(async move {
                let _ = shared.await;
            });
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            let _ = shared;
        }
    }

    fn download<'a>(&'a self, entry: &'a IndexEntry) -> BoxFut<'a, Result<Vec<u8>, String>> {
        let cache = self.cache.clone();
        Box::pin(async move {
            let key = format!("crates/{}/{}-{}.crate", entry.name, entry.name, entry.vers);
            if let Some(ref c) = cache {
                if let Some(bytes) = c.get(&key).await? {
                    return Ok(bytes);
                }
            }
            let url = format!("https://static.crates.io/{key}");
            let bytes = http_get_bytes(&url)
                .await
                .map_err(|e| format!("crates.io: {e} downloading {} {}", entry.name, entry.vers))?;
            if sha256(&bytes) != entry.cksum {
                return Err(format!(
                    "checksum mismatch for {} {}",
                    entry.name, entry.vers
                ));
            }
            if let Some(ref c) = cache {
                c.put(&key, &bytes).await?;
            }
            Ok(bytes)
        })
    }
}

async fn fetch_index(
    cache: Option<Rc<dyn BlobCache>>,
    name: &str,
) -> Result<Vec<IndexEntry>, String> {
    let path = index_path(name);
    let key = format!("index/{path}");
    let mut text: Option<String> = None;
    if let Some(ref c) = cache {
        if let Some(cached) = c.get(&key).await? {
            if let Some(nl) = cached.iter().position(|&b| b == b'\n') {
                if let Ok(ts_str) = std::str::from_utf8(&cached[..nl]) {
                    if let Ok(fetched_at) = ts_str.parse::<f64>() {
                        if date_now_ms() - fetched_at < INDEX_TTL_MS {
                            text = String::from_utf8(cached[nl + 1..].to_vec()).ok();
                        }
                    }
                }
            }
        }
    }
    let text = match text {
        Some(t) => t,
        None => {
            let url = format!("https://index.crates.io/{path}");
            let (status, body) = http_get_status_text(&url).await?;
            if status == 404 {
                return Err(format!("no crate named `{name}` on crates.io"));
            }
            if !(200..300).contains(&status) {
                return Err(format!("crates.io index: {status} for {name}"));
            }
            if let Some(ref c) = cache {
                let payload = format!("{}\n{body}", date_now_ms() as u64);
                c.put(&key, payload.as_bytes()).await?;
            }
            body
        }
    };

    let mut entries = Vec::new();
    for line in text.lines() {
        if line.trim().is_empty() {
            continue;
        }
        let mut entry: IndexEntry = serde_json::from_str(line)
            .map_err(|e| format!("invalid index entry for {name}: {e}"))?;
        if let Some(f2) = entry.features2.take() {
            for (k, v) in f2 {
                entry.features.insert(k, v);
            }
        }
        entries.push(entry);
    }
    Ok(entries)
}

#[cfg(target_arch = "wasm32")]
async fn http_get_status_text(url: &str) -> Result<(u16, String), String> {
    let parsed = worker::Url::parse(url).map_err(|e| format!("bad url {url}: {e}"))?;
    let mut res = worker::Fetch::Url(parsed)
        .send()
        .await
        .map_err(|e| format!("fetch {url}: {e}"))?;
    let status = res.status_code();
    let text = res.text().await.map_err(|e| format!("read {url}: {e}"))?;
    Ok((status, text))
}

#[cfg(target_arch = "wasm32")]
async fn http_get_bytes(url: &str) -> Result<Vec<u8>, String> {
    let parsed = worker::Url::parse(url).map_err(|e| format!("bad url {url}: {e}"))?;
    let mut res = worker::Fetch::Url(parsed)
        .send()
        .await
        .map_err(|e| format!("fetch {url}: {e}"))?;
    let status = res.status_code();
    if !(200..300).contains(&status) {
        return Err(format!("{status}"));
    }
    res.bytes().await.map_err(|e| format!("read {url}: {e}"))
}

#[cfg(not(target_arch = "wasm32"))]
async fn http_get_status_text(url: &str) -> Result<(u16, String), String> {
    Err(format!("network fetch not supported in native unit test: {url}"))
}

#[cfg(not(target_arch = "wasm32"))]
async fn http_get_bytes(url: &str) -> Result<Vec<u8>, String> {
    Err(format!("network fetch not supported in native unit test: {url}"))
}
