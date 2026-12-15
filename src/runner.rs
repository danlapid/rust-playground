use std::collections::BTreeMap;
use std::future::Future;
use std::panic::AssertUnwindSafe;
use std::pin::Pin;
use std::rc::Rc;

use js_sys::{Array, Function, Object, Promise, Reflect, Uint8Array};
use serde::{Deserialize, Serialize};
use wasm_bindgen::prelude::*;

use crate::hash::sha256;
use crate::rpc::{from_js_value, js_bytes_map, js_err_string, rpc_call, to_js_value};

/// The emscripten runtime programs run with (and are linked against).
pub const RUNTIME_SOURCE: &str = include_str!("../dist/toolchain/runtime.mjs");
const ENTRY_SOURCE: &str = include_str!("runner/entry.js");

/// A process the program starts (with `std::process::Command`, e.g.).
#[derive(Debug, Clone, Deserialize)]
pub struct ChildProcess {
    #[serde(default)]
    pub program: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default)]
    pub cwd: String,
    #[serde(default, with = "serde_bytes")]
    pub stdin: Vec<u8>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ChildResult {
    pub status: i32,
    #[serde(with = "serde_bytes")]
    pub stdout: Vec<u8>,
    #[serde(with = "serde_bytes")]
    pub stderr: Vec<u8>,
}

pub type SpawnFn =
    Rc<dyn Fn(ChildProcess) -> Pin<Box<dyn Future<Output = Result<ChildResult, String>>>>>;

#[derive(Default)]
pub struct RunOptions {
    pub args: Option<Vec<String>>,
    pub stdin: Option<String>,
    pub env: Option<BTreeMap<String, String>>,
    pub files: Option<BTreeMap<String, Vec<u8>>>,
    pub cwd: Option<String>,
    pub collect: Option<Vec<String>>,
    pub programs: Option<Vec<String>>,
    pub spawn: Option<SpawnFn>,
}

#[derive(Serialize)]
struct JsRunOptions<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    args: Option<&'a Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    stdin: Option<&'a String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    env: Option<&'a BTreeMap<String, String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    files: Option<JsBytesMapRef<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cwd: Option<&'a String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    collect: Option<&'a Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    programs: Option<&'a Vec<String>>,
}

#[derive(Serialize)]
struct JsBytesMapRef<'a>(#[serde(with = "js_bytes_map")] &'a BTreeMap<String, Vec<u8>>);

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OutputLine {
    pub stream: String, // "stdout" | "stderr"
    pub text: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RunResult {
    #[serde(default)]
    pub output: Vec<OutputLine>,
    #[serde(default)]
    pub exit_code: Option<i32>,
    #[serde(default, skip_serializing, with = "js_bytes_map")]
    pub files: BTreeMap<String, Vec<u8>>,
}

/// Runs a linked `wasm32-unknown-emscripten` program in a sandboxed Dynamic Worker.
pub async fn run_program(
    loader: &JsValue,
    wasm: &[u8],
    options: RunOptions,
) -> Result<RunResult, String> {
    let id = format!("run:{}", sha256(wasm));
    let wasm_vec = wasm.to_vec();
    let factory = Closure::once_into_js(move || {
        let wasm_u8 = Uint8Array::from(wasm_vec.as_slice());
        let wasm_mod = Object::new();
        let _ = Reflect::set(&wasm_mod, &JsValue::from_str("wasm"), &wasm_u8.buffer());

        let modules = Object::new();
        let _ = Reflect::set(
            &modules,
            &JsValue::from_str("entry.js"),
            &JsValue::from_str(ENTRY_SOURCE),
        );
        let _ = Reflect::set(
            &modules,
            &JsValue::from_str("runtime.js"),
            &JsValue::from_str(RUNTIME_SOURCE),
        );
        let _ = Reflect::set(&modules, &JsValue::from_str("main.wasm"), &wasm_mod);

        let flags = Array::new();
        flags.push(&JsValue::from_str("nodejs_compat"));

        let cfg = Object::new();
        let _ = Reflect::set(
            &cfg,
            &JsValue::from_str("compatibilityDate"),
            &JsValue::from_str("2026-10-01"),
        );
        let _ = Reflect::set(&cfg, &JsValue::from_str("compatibilityFlags"), &flags);
        let _ = Reflect::set(
            &cfg,
            &JsValue::from_str("mainModule"),
            &JsValue::from_str("entry.js"),
        );
        let _ = Reflect::set(&cfg, &JsValue::from_str("modules"), &modules);
        let _ = Reflect::set(&cfg, &JsValue::from_str("globalOutbound"), &JsValue::NULL);

        Promise::resolve(&JsValue::from(cfg))
    });

    let get_fn: Function = Reflect::get(loader, &JsValue::from_str("get"))
        .map_err(js_err_string)?
        .dyn_into()
        .map_err(js_err_string)?;
    let worker = get_fn
        .call2(loader, &JsValue::from_str(&id), &factory)
        .map_err(js_err_string)?;
    let get_ep: Function = Reflect::get(&worker, &JsValue::from_str("getEntrypoint"))
        .map_err(js_err_string)?
        .dyn_into()
        .map_err(js_err_string)?;
    let runner = get_ep.call0(&worker).map_err(js_err_string)?;

    let js_opts = to_js_value(&JsRunOptions {
        args: options.args.as_ref(),
        stdin: options.stdin.as_ref(),
        env: options.env.as_ref(),
        files: options.files.as_ref().map(JsBytesMapRef),
        cwd: options.cwd.as_ref(),
        collect: options.collect.as_ref(),
        programs: options.programs.as_ref(),
    })?;

    let spawn_cb = options.spawn.map(|spawn_fn| {
        let spawn_fn = AssertUnwindSafe(spawn_fn);
        Closure::<dyn FnMut(JsValue) -> Promise>::new(move |child_val: JsValue| {
            let f = AssertUnwindSafe((*spawn_fn).clone());
            let child_val = AssertUnwindSafe(child_val);
            wasm_bindgen_futures::future_to_promise(AssertUnwindSafe(async move {
                let child: ChildProcess =
                    from_js_value(child_val.0).map_err(|e| JsValue::from_str(&e))?;
                let res = f(child).await.map_err(|e| JsValue::from_str(&e))?;
                to_js_value(&res).map_err(|e| JsValue::from_str(&e))
            }))
        })
    });
    if let Some(ref cb) = spawn_cb {
        Reflect::set(&js_opts, &JsValue::from_str("spawn"), cb.as_ref())
            .map_err(js_err_string)?;
    }

    let res = rpc_call(&runner, "run", &[js_opts])
        .await
        .map_err(js_err_string)?;
    drop(spawn_cb);

    from_js_value(res)
}
