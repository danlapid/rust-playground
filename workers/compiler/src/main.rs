mod paged;
mod sysroot;

use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap};
use std::panic::AssertUnwindSafe;
use std::rc::Rc;
use std::sync::OnceLock;

use async_lock::Mutex;
use js_sys::{Array, Function, Object, Promise, Reflect, Uint8Array};
use serde::Deserialize;
use wasm_bindgen::prelude::*;
use wasm_bindgen_futures::JsFuture;
use worker::*;

/// Where the bundled files land in `node:fs`, through `find_additional_modules`.
const BUNDLE: &str = "/bundle/generated";
const TARGET: &str = "wasm32-unknown-emscripten";
const SYSROOT: &str = "/sysroot";

/// How much rustc's Wasm memory grows at a time (`toolchain/rustc/emcc-link.sh`).
const GROWTH_STEP: usize = 2 * 1024 * 1024;
/// Drop rustc's reused memory after a run that grew it past 64 MiB.
const KEEP_MEMORY: usize = 64 * 1024 * 1024;

const LINK_JSON: &str = include_str!("generated/link.json");
const RUNTIME_SOURCE: &str = include_str!("../../../dist/toolchain/runtime.mjs");
const PROC_MACRO_ENTRY_SOURCE: &str = include_str!("proc-macro/entry.js");

#[derive(Debug, Deserialize)]
struct LinkConfig {
    args: Vec<String>,
}

fn link_args() -> &'static [String] {
    static ARGS: OnceLock<Vec<String>> = OnceLock::new();
    ARGS.get_or_init(|| {
        let config: LinkConfig =
            serde_json::from_str(LINK_JSON).expect("invalid workers/compiler/src/generated/link.json");
        let mut out = vec![
            "-Zunstable-options".to_string(),
            "-Clinker-flavor=wasm-lld".to_string(),
            "-Clinker=rust-lld".to_string(),
        ];
        for a in config.args {
            if a == "{OBJECTS}" || a == "{RUST_LIBS}" {
                continue;
            }
            let resolved = a
                .replace("{EM_LIB}", &format!("{BUNDLE}/em"))
                .replace("{JS_SYMBOLS}", &format!("{BUNDLE}/js_symbols.stub"));
            out.push(format!("-Clink-arg={resolved}"));
        }
        out
    })
}

fn base_args() -> Vec<String> {
    vec![
        format!("--target={TARGET}"),
        format!("--sysroot={SYSROOT}"),
        "--color=never".to_string(),
    ]
}

fn has_frontmatter(code: &str) -> bool {
    let rest = if code.starts_with("#!") && !code.starts_with("#![") {
        match code.find('\n') {
            Some(nl) => &code[nl + 1..],
            None => "",
        }
    } else {
        code
    };
    rest.trim_start().starts_with("---")
}

fn main() {}

#[event(fetch)]
async fn fetch(_req: Request, _env: Env, _ctx: Context) -> Result<Response> {
    Response::error(
        "rust-playground compiler: use the Compiler entrypoint over RPC",
        404,
    )
}

#[wasm_bindgen]
extern "C" {
    #[wasm_bindgen(js_namespace = WebAssembly, js_name = Instance)]
    type WasmInstance;

    #[wasm_bindgen(constructor, js_namespace = WebAssembly, js_class = "Instance")]
    fn new_wasm_instance(module: &JsValue, imports: &JsValue) -> WasmInstance;

    #[wasm_bindgen(method, getter)]
    fn exports(this: &WasmInstance) -> JsValue;

    #[wasm_bindgen(js_namespace = WebAssembly, js_name = Memory)]
    #[derive(Clone)]
    type WasmMemory;

    #[wasm_bindgen(constructor, js_namespace = WebAssembly, js_class = "Memory")]
    fn new_wasm_memory(descriptor: &JsValue) -> WasmMemory;

    #[wasm_bindgen(method, getter)]
    fn buffer(this: &WasmMemory) -> js_sys::ArrayBuffer;
}

/// Exclusive single-flight lock for rustc runs, plus reusable WebAssembly.Memory.
static RUSTC_LOCK: Mutex<()> = Mutex::new(());

thread_local! {
    static RUSTC_MEMORY: RefCell<Option<WasmMemory>> = const { RefCell::new(None) };
}

/// Gets the Dynamic Worker entrypoint that runs a proc-macro module, sandboxed.
fn proc_macro_worker(
    loader: &JsValue,
    hash: &str,
    wasm: &Uint8Array,
) -> std::result::Result<JsValue, JsValue> {
    let id = format!("proc-macro:{hash}");
    let wasm_copy = AssertUnwindSafe(wasm.clone());
    let factory = Closure::once_into_js(move || {
        let wasm_buf = wasm_copy.slice(0, wasm_copy.length()).buffer();
        let wasm_mod = Object::new();
        let _ = Reflect::set(&wasm_mod, &JsValue::from_str("wasm"), &wasm_buf);

        let modules = Object::new();
        let _ = Reflect::set(
            &modules,
            &JsValue::from_str("entry.js"),
            &JsValue::from_str(PROC_MACRO_ENTRY_SOURCE),
        );
        let _ = Reflect::set(
            &modules,
            &JsValue::from_str("runtime.js"),
            &JsValue::from_str(RUNTIME_SOURCE),
        );
        let _ = Reflect::set(&modules, &JsValue::from_str("macro.wasm"), &wasm_mod);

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
    let get_fn: Function = Reflect::get(loader, &JsValue::from_str("get"))?.dyn_into()?;
    let worker = get_fn.call2(loader, &JsValue::from_str(&id), &factory)?;
    let get_ep: Function = Reflect::get(&worker, &JsValue::from_str("getEntrypoint"))?.dyn_into()?;
    get_ep.call0(&worker)
}

#[derive(Clone)]
struct ProcMacroEntry {
    hash: String,
    wasm: Uint8Array,
    count: i32,
}

fn parse_proc_macros(val: &JsValue) -> std::result::Result<HashMap<String, ProcMacroEntry>, JsValue> {
    let mut map = HashMap::new();
    if val.is_undefined() || val.is_null() {
        return Ok(map);
    }
    let obj: Object = val.clone().dyn_into()?;
    let keys = Object::keys(&obj);
    for i in 0..keys.length() {
        let key = keys.get(i);
        let path = key.as_string().unwrap_or_default();
        let entry = Reflect::get(&obj, &key)?;
        let hash = Reflect::get(&entry, &JsValue::from_str("hash"))?
            .as_string()
            .unwrap_or_default();
        let wasm: Uint8Array = Reflect::get(&entry, &JsValue::from_str("wasm"))?.dyn_into()?;
        let count = Reflect::get(&entry, &JsValue::from_str("count"))?
            .as_f64()
            .unwrap_or(0.0) as i32;
        map.insert(path, ProcMacroEntry { hash, wasm, count });
    }
    Ok(map)
}

fn collect_fs(fs: &JsValue, path: &str, out: &Object) -> std::result::Result<(), JsValue> {
    let analyze: Function = Reflect::get(fs, &JsValue::from_str("analyzePath"))?.dyn_into()?;
    let info = analyze.call1(fs, &JsValue::from_str(path))?;
    let exists = Reflect::get(&info, &JsValue::from_str("exists"))?
        .as_bool()
        .unwrap_or(false);
    if !exists {
        return Ok(());
    }
    let obj = Reflect::get(&info, &JsValue::from_str("object"))?;
    let mode = Reflect::get(&obj, &JsValue::from_str("mode"))?;
    let is_dir_fn: Function = Reflect::get(fs, &JsValue::from_str("isDir"))?.dyn_into()?;
    let is_dir = is_dir_fn.call1(fs, &mode)?.as_bool().unwrap_or(false);
    if is_dir {
        let readdir: Function = Reflect::get(fs, &JsValue::from_str("readdir"))?.dyn_into()?;
        let entries: Array = readdir.call1(fs, &JsValue::from_str(path))?.dyn_into()?;
        for i in 0..entries.length() {
            if let Some(name) = entries.get(i).as_string() {
                if name != "." && name != ".." {
                    collect_fs(fs, &format!("{path}/{name}"), out)?;
                }
            }
        }
    } else {
        let read_file: Function = Reflect::get(fs, &JsValue::from_str("readFile"))?.dyn_into()?;
        let bytes = read_file.call1(fs, &JsValue::from_str(path))?;
        Reflect::set(out, &JsValue::from_str(path), &bytes)?;
    }
    Ok(())
}

fn parent_dir(path: &str) -> &str {
    match path.rfind('/') {
        Some(0) | None => "/",
        Some(idx) => &path[..idx],
    }
}

/// Non-blob fields of a `rustc` request (parsed via `serde-wasm-bindgen`). Large binary
/// maps (`files`, `paged`, `procMacros`) stay as zero-copy JS `Uint8Array` handles.
#[derive(Deserialize)]
struct RustcReqMeta {
    #[serde(default)]
    args: Vec<String>,
    #[serde(default)]
    env: BTreeMap<String, String>,
    #[serde(default, with = "serde_bytes")]
    stdin: Option<Vec<u8>>,
    #[serde(default)]
    link: bool,
    #[serde(default)]
    collect: Vec<String>,
    #[serde(default)]
    cwd: Option<String>,
}

async fn run_rustc_impl(
    request: JsValue,
    env: JsValue,
    host: JsValue,
) -> std::result::Result<JsValue, JsValue> {
    let _guard = RUSTC_LOCK.lock().await;

    let create_rustc: Function = Reflect::get(&host, &JsValue::from_str("createRustc"))?.dyn_into()?;
    let rustc_wasm = Reflect::get(&host, &JsValue::from_str("rustcWasm"))?;
    let read_file_sync: Function = Reflect::get(&host, &JsValue::from_str("readFileSync"))?.dyn_into()?;
    let mount_remote_fn: Function = Reflect::get(&host, &JsValue::from_str("mountRemote"))?.dyn_into()?;

    let loader = Reflect::get(&env, &JsValue::from_str("LOADER"))?;
    let assets = Reflect::get(&env, &JsValue::from_str("ASSETS"))?;
    let max_mib: usize = Reflect::get(&env, &JsValue::from_str("RUSTC_MEMORY_MIB"))?
        .as_string()
        .and_then(|s| s.parse().ok())
        .unwrap_or(4096);

    // Keep large binary maps on the JS heap to respect the Workers memory budget.
    let files_val = Reflect::get(&request, &JsValue::from_str("files"))?;
    let paged_val = Reflect::get(&request, &JsValue::from_str("paged"))?;
    let proc_macros = parse_proc_macros(&Reflect::get(&request, &JsValue::from_str("procMacros"))?)?;
    let meta: RustcReqMeta = serde_wasm_bindgen::from_value(request)
        .map_err(|e| JsValue::from_str(&e.to_string()))?;

    // Reuse or allocate rustc's WebAssembly.Memory.
    let wasm_memory = RUSTC_MEMORY.with(|cell| -> std::result::Result<WasmMemory, JsValue> {
        let mut slot = cell.borrow_mut();
        if let Some(mem) = slot.as_ref() {
            let view = Uint8Array::new(&mem.buffer());
            view.fill(0, 0, view.length());
            Ok(mem.clone())
        } else {
            let desc = Object::new();
            Reflect::set(&desc, &JsValue::from_str("initial"), &JsValue::from_f64(512.0))?;
            Reflect::set(
                &desc,
                &JsValue::from_str("maximum"),
                &JsValue::from_f64((max_mib * 16) as f64),
            )?;
            let mem = WasmMemory::new_wasm_memory(&desc);
            *slot = Some(mem.clone());
            Ok(mem)
        }
    })?;

    let diagnostics: Rc<RefCell<Vec<String>>> = Rc::new(RefCell::new(Vec::new()));
    let stdout: Rc<RefCell<Vec<String>>> = Rc::new(RefCell::new(Vec::new()));
    let stderr: Rc<RefCell<Vec<String>>> = Rc::new(RefCell::new(Vec::new()));

    let diag_out = AssertUnwindSafe(diagnostics.clone());
    let stdout_out = AssertUnwindSafe(stdout.clone());
    let print_cb = Closure::<dyn FnMut(String)>::new(move |text: String| {
        diag_out.borrow_mut().push(text.clone());
        stdout_out.borrow_mut().push(text);
    });

    let diag_err = AssertUnwindSafe(diagnostics.clone());
    let stderr_err = AssertUnwindSafe(stderr.clone());
    let print_err_cb = Closure::<dyn FnMut(String)>::new(move |text: String| {
        diag_err.borrow_mut().push(text.clone());
        stderr_err.borrow_mut().push(text);
    });

    let stdin_bytes = meta.stdin;
    let mut stdin_pos = 0usize;
    let stdin_cb = Closure::<dyn FnMut() -> JsValue>::new(move || {
        if let Some(ref bytes) = stdin_bytes {
            if stdin_pos < bytes.len() {
                let b = bytes[stdin_pos];
                stdin_pos += 1;
                return JsValue::from_f64(b as f64);
            }
        }
        JsValue::NULL
    });

    // Proc-macro host bridged to rustc's remote proc-macro protocol.
    let exports_slot: Rc<RefCell<Option<JsValue>>> = Rc::new(RefCell::new(None));
    let slots: Rc<RefCell<HashMap<i32, (ProcMacroEntry, i32)>>> =
        Rc::new(RefCell::new(HashMap::new()));

    let pm_load_mem = AssertUnwindSafe(wasm_memory.clone());
    let pm_load_modules = AssertUnwindSafe(proc_macros);
    let pm_load_slots = AssertUnwindSafe(slots.clone());
    let pm_load_has_loader = !loader.is_undefined() && !loader.is_null();
    let pm_load_cb = Closure::<dyn FnMut(u32, u32, i32) -> i32>::new(
        move |ptr: u32, len: u32, first_slot: i32| {
            let mem = Uint8Array::new(&pm_load_mem.buffer());
            let path_bytes = mem.subarray(ptr, ptr + len).to_vec();
            let path = String::from_utf8_lossy(&path_bytes);
            if !pm_load_has_loader {
                return -1;
            }
            let Some(entry) = pm_load_modules.get(path.as_ref()) else {
                return -1;
            };
            let mut s = pm_load_slots.borrow_mut();
            for i in 0..entry.count {
                s.insert(first_slot + i, (entry.clone(), i));
            }
            entry.count
        },
    );

    let pm_run_mem = AssertUnwindSafe(wasm_memory.clone());
    let pm_run_slots = AssertUnwindSafe(slots.clone());
    let pm_run_exports = AssertUnwindSafe(exports_slot.clone());
    let pm_run_diag = AssertUnwindSafe(diagnostics.clone());
    let pm_run_loader = AssertUnwindSafe(loader.clone());
    let pm_run_cb = Closure::<dyn FnMut(i32, u32, u32, i32) -> Promise>::new(
        move |slot: i32, ptr: u32, len: u32, force_show_panics: i32| {
            let (entry, index) = pm_run_slots
                .borrow()
                .get(&slot)
                .cloned()
                .expect("invalid proc-macro slot");
            let mem_view = Uint8Array::new(&pm_run_mem.buffer());
            let input = mem_view.slice(ptr, ptr + len);
            let mem_for_fut = AssertUnwindSafe((*pm_run_mem).clone());
            let exports_for_fut = AssertUnwindSafe((*pm_run_exports).clone());
            let diag_for_fut = AssertUnwindSafe((*pm_run_diag).clone());
            let loader_for_fut = AssertUnwindSafe((*pm_run_loader).clone());
            let input_for_fut = AssertUnwindSafe(input);

            wasm_bindgen_futures::future_to_promise(AssertUnwindSafe(async move {
                let worker = proc_macro_worker(&loader_for_fut, &entry.hash, &entry.wasm)?;
                let run_fn: Function = Reflect::get(&worker, &JsValue::from_str("run"))?.dyn_into()?;

                let disp_mem = AssertUnwindSafe((*mem_for_fut).clone());
                let disp_exports = AssertUnwindSafe((*exports_for_fut).clone());
                let dispatch_cb = Closure::<dyn FnMut(Uint8Array) -> Uint8Array>::new(
                    move |req: Uint8Array| {
                        let exp = disp_exports.borrow();
                        let exp = exp.as_ref().expect("rustc exports not set");
                        let alloc: Function =
                            Reflect::get(exp, &JsValue::from_str("__rustc_proc_macro_alloc"))
                                .unwrap()
                                .dyn_into()
                                .unwrap();
                        let dispatch: Function =
                            Reflect::get(exp, &JsValue::from_str("__rustc_proc_macro_dispatch"))
                                .unwrap()
                                .dyn_into()
                                .unwrap();
                        let reply: Function =
                            Reflect::get(exp, &JsValue::from_str("__rustc_proc_macro_reply"))
                                .unwrap()
                                .dyn_into()
                                .unwrap();

                        let req_ptr = alloc
                            .call1(&JsValue::NULL, &JsValue::from_f64(req.length() as f64))
                            .unwrap()
                            .as_f64()
                            .unwrap() as u32;
                        Uint8Array::new(&disp_mem.buffer()).set(&req, req_ptr);

                        let reply_len = dispatch.call0(&JsValue::NULL).unwrap().as_f64().unwrap() as u32;
                        let reply_ptr = reply.call0(&JsValue::NULL).unwrap().as_f64().unwrap() as u32;
                        Uint8Array::new(&disp_mem.buffer()).slice(reply_ptr, reply_ptr + reply_len)
                    },
                );

                let call_args = Array::new();
                call_args.push(&JsValue::from_f64(index as f64));
                call_args.push(&input_for_fut);
                call_args.push(&JsValue::from_bool(force_show_panics != 0));
                call_args.push(dispatch_cb.as_ref());

                let rpc_res = Reflect::apply(&run_fn, &worker, &call_args)?;
                let promise: Promise = Promise::resolve(&rpc_res);
                let res = JsFuture::from(promise).await?;
                drop(dispatch_cb);

                let log_arr = Array::from(&Reflect::get(&res, &JsValue::from_str("log"))?);
                {
                    let mut d = diag_for_fut.borrow_mut();
                    for i in 0..log_arr.length() {
                        if let Some(line) = log_arr.get(i).as_string() {
                            d.push(line);
                        }
                    }
                }
                let output: Uint8Array =
                    Reflect::get(&res, &JsValue::from_str("output"))?.dyn_into()?;
                let out_len = output.length();
                {
                    let exp = exports_for_fut.borrow();
                    let exp = exp.as_ref().expect("rustc exports not set");
                    let alloc: Function =
                        Reflect::get(exp, &JsValue::from_str("__rustc_proc_macro_alloc"))?
                            .dyn_into()?;
                    let out_ptr = alloc
                        .call1(&JsValue::NULL, &JsValue::from_f64(out_len as f64))?
                        .as_f64()
                        .unwrap_or(0.0) as u32;
                    Uint8Array::new(&mem_for_fut.buffer()).set(&output, out_ptr);
                }
                Ok(JsValue::from_f64(out_len as f64))
            }))
        },
    );

    let pm_host = Object::new();
    Reflect::set(&pm_host, &JsValue::from_str("load"), pm_load_cb.as_ref())?;
    Reflect::set(&pm_host, &JsValue::from_str("run"), pm_run_cb.as_ref())?;

    let inst_exports = AssertUnwindSafe(exports_slot.clone());
    let inst_wasm = AssertUnwindSafe(rustc_wasm);
    let instantiate_cb = Closure::<dyn FnMut(JsValue, Function) -> Object>::new(
        move |imports: JsValue, done: Function| {
            let instance = WasmInstance::new_wasm_instance(&inst_wasm, &imports);
            *inst_exports.borrow_mut() = Some(instance.exports());
            let _ = done.call1(&JsValue::NULL, &instance.into());
            Object::new()
        },
    );

    let pre_run_env = AssertUnwindSafe(meta.env);
    let pre_run_cb = Closure::<dyn FnMut(JsValue)>::new(move |m: JsValue| {
        if let Ok(env_obj) = Reflect::get(&m, &JsValue::from_str("ENV")) {
            let _ = Reflect::set(
                &env_obj,
                &JsValue::from_str("RUSTC_BOOTSTRAP"),
                &JsValue::from_str("1"),
            );
            let _ = Reflect::set(
                &env_obj,
                &JsValue::from_str("RUST_BACKTRACE"),
                &JsValue::from_str("0"),
            );
            for (k, v) in pre_run_env.iter() {
                let _ = Reflect::set(&env_obj, &JsValue::from_str(k), &JsValue::from_str(v));
            }
        }
    });
    let pre_run_arr = Array::new();
    pre_run_arr.push(pre_run_cb.as_ref());

    let opts = Object::new();
    Reflect::set(&opts, &JsValue::from_str("thisProgram"), &JsValue::from_str("rustc"))?;
    Reflect::set(&opts, &JsValue::from_str("print"), print_cb.as_ref())?;
    Reflect::set(&opts, &JsValue::from_str("printErr"), print_err_cb.as_ref())?;
    Reflect::set(&opts, &JsValue::from_str("stdin"), stdin_cb.as_ref())?;
    Reflect::set(&opts, &JsValue::from_str("rustcProcMacroHost"), &pm_host)?;
    Reflect::set(&opts, &JsValue::from_str("wasmMemory"), wasm_memory.as_ref())?;
    Reflect::set(&opts, &JsValue::from_str("instantiateWasm"), instantiate_cb.as_ref())?;
    Reflect::set(&opts, &JsValue::from_str("preRun"), &pre_run_arr)?;

    let promise: Promise = create_rustc.call1(&JsValue::NULL, &opts)?.dyn_into()?;
    let rustc = JsFuture::from(promise).await?;

    let fs = Reflect::get(&rustc, &JsValue::from_str("FS"))?;
    let nodefs = Reflect::get(&rustc, &JsValue::from_str("NODEFS"))?;

    Reflect::set(&fs, &JsValue::from_str("ignorePermissions"), &JsValue::TRUE)?;
    let mkdir: Function = Reflect::get(&fs, &JsValue::from_str("mkdir"))?.dyn_into()?;
    let mkdir_tree: Function = Reflect::get(&fs, &JsValue::from_str("mkdirTree"))?.dyn_into()?;
    let mount: Function = Reflect::get(&fs, &JsValue::from_str("mount"))?.dyn_into()?;
    let write_file: Function = Reflect::get(&fs, &JsValue::from_str("writeFile"))?.dyn_into()?;

    mkdir.call1(&fs, &JsValue::from_str("/bundle"))?;
    let mount_opts = Object::new();
    Reflect::set(&mount_opts, &JsValue::from_str("root"), &JsValue::from_str("/bundle"))?;
    mount.call3(&fs, &nodefs, &mount_opts, &JsValue::from_str("/bundle"))?;

    sysroot::prefetch_sysroot(&assets).await?;
    let mut remote_closures: Vec<Closure<dyn FnMut(u32, u32) -> Promise>> = Vec::new();
    sysroot::mount_sysroot(
        &fs,
        SYSROOT,
        BUNDLE,
        &read_file_sync,
        &mount_remote_fn,
        &mut remote_closures,
    )?;

    // Mount input files (owned, not copied).
    let can_own = Object::new();
    Reflect::set(&can_own, &JsValue::from_str("canOwn"), &JsValue::TRUE)?;
    if !files_val.is_undefined() && !files_val.is_null() {
        let files_obj: Object = files_val.dyn_into()?;
        let keys = Object::keys(&files_obj);
        for i in 0..keys.length() {
            let k = keys.get(i);
            let path = k.as_string().unwrap_or_default();
            let data = Reflect::get(&files_obj, &k)?;
            mkdir_tree.call1(&fs, &JsValue::from_str(parent_dir(&path)))?;
            write_file.call3(&fs, &k, &data, &can_own)?;
        }
    }

    // Mount paged dependency metadata files.
    if !paged_val.is_undefined() && !paged_val.is_null() {
        let paged_obj: Object = paged_val.dyn_into()?;
        let keys = Object::keys(&paged_obj);
        for i in 0..keys.length() {
            let k = keys.get(i);
            let path = k.as_string().unwrap_or_default();
            let blob: Uint8Array = Reflect::get(&paged_obj, &k)?.dyn_into()?;
            paged::mount_paged(&fs, &mount_remote_fn, &path, blob, &mut remote_closures)?;
        }
    }

    for path in &meta.collect {
        mkdir_tree.call1(&fs, &JsValue::from_str(parent_dir(path)))?;
    }
    if let Some(ref dir) = meta.cwd {
        mkdir_tree.call1(&fs, &JsValue::from_str(dir))?;
        let chdir: Function = Reflect::get(&fs, &JsValue::from_str("chdir"))?.dyn_into()?;
        chdir.call1(&fs, &JsValue::from_str(dir))?;
    }

    // Build final rustc argv.
    let js_args = Array::new();
    for a in base_args() {
        let flag = a.split('=').next().unwrap_or(&a);
        let overridden = meta
            .args
            .iter()
            .any(|b| b == flag || b.starts_with(&format!("{flag}=")));
        if !overridden {
            js_args.push(&JsValue::from_str(&a));
        }
    }
    for a in &meta.args {
        js_args.push(&JsValue::from_str(a));
    }
    if meta.link {
        for a in link_args() {
            js_args.push(&JsValue::from_str(a));
        }
    }

    let call_main: Function = Reflect::get(&rustc, &JsValue::from_str("callMain"))?.dyn_into()?;
    let code: i32 = match call_main.call1(&rustc, &js_args) {
        Ok(val) => {
            let promise: Promise = Promise::resolve(&val);
            match JsFuture::from(promise).await {
                Ok(v) => v.as_f64().unwrap_or(0.0) as i32,
                Err(e) => {
                    let msg = js_sys::JsString::from(e)
                        .as_string()
                        .unwrap_or_else(|| "rustc error".into());
                    diagnostics.borrow_mut().push(msg);
                    101
                }
            }
        }
        Err(e) => {
            let msg = js_sys::JsString::from(e)
                .as_string()
                .unwrap_or_else(|| "rustc error".into());
            diagnostics.borrow_mut().push(msg);
            101
        }
    };

    let mem_size = wasm_memory.buffer().byte_length() as usize;
    if code != 0 && mem_size + GROWTH_STEP > max_mib * 1024 * 1024 {
        diagnostics.borrow_mut().push(format!(
            "note: rustc ran out of memory: it gets {} MiB in a Worker",
            (mem_size as f64 / 1048576.0).round() as usize
        ));
    }

    let out_files = Object::new();
    for path in &meta.collect {
        collect_fs(&fs, path, &out_files)?;
    }

    if mem_size > KEEP_MEMORY {
        RUSTC_MEMORY.with(|cell| {
            *cell.borrow_mut() = None;
        });
    }

    let encode_lines = |lines: &[String]| -> Uint8Array {
        let mut s = String::new();
        for l in lines {
            s.push_str(l);
            s.push('\n');
        }
        Uint8Array::from(s.as_bytes())
    };

    let res = Object::new();
    Reflect::set(&res, &JsValue::from_str("code"), &JsValue::from_f64(code as f64))?;
    Reflect::set(&res, &JsValue::from_str("memory"), &JsValue::from_f64(mem_size as f64))?;
    Reflect::set(
        &res,
        &JsValue::from_str("diagnostics"),
        &JsValue::from_str(&diagnostics.borrow().join("\n")),
    )?;
    Reflect::set(&res, &JsValue::from_str("stdout"), &encode_lines(&stdout.borrow()))?;
    Reflect::set(&res, &JsValue::from_str("stderr"), &encode_lines(&stderr.borrow()))?;
    Reflect::set(&res, &JsValue::from_str("files"), &out_files)?;

    // Keep all closures alive until after callMain and file collection finish.
    drop(remote_closures);
    drop(pm_load_cb);
    drop(pm_run_cb);
    drop(print_cb);
    drop(print_err_cb);
    drop(stdin_cb);
    drop(instantiate_cb);
    drop(pre_run_cb);

    Ok(res.into())
}

#[wasm_bindgen]
pub fn compiler_rustc(request: JsValue, env: JsValue, host: JsValue) -> Promise {
    wasm_bindgen_futures::future_to_promise(AssertUnwindSafe(run_rustc_impl(request, env, host)))
}

#[wasm_bindgen]
pub fn compiler_proc_macro_count(module: JsValue, env: JsValue) -> Promise {
    wasm_bindgen_futures::future_to_promise(AssertUnwindSafe(async move {
        let loader = Reflect::get(&env, &JsValue::from_str("LOADER"))?;
        let hash = Reflect::get(&module, &JsValue::from_str("hash"))?
            .as_string()
            .unwrap_or_default();
        let wasm: Uint8Array = Reflect::get(&module, &JsValue::from_str("wasm"))?.dyn_into()?;
        let worker = proc_macro_worker(&loader, &hash, &wasm)?;
        let count_fn: Function = Reflect::get(&worker, &JsValue::from_str("count"))?.dyn_into()?;
        let rpc_res = Reflect::apply(&count_fn, &worker, &Array::new())?;
        let promise: Promise = Promise::resolve(&rpc_res);
        JsFuture::from(promise).await
    }))
}

#[derive(Deserialize)]
struct ExternEntry {
    name: String,
    path: String,
}

#[derive(Deserialize)]
struct CompileDepsMeta {
    #[serde(default)]
    externs: Vec<ExternEntry>,
}

fn default_edition() -> String {
    "2024".into()
}
fn default_mode() -> String {
    "link".into()
}
fn default_opt_level() -> String {
    "0".into()
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CompileReqMeta {
    #[serde(default)]
    code: String,
    #[serde(default = "default_edition")]
    edition: String,
    #[serde(default = "default_mode")]
    mode: String,
    #[serde(default = "default_opt_level")]
    opt_level: String,
    #[serde(default)]
    deps: Option<CompileDepsMeta>,
}

#[wasm_bindgen]
pub fn compiler_compile(request: JsValue, env: JsValue, host: JsValue) -> Promise {
    wasm_bindgen_futures::future_to_promise(AssertUnwindSafe(async move {
        let deps_js = Reflect::get(&request, &JsValue::from_str("deps"))?;
        let meta: CompileReqMeta = serde_wasm_bindgen::from_value(request)
            .map_err(|e| JsValue::from_str(&e.to_string()))?;

        let mut args = vec![
            "/work/main.rs".to_string(),
            "--crate-name=main".to_string(),
            format!("--edition={}", meta.edition),
            format!("-Copt-level={}", meta.opt_level),
        ];
        if has_frontmatter(&meta.code) {
            args.push("-Zcrate-attr=feature(frontmatter)".to_string());
        }

        let files = Object::new();
        Reflect::set(&files, &JsValue::from_str("/work/main.rs"), &JsValue::from_str(&meta.code))?;

        let mut paged_val = JsValue::UNDEFINED;
        let mut proc_macros_val = JsValue::UNDEFINED;

        if let Some(deps_meta) = meta.deps {
            args.push("-L".to_string());
            args.push("dependency=/deps".to_string());
            for e in deps_meta.externs {
                args.push(format!("--extern={}={}", e.name, e.path));
            }
            if !deps_js.is_undefined() && !deps_js.is_null() {
                let dep_files = Reflect::get(&deps_js, &JsValue::from_str("files"))?;
                if !dep_files.is_undefined() && !dep_files.is_null() {
                    let obj: Object = dep_files.dyn_into()?;
                    let keys = Object::keys(&obj);
                    for i in 0..keys.length() {
                        let k = keys.get(i);
                        let v = Reflect::get(&obj, &k)?;
                        Reflect::set(&files, &k, &v)?;
                    }
                }
                paged_val = Reflect::get(&deps_js, &JsValue::from_str("paged"))?;
                proc_macros_val = Reflect::get(&deps_js, &JsValue::from_str("procMacros"))?;
            }
        }

        match meta.mode.as_str() {
            "check" => {
                args.push("--emit=metadata".to_string());
                args.push("-o".to_string());
                args.push("/work/main.rmeta".to_string());
            }
            "objects" => {
                args.push("-Zno-link".to_string());
                args.push("-o".to_string());
                args.push("/work/main".to_string());
            }
            _ => {
                args.push("-o".to_string());
                args.push("/work/main.wasm".to_string());
            }
        }

        let js_args = serde_wasm_bindgen::to_value(&args)
            .map_err(|e| JsValue::from_str(&e.to_string()))?;
        let collect = Array::new();
        collect.push(&JsValue::from_str("/work"));

        let rustc_req = Object::new();
        Reflect::set(&rustc_req, &JsValue::from_str("args"), &js_args)?;
        Reflect::set(&rustc_req, &JsValue::from_str("files"), &files)?;
        if !paged_val.is_undefined() && !paged_val.is_null() {
            Reflect::set(&rustc_req, &JsValue::from_str("paged"), &paged_val)?;
        }
        if !proc_macros_val.is_undefined() && !proc_macros_val.is_null() {
            Reflect::set(&rustc_req, &JsValue::from_str("procMacros"), &proc_macros_val)?;
        }
        Reflect::set(&rustc_req, &JsValue::from_str("link"), &JsValue::from_bool(meta.mode == "link"))?;
        Reflect::set(&rustc_req, &JsValue::from_str("collect"), &collect)?;

        let result = run_rustc_impl(rustc_req.into(), env, host).await?;
        let exit_code = Reflect::get(&result, &JsValue::from_str("code"))?
            .as_f64()
            .unwrap_or(1.0) as i32;
        let ok = exit_code == 0;
        let out_files: Object = Reflect::get(&result, &JsValue::from_str("files"))?.dyn_into()?;

        let compile_res = Object::new();
        Reflect::set(&compile_res, &JsValue::from_str("ok"), &JsValue::from_bool(ok))?;
        Reflect::set(
            &compile_res,
            &JsValue::from_str("diagnostics"),
            &Reflect::get(&result, &JsValue::from_str("diagnostics"))?,
        )?;
        Reflect::set(
            &compile_res,
            &JsValue::from_str("memory"),
            &Reflect::get(&result, &JsValue::from_str("memory"))?,
        )?;

        if ok && meta.mode == "link" {
            let wasm = Reflect::get(&out_files, &JsValue::from_str("/work/main.wasm"))?;
            Reflect::set(&compile_res, &JsValue::from_str("wasm"), &wasm)?;
        } else if ok && meta.mode == "objects" {
            let mut obj_keys: Vec<String> = Vec::new();
            let keys = Object::keys(&out_files);
            for i in 0..keys.length() {
                if let Some(k) = keys.get(i).as_string() {
                    if k.ends_with(".o") {
                        obj_keys.push(k);
                    }
                }
            }
            obj_keys.sort();
            let objs = Array::new();
            for k in obj_keys {
                let bytes = Reflect::get(&out_files, &JsValue::from_str(&k))?;
                objs.push(&bytes);
            }
            Reflect::set(&compile_res, &JsValue::from_str("objects"), &objs)?;
        }

        Ok(compile_res.into())
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_frontmatter() {
        assert!(has_frontmatter("---\n[dependencies]\n---\nfn main() {}"));
        assert!(has_frontmatter("#!/usr/bin/env cargo\n---\n---\nfn main() {}"));
        assert!(!has_frontmatter("#![allow(dead_code)]\n---\nfn main() {}"));
        assert!(!has_frontmatter("fn main() {}"));
    }
}
