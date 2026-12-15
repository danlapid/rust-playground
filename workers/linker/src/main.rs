use std::cell::RefCell;
use std::panic::AssertUnwindSafe;
use std::rc::Rc;

use js_sys::{Array, Function, Object, Promise, Reflect, Uint8Array};
use serde::Deserialize;
use wasm_bindgen::prelude::*;
use wasm_bindgen_futures::JsFuture;
use worker::*;

/// Where the sysroot lands in `node:fs`, through `find_additional_modules`.
const SYSROOT: &str = "/bundle/generated";

const LINK_JSON: &str = include_str!("generated/link.json");

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct LinkConfig {
    args: Vec<String>,
    rust_libs: Vec<String>,
}

fn main() {}

#[event(fetch)]
async fn fetch(_req: Request, _env: Env, _ctx: Context) -> Result<Response> {
    Response::error(
        "rust-playground linker: use the Linker entrypoint over RPC",
        404,
    )
}

fn build_link_args(config: &LinkConfig, inputs: &[String]) -> Vec<String> {
    let mut args = Vec::with_capacity(config.args.len() + inputs.len() + config.rust_libs.len() + 2);
    args.push("-o".to_string());
    args.push("/work/main.wasm".to_string());
    for arg in &config.args {
        match arg.as_str() {
            "{OBJECTS}" => args.extend(inputs.iter().cloned()),
            "{RUST_LIBS}" => args.extend(
                config
                    .rust_libs
                    .iter()
                    .map(|l| format!("{SYSROOT}/rust/{l}")),
            ),
            "{JS_SYMBOLS}" => args.push(format!("{SYSROOT}/js_symbols.stub")),
            other => args.push(other.replace("{EM_LIB}", &format!("{SYSROOT}/em"))),
        }
    }
    args
}

#[wasm_bindgen]
extern "C" {
    #[wasm_bindgen(js_namespace = WebAssembly, js_name = Instance)]
    type WasmInstance;

    #[wasm_bindgen(constructor, js_namespace = WebAssembly, js_class = "Instance")]
    fn new_wasm_instance(module: &JsValue, imports: &JsValue) -> WasmInstance;
}

/// Links `wasm32-unknown-emscripten` objects into a program with `wasm-ld`, the way `emcc` would.
#[wasm_bindgen]
pub fn linker_link(request: JsValue, create_lld: Function, lld_wasm: JsValue) -> Promise {
    wasm_bindgen_futures::future_to_promise(AssertUnwindSafe(linker_link_impl(
        request, create_lld, lld_wasm,
    )))
}

async fn linker_link_impl(
    request: JsValue,
    create_lld: Function,
    lld_wasm: JsValue,
) -> std::result::Result<JsValue, JsValue> {
    let config: LinkConfig = serde_json::from_str(LINK_JSON)
        .map_err(|e| JsValue::from_str(&format!("invalid link.json: {e}")))?;

    let objects_val = Reflect::get(&request, &JsValue::from_str("objects"))?;
    let objects = Array::from(&objects_val);

    let diagnostics: Rc<RefCell<Vec<String>>> = Rc::new(RefCell::new(Vec::new()));

    let diag_out = AssertUnwindSafe(diagnostics.clone());
    let print_cb = Closure::<dyn FnMut(String)>::new(move |text: String| {
        diag_out.borrow_mut().push(text);
    });
    let diag_err = AssertUnwindSafe(diagnostics.clone());
    let print_err_cb = Closure::<dyn FnMut(String)>::new(move |text: String| {
        diag_err.borrow_mut().push(text);
    });

    let wasm_module = lld_wasm;
    let instantiate_cb = Closure::<dyn FnMut(JsValue, Function) -> Object>::new(
        move |imports: JsValue, done: Function| {
            let instance = WasmInstance::new_wasm_instance(&wasm_module, &imports);
            let _ = done.call1(&JsValue::NULL, &instance.into());
            Object::new()
        },
    );

    let opts = Object::new();
    Reflect::set(&opts, &JsValue::from_str("thisProgram"), &JsValue::from_str("wasm-ld"))?;
    Reflect::set(&opts, &JsValue::from_str("print"), print_cb.as_ref())?;
    Reflect::set(&opts, &JsValue::from_str("printErr"), print_err_cb.as_ref())?;
    Reflect::set(&opts, &JsValue::from_str("instantiateWasm"), instantiate_cb.as_ref())?;

    let promise: Promise = create_lld.call1(&JsValue::NULL, &opts)?.dyn_into()?;
    let lld = JsFuture::from(promise).await?;

    let fs = Reflect::get(&lld, &JsValue::from_str("FS"))?;
    let nodefs = Reflect::get(&lld, &JsValue::from_str("NODEFS"))?;

    // workerd reports /bundle directories as 0444 (no search bit), which emscripten's
    // permission checks reject. Everything here is ours, so skip the checks.
    Reflect::set(&fs, &JsValue::from_str("ignorePermissions"), &JsValue::TRUE)?;

    let mkdir: Function = Reflect::get(&fs, &JsValue::from_str("mkdir"))?.dyn_into()?;
    let mount: Function = Reflect::get(&fs, &JsValue::from_str("mount"))?.dyn_into()?;
    let write_file: Function = Reflect::get(&fs, &JsValue::from_str("writeFile"))?.dyn_into()?;
    let read_file: Function = Reflect::get(&fs, &JsValue::from_str("readFile"))?.dyn_into()?;

    mkdir.call1(&fs, &JsValue::from_str("/bundle"))?;
    let mount_opts = Object::new();
    Reflect::set(&mount_opts, &JsValue::from_str("root"), &JsValue::from_str("/bundle"))?;
    mount.call3(&fs, &nodefs, &mount_opts, &JsValue::from_str("/bundle"))?;
    mkdir.call1(&fs, &JsValue::from_str("/work"))?;

    let mut inputs = Vec::with_capacity(objects.length() as usize);
    for i in 0..objects.length() {
        let bytes = objects.get(i);
        let path = format!("/work/{i}.o");
        write_file.call2(&fs, &JsValue::from_str(&path), &bytes)?;
        inputs.push(path);
    }

    let args = build_link_args(&config, &inputs);
    let js_args = Array::new();
    for a in &args {
        js_args.push(&JsValue::from_str(a));
    }

    let call_main: Function = Reflect::get(&lld, &JsValue::from_str("callMain"))?.dyn_into()?;
    let code = match call_main.call1(&lld, &js_args) {
        Ok(v) => v.as_f64().unwrap_or(1.0) as i32,
        Err(e) => {
            let msg = js_sys::JsString::from(e).as_string().unwrap_or_else(|| "link error".into());
            diagnostics.borrow_mut().push(msg);
            1
        }
    };

    let ok = code == 0;
    let result = Object::new();
    Reflect::set(&result, &JsValue::from_str("ok"), &JsValue::from_bool(ok))?;
    if ok {
        let wasm_bytes: Uint8Array = read_file
            .call1(&fs, &JsValue::from_str("/work/main.wasm"))?
            .dyn_into()?;
        Reflect::set(&result, &JsValue::from_str("wasm"), &wasm_bytes)?;
    }
    let diag_str = diagnostics.borrow().join("\n");
    Reflect::set(&result, &JsValue::from_str("diagnostics"), &JsValue::from_str(&diag_str))?;

    // Keep closures alive through callMain (print/printErr may be invoked during callMain).
    drop(print_cb);
    drop(print_err_cb);
    drop(instantiate_cb);

    Ok(result.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_expected_link_args() {
        let config = LinkConfig {
            args: vec![
                "{JS_SYMBOLS}".into(),
                "{OBJECTS}".into(),
                "{RUST_LIBS}".into(),
                "{EM_LIB}/libc.a".into(),
            ],
            rust_libs: vec!["libstd.rlib".into(), "libcore.rlib".into()],
        };
        let inputs = vec!["/work/0.o".into(), "/work/1.o".into()];
        assert_eq!(
            build_link_args(&config, &inputs),
            vec![
                "-o",
                "/work/main.wasm",
                "/bundle/generated/js_symbols.stub",
                "/work/0.o",
                "/work/1.o",
                "/bundle/generated/rust/libstd.rlib",
                "/bundle/generated/rust/libcore.rlib",
                "/bundle/generated/em/libc.a",
            ]
        );
    }
}
