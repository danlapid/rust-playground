use std::panic::AssertUnwindSafe;
use std::rc::Rc;

use js_sys::{Promise, Reflect, Uint8Array};
use rust_playground::cache::{handle_cached_fetch, set_worker_exports};
use rust_playground::events::{ignore_emit, RunEvent};
use rust_playground::pipeline::{compile_and_run, PlaygroundRequest};
use rust_playground::rpc::{from_js_value, js_err_full, now_ms, to_js_value};
use rust_playground::runner::{run_program, RunOptions};
use serde::Deserialize;
use wasm_bindgen::prelude::*;
use worker::*;

fn main() {}

#[wasm_bindgen]
pub fn init_exports(exports: JsValue) {
    set_worker_exports(exports);
}

#[wasm_bindgen]
pub fn cached_fetch(request: JsValue, env: JsValue) -> Promise {
    wasm_bindgen_futures::future_to_promise(AssertUnwindSafe(handle_cached_fetch(request, env)))
}

#[derive(Default, Deserialize)]
struct TestRunOptions {
    #[serde(default)]
    args: Option<Vec<String>>,
    #[serde(default)]
    stdin: Option<String>,
}

/// Exposed for Vitest integration tests (`test/run.test.ts`, `test/link.test.ts`) to run
/// compiled wasm fixtures through the Rust `runner::run_program`.
#[wasm_bindgen]
pub fn playground_run_program(env: JsValue, wasm: Uint8Array, options: JsValue) -> Promise {
    wasm_bindgen_futures::future_to_promise(AssertUnwindSafe(async move {
        let loader = Reflect::get(&env, &JsValue::from_str("LOADER"))?;
        let parsed: TestRunOptions = if options.is_undefined() || options.is_null() {
            TestRunOptions::default()
        } else {
            from_js_value(options).map_err(|e| JsValue::from_str(&e))?
        };
        let res = run_program(
            &loader,
            &wasm.to_vec(),
            RunOptions {
                args: parsed.args,
                stdin: parsed.stdin,
                ..Default::default()
            },
        )
        .await
        .map_err(|e| JsValue::from_str(&e))?;
        to_js_value(&res).map_err(|e| JsValue::from_str(&e))
    }))
}

#[event(fetch)]
async fn fetch(mut req: Request, env: Env, ctx: Context) -> Result<Response> {
    match route(&mut req, env, ctx).await {
        Ok(res) => Ok(res),
        Err(e) => {
            let msg = format!("{e}");
            console_error!("{msg}");
            Response::error(msg, 500)
        }
    }
}

async fn route(req: &mut Request, env: Env, ctx: Context) -> Result<Response> {
    let url = req.url()?;
    if req.method() == Method::Post && url.path() == "/api/run" {
        let body_text = req.text().await?;
        let raw_json: serde_json::Value = match serde_json::from_str(&body_text) {
            Ok(v) => v,
            Err(_) => return Response::error("expected {\"code\": \"...\"}", 400),
        };
        if !raw_json.get("code").is_some_and(|v| v.is_string()) {
            return Response::error("expected {\"code\": \"...\"}", 400);
        }
        let body: PlaygroundRequest = serde_json::from_value(raw_json)
            .map_err(|e| Error::RustError(format!("invalid request: {e}")))?;

        let ctx = Rc::new(ctx);
        let accept = req.headers().get("accept")?.unwrap_or_default();
        if !accept.contains("application/x-ndjson") {
            let result = compile_and_run(&env, &ctx, body, ignore_emit())
                .await
                .map_err(Error::RustError)?;
            return Response::from_json(&result);
        }

        // Stream NDJSON progress events as they happen, then `{"type": "result", ...}` last.
        let transform = web_sys::TransformStream::new()
            .map_err(|e| Error::RustError(js_err_full(e)))?;
        let readable = transform.readable();
        let writer = transform
            .writable()
            .get_writer()
            .map_err(|e| Error::RustError(js_err_full(e)))?;

        let t0 = now_ms();
        let write_line = {
            let writer = writer.clone();
            move |mut line: String| {
                line.push('\n');
                let chunk = Uint8Array::from(line.as_bytes());
                let p = writer.write_with_chunk(&chunk);
                wasm_bindgen_futures::spawn_local(async move {
                    let _ = wasm_bindgen_futures::JsFuture::from(p).await;
                });
            }
        };

        let send_event = {
            let write_line = write_line.clone();
            Rc::new(move |event: RunEvent| {
                if let Ok(mut val) = serde_json::to_value(&event) {
                    if let Some(map) = val.as_object_mut() {
                        map.insert("t".to_string(), serde_json::json!(now_ms() - t0));
                    }
                    if let Ok(s) = serde_json::to_string(&val) {
                        write_line(s);
                    }
                }
            })
        };

        wasm_bindgen_futures::spawn_local(async move {
            match compile_and_run(&env, &ctx, body, send_event).await {
                Ok(result) => {
                    let payload = serde_json::json!({
                        "t": now_ms() - t0,
                        "type": "result",
                        "result": result,
                    });
                    if let Ok(s) = serde_json::to_string(&payload) {
                        write_line(s);
                    }
                }
                Err(msg) => {
                    console_error!("{msg}");
                    let payload = serde_json::json!({
                        "t": now_ms() - t0,
                        "type": "error",
                        "message": msg,
                    });
                    if let Ok(s) = serde_json::to_string(&payload) {
                        write_line(s);
                    }
                }
            }
            let _ = wasm_bindgen_futures::JsFuture::from(writer.close()).await;
        });

        let headers = Headers::new();
        headers.set("content-type", "application/x-ndjson; charset=utf-8")?;
        headers.set("cache-control", "no-store")?;
        return Ok(Response::from_body(ResponseBody::Stream(readable))?.with_headers(headers));
    }

    Response::error("not found", 404)
}
