use std::cell::RefCell;
use std::collections::HashMap;
use std::panic::AssertUnwindSafe;
use std::sync::OnceLock;

use futures_util::future::try_join_all;
use js_sys::{Function, Object, Promise, Reflect, Uint8Array};
use serde::Deserialize;
use wasm_bindgen::prelude::*;
use wasm_bindgen_futures::JsFuture;

use crate::paged::read_pages;

const SYSROOT_JSON: &str = include_str!("generated/sysroot.json");

#[derive(Debug, Deserialize)]
pub struct SysrootManifest {
    /// The library directory, relative to the sysroot.
    pub dir: String,
    pub rlibs: Vec<String>,
    /// `.rmeta` files, with their uncompressed sizes.
    pub rmeta: HashMap<String, usize>,
    /// Where each `.rmeta` file's compressed pages start in its `.z` file, and the last one ends.
    pub offsets: HashMap<String, Vec<u32>>,
}

pub fn manifest() -> &'static SysrootManifest {
    static MANIFEST: OnceLock<SysrootManifest> = OnceLock::new();
    MANIFEST.get_or_init(|| {
        serde_json::from_str(SYSROOT_JSON).expect("invalid workers/compiler/src/generated/sysroot.json")
    })
}

thread_local! {
    /// Compressed `.rmeta.z` files cached for the lifetime of the isolate, kept on the JS heap
    /// (~27 MiB total) so Rust's Wasm linear memory stays tiny.
    static RMETA_FILES: RefCell<HashMap<String, Uint8Array>> = RefCell::new(HashMap::new());
    /// std's `.rlib` object files read once from `/bundle` via `node:fs`.
    static RLIB_FILES: RefCell<HashMap<String, Uint8Array>> = RefCell::new(HashMap::new());
}

/// Fetches every `.rmeta.z` file from this Worker's static assets binding (`ASSETS`) once per isolate.
/// Must run BEFORE `rustc.callMain`: suspending rustc (JSPI) across real I/O holds onto memory in
/// workerd until the compile ends.
pub async fn prefetch_sysroot(assets: &JsValue) -> Result<(), JsValue> {
    let m = manifest();
    let missing: Vec<String> = RMETA_FILES.with(|cache| {
        let map = cache.borrow();
        m.rmeta
            .keys()
            .filter(|name| !map.contains_key(*name))
            .cloned()
            .collect()
    });
    if missing.is_empty() {
        return Ok(());
    }

    let fetch_fn: Function = Reflect::get(assets, &JsValue::from_str("fetch"))?.dyn_into()?;
    let fetches = missing.into_iter().map(|name| {
        let assets = assets.clone();
        let fetch_fn = fetch_fn.clone();
        async move {
            let url = format!("http://assets/sysroot/{name}.z");
            let promise: Promise = fetch_fn
                .call1(&assets, &JsValue::from_str(&url))?
                .dyn_into()?;
            let res: web_sys::Response = JsFuture::from(promise).await?.dyn_into()?;
            if !res.ok() {
                return Err(JsValue::from_str(&format!(
                    "std's metadata, {name}: {}",
                    res.status()
                )));
            }
            let buf = JsFuture::from(res.array_buffer()?).await?;
            Ok::<_, JsValue>((name, Uint8Array::new(&buf)))
        }
    });

    let results = try_join_all(fetches).await?;
    RMETA_FILES.with(|cache| {
        let mut map = cache.borrow_mut();
        for (name, bytes) in results {
            map.insert(name, bytes);
        }
    });
    Ok(())
}

fn read_cached_rlib(bundle_dir: &str, name: &str, read_file_sync: &Function) -> Result<Uint8Array, JsValue> {
    if let Some(bytes) = RLIB_FILES.with(|c| c.borrow().get(name).cloned()) {
        return Ok(bytes);
    }
    let m = manifest();
    let path = format!("{bundle_dir}/sysroot/{}/{name}", m.dir);
    let bytes: Uint8Array = read_file_sync
        .call1(&JsValue::NULL, &JsValue::from_str(&path))?
        .dyn_into()?;
    RLIB_FILES.with(|c| {
        c.borrow_mut().insert(name.to_string(), bytes.clone());
    });
    Ok(bytes)
}

/// Creates the sysroot at `root` in rustc's Emscripten filesystem.
pub fn mount_sysroot(
    fs: &JsValue,
    root: &str,
    bundle_dir: &str,
    read_file_sync: &Function,
    mount_remote_fn: &Function,
    closures: &mut Vec<Closure<dyn FnMut(u32, u32) -> Promise>>,
) -> Result<(), JsValue> {
    let m = manifest();
    let dir = format!("{root}/{}", m.dir);

    let mkdir_tree: Function = Reflect::get(fs, &JsValue::from_str("mkdirTree"))?.dyn_into()?;
    let write_file: Function = Reflect::get(fs, &JsValue::from_str("writeFile"))?.dyn_into()?;
    mkdir_tree.call1(fs, &JsValue::from_str(&dir))?;

    let can_own = Object::new();
    Reflect::set(&can_own, &JsValue::from_str("canOwn"), &JsValue::TRUE)?;

    // Owned, not copied: nothing writes to them.
    for name in &m.rlibs {
        let bytes = read_cached_rlib(bundle_dir, name, read_file_sync)?;
        write_file.call3(
            fs,
            &JsValue::from_str(&format!("{dir}/{name}")),
            &bytes,
            &can_own,
        )?;
    }

    for (name, &size) in &m.rmeta {
        let data = RMETA_FILES.with(|c| c.borrow().get(name).cloned()).ok_or_else(|| {
            JsValue::from_str(&format!("sysroot metadata not prefetched: {name}"))
        })?;
        let offsets = m
            .offsets
            .get(name)
            .ok_or_else(|| JsValue::from_str(&format!("missing offsets for {name}")))?;
        let data_ref = AssertUnwindSafe(data);
        let read_cb =
            Closure::<dyn FnMut(u32, u32) -> Promise>::new(move |position: u32, length: u32| {
                let bytes = read_pages(
                    size,
                    |p| data_ref.subarray(offsets[p], offsets[p + 1]).to_vec(),
                    position as usize,
                    length as usize,
                );
                let arr = Uint8Array::from(bytes.as_slice());
                Promise::resolve(&JsValue::from(arr))
            });
        mount_remote_fn.call4(
            &JsValue::NULL,
            fs,
            &JsValue::from_str(&format!("{dir}/{name}")),
            &JsValue::from_f64(size as f64),
            read_cb.as_ref(),
        )?;
        closures.push(read_cb);
    }

    Ok(())
}
