use std::collections::BTreeMap;
use std::rc::Rc;
use std::sync::OnceLock;

use js_sys::Reflect;
use serde::{Deserialize, Serialize};
use wasm_bindgen::prelude::*;
use worker::{Context, Env};

use crate::cache::{cached_build, cached_deps, cached_resolve, store_build};
use crate::cargo::build::{
    ExternEntry, JsProcMacroModule, ProcMacroModule, UnitReport, RUSTC_ID,
};
use crate::cargo::crate_file::snippet_manifest;
use crate::events::{CacheWhat, Emit, RunEvent, State, StepName};
use crate::hash::sha256_str;
use crate::pack;
use crate::rpc::{
    from_js_value, js_bytes_map, js_bytes_vec, js_err_string, js_opt_bytes_vec, now_ms, rpc_call,
    to_js_value,
};
use crate::runner::{run_program, OutputLine, RunOptions, RUNTIME_SOURCE};

/// Bump when `Build`, or how a snippet is compiled, changes: builds are cached by key.
const BUILD_FORMAT: u32 = 1;

fn runtime_id() -> &'static str {
    static ID: OnceLock<String> = OnceLock::new();
    ID.get_or_init(|| sha256_str(RUNTIME_SOURCE))
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlaygroundRequest {
    pub code: String,
    #[serde(default)]
    pub edition: Option<String>,
    #[serde(default)]
    pub opt_level: Option<String>,
    #[serde(default)]
    pub pipeline: Option<String>,
    #[serde(default)]
    pub check: Option<bool>,
    #[serde(default)]
    pub args: Option<Vec<String>>,
    #[serde(default)]
    pub stdin: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StageResult {
    pub ok: bool,
    pub diagnostics: String,
    pub ms: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cached: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DepsStageResult {
    pub ok: bool,
    pub diagnostics: String,
    pub ms: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cached: Option<bool>,
    pub units: Vec<UnitReport>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CompileStageResult {
    pub ok: bool,
    pub diagnostics: String,
    pub ms: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cached: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memory: Option<f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RunStageResult {
    pub output: Vec<OutputLine>,
    pub exit_code: Option<i32>,
    pub ms: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlaygroundResult {
    pub stage: String, // "deps" | "compile" | "link" | "run"
    #[serde(skip_serializing_if = "Option::is_none")]
    pub deps: Option<DepsStageResult>,
    pub compile: CompileStageResult,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub link: Option<StageResult>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub run: Option<RunStageResult>,
}

/// What compiling, and linking unless it only checked, came to (cached in R2).
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Build {
    compile: CompileStageResult,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    link: Option<StageResult>,
    #[serde(default, skip_serializing_if = "Option::is_none", with = "pack::opt_bytes")]
    wasm: Option<Vec<u8>>,
}

struct BuiltDeps {
    files: BTreeMap<String, Vec<u8>>,
    paged: BTreeMap<String, Vec<u8>>,
    externs: Vec<ExternEntry>,
    proc_macros: BTreeMap<String, ProcMacroModule>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct JsBuiltDeps<'a> {
    #[serde(with = "js_bytes_map")]
    files: &'a BTreeMap<String, Vec<u8>>,
    #[serde(with = "js_bytes_map")]
    paged: &'a BTreeMap<String, Vec<u8>>,
    externs: &'a [ExternEntry],
    proc_macros: BTreeMap<&'a str, JsProcMacroModule<'a>>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct JsCompileReq<'a> {
    code: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    edition: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    opt_level: Option<&'a str>,
    mode: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    deps: Option<JsBuiltDeps<'a>>,
}

#[derive(Deserialize)]
struct CompileOut {
    ok: bool,
    #[serde(default, with = "serde_bytes")]
    wasm: Option<Vec<u8>>,
    #[serde(default, with = "js_opt_bytes_vec")]
    objects: Option<Vec<Vec<u8>>>,
    #[serde(default)]
    diagnostics: String,
    #[serde(default)]
    memory: Option<f64>,
}

#[derive(Serialize)]
struct JsLinkReq<'a> {
    #[serde(with = "js_bytes_vec")]
    objects: &'a Vec<Vec<u8>>,
}

#[derive(Deserialize)]
struct LinkOut {
    ok: bool,
    #[serde(default, with = "serde_bytes")]
    wasm: Option<Vec<u8>>,
    #[serde(default)]
    diagnostics: String,
}

async fn call_compile(
    compiler: &JsValue,
    code: &str,
    edition: Option<&str>,
    opt_level: Option<&str>,
    mode: &str,
    deps: Option<&BuiltDeps>,
) -> Result<CompileOut, String> {
    let js_req = to_js_value(&JsCompileReq {
        code,
        edition,
        opt_level,
        mode,
        deps: deps.map(|d| JsBuiltDeps {
            files: &d.files,
            paged: &d.paged,
            externs: &d.externs,
            proc_macros: d
                .proc_macros
                .iter()
                .map(|(k, v)| (k.as_str(), JsProcMacroModule::from(v)))
                .collect(),
        }),
    })?;
    let res = rpc_call(compiler, "compile", &[js_req])
        .await
        .map_err(|e| format!("the compiler Worker: {}", js_err_string(e)))?;
    from_js_value(res)
}

async fn call_link(linker: &JsValue, objects: &Vec<Vec<u8>>) -> Result<LinkOut, String> {
    let js_req = to_js_value(&JsLinkReq { objects })?;
    let res = rpc_call(linker, "link", &[js_req])
        .await
        .map_err(|e| format!("the linker Worker: {}", js_err_string(e)))?;
    from_js_value(res)
}

async fn run_step<T, F, Fut>(
    emit: &Emit,
    step_name: StepName,
    ok_of: impl FnOnce(&T) -> bool,
    work: F,
) -> Result<T, String>
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = Result<T, String>>,
{
    (emit)(RunEvent::Step {
        step: step_name,
        state: State::Start,
        ok: None,
        cached: None,
    });
    match work().await {
        Ok(res) => {
            let ok = ok_of(&res);
            (emit)(RunEvent::Step {
                step: step_name,
                state: State::End,
                ok: Some(ok),
                cached: None,
            });
            Ok(res)
        }
        Err(e) => {
            (emit)(RunEvent::Step {
                step: step_name,
                state: State::End,
                ok: Some(false),
                cached: None,
            });
            Err(e)
        }
    }
}

pub async fn compile_and_run(
    env: &Env,
    ctx: &Rc<Context>,
    request: PlaygroundRequest,
    emit: Emit,
) -> Result<PlaygroundResult, String> {
    let env_js: &JsValue = env.as_ref();
    let compiler = Reflect::get(env_js, &JsValue::from_str("COMPILER")).map_err(js_err_string)?;
    let linker = Reflect::get(env_js, &JsValue::from_str("LINKER")).map_err(js_err_string)?;
    let loader = Reflect::get(env_js, &JsValue::from_str("LOADER")).map_err(js_err_string)?;
    let bucket = Rc::new(env.bucket("ARTIFACTS").map_err(|e| e.to_string())?);

    let check = request.check.unwrap_or(false);
    let pipeline = request.pipeline.as_deref().unwrap_or("single");

    let mut t = now_ms();
    let mut deps_stage: Option<DepsStageResult> = None;
    let mut built_deps: Option<BuiltDeps> = None;
    let mut dep_objects: Vec<Vec<u8>> = Vec::new();
    let mut deps_id: Option<String> = None;

    let failed_deps = |diagnostics: String, start_t: f64| PlaygroundResult {
        stage: "deps".into(),
        deps: Some(DepsStageResult {
            ok: false,
            diagnostics,
            ms: now_ms() - start_t,
            cached: None,
            units: Vec::new(),
        }),
        compile: CompileStageResult {
            ok: false,
            diagnostics: String::new(),
            ms: 0.0,
            cached: None,
            memory: None,
        },
        link: None,
        run: None,
    };

    match snippet_manifest(&request.code) {
        Err(msg) => return Ok(failed_deps(format!("error: invalid manifest: {msg}"), t)),
        Ok(Some(manifest_deps)) if !manifest_deps.is_empty() => {
            let resolved = run_step(
                &emit,
                StepName::Resolve,
                |r: &Result<_, String>| r.is_ok(),
                || async {
                    let t0 = now_ms();
                    match cached_resolve(ctx, &bucket, &manifest_deps).await {
                        Ok((resolution, outcome)) => {
                            (emit)(RunEvent::Cache {
                                what: CacheWhat::Resolve,
                                id: None,
                                outcome,
                                ms: now_ms() - t0,
                            });
                            Ok(Ok(resolution))
                        }
                        Err(err) => Ok(Err(err)),
                    }
                },
            )
            .await?;
            let resolution = match resolved {
                Ok(r) => r,
                Err(err) => {
                    return Ok(failed_deps(
                        format!("error: failed to resolve dependencies: {err}"),
                        t,
                    ));
                }
            };
            let opt = request.opt_level.as_deref().unwrap_or("0");
            let (result, key) = run_step(
                &emit,
                StepName::Deps,
                |(r, _): &(crate::cargo::build::DepsResult, String)| r.ok,
                || cached_deps(env, ctx, &bucket, resolution, opt, emit.clone()),
            )
            .await?;
            let ds = DepsStageResult {
                ok: result.ok,
                diagnostics: result.diagnostics,
                ms: now_ms() - t,
                cached: None,
                units: result.units,
            };
            if !ds.ok {
                return Ok(PlaygroundResult {
                    stage: "deps".into(),
                    deps: Some(ds),
                    compile: CompileStageResult {
                        ok: false,
                        diagnostics: String::new(),
                        ms: 0.0,
                        cached: None,
                        memory: None,
                    },
                    link: None,
                    run: None,
                });
            }
            deps_stage = Some(ds);
            built_deps = Some(BuiltDeps {
                files: result.files,
                paged: result.paged,
                externs: result.externs,
                proc_macros: result.proc_macros,
            });
            dep_objects = result.objects;
            deps_id = Some(key);
        }
        Ok(_) => {}
    }

    let split = pipeline == "split" || built_deps.is_some();
    let mode = if check {
        "check"
    } else if split {
        "objects"
    } else {
        "link"
    };

    #[derive(Serialize)]
    struct BuildKey<'a> {
        format: u32,
        rustc: &'a str,
        runtime: &'a str,
        code: &'a str,
        #[serde(skip_serializing_if = "Option::is_none")]
        edition: Option<&'a str>,
        #[serde(rename = "optLevel", skip_serializing_if = "Option::is_none")]
        opt_level: Option<&'a str>,
        mode: &'a str,
        #[serde(skip_serializing_if = "Option::is_none")]
        deps: Option<&'a str>,
    }
    let key_json = serde_json::to_string(&BuildKey {
        format: BUILD_FORMAT,
        rustc: RUSTC_ID,
        runtime: runtime_id(),
        code: &request.code,
        edition: request.edition.as_deref(),
        opt_level: request.opt_level.as_deref(),
        mode,
        deps: deps_id.as_deref(),
    })
    .unwrap();
    let key = sha256_str(&key_json);

    t = now_ms();
    let (found, outcome) = cached_build::<Build>(ctx, &bucket, &key).await?;
    let lookup = now_ms() - t;
    (emit)(RunEvent::Cache {
        what: CacheWhat::Build,
        id: None,
        outcome,
        ms: lookup,
    });

    let build = if let Some(mut cached) = found {
        cached.compile.ms = lookup;
        cached.compile.cached = Some(true);
        (emit)(RunEvent::Step {
            step: StepName::Compile,
            state: State::Start,
            ok: None,
            cached: Some(true),
        });
        (emit)(RunEvent::Step {
            step: StepName::Compile,
            state: State::End,
            ok: Some(cached.compile.ok),
            cached: Some(true),
        });
        if let Some(ref mut link) = cached.link {
            link.ms = 0.0;
            link.cached = Some(true);
            (emit)(RunEvent::Step {
                step: StepName::Link,
                state: State::Start,
                ok: None,
                cached: Some(true),
            });
            (emit)(RunEvent::Step {
                step: StepName::Link,
                state: State::End,
                ok: Some(link.ok),
                cached: Some(true),
            });
        }
        cached
    } else {
        t = now_ms();
        let compiled = run_step(&emit, StepName::Compile, |c: &CompileOut| c.ok, || {
            call_compile(
                &compiler,
                &request.code,
                request.edition.as_deref(),
                request.opt_level.as_deref(),
                mode,
                built_deps.as_ref(),
            )
        })
        .await?;
        let compile = CompileStageResult {
            ok: compiled.ok,
            diagnostics: compiled.diagnostics,
            ms: now_ms() - t,
            cached: None,
            memory: compiled.memory,
        };
        let b = if !compile.ok || check || !split {
            Build {
                compile,
                link: None,
                wasm: compiled.wasm,
            }
        } else {
            let mut all_objects = compiled.objects.unwrap_or_default();
            all_objects.extend(dep_objects);
            t = now_ms();
            let linked = run_step(&emit, StepName::Link, |l: &LinkOut| l.ok, || {
                call_link(&linker, &all_objects)
            })
            .await?;
            Build {
                compile,
                link: Some(StageResult {
                    ok: linked.ok,
                    diagnostics: linked.diagnostics,
                    ms: now_ms() - t,
                    cached: None,
                }),
                wasm: linked.wasm,
            }
        };
        if !b.compile.diagnostics.contains("rustc ran out of memory") {
            store_build(ctx, &bucket, &key, &b);
        }
        b
    };

    if !build.compile.ok || check {
        return Ok(PlaygroundResult {
            stage: "compile".into(),
            deps: deps_stage,
            compile: build.compile,
            link: None,
            run: None,
        });
    }
    if let Some(ref link) = build.link {
        if !link.ok {
            return Ok(PlaygroundResult {
                stage: "link".into(),
                deps: deps_stage,
                compile: build.compile,
                link: build.link,
                run: None,
            });
        }
    }

    let wasm = build
        .wasm
        .ok_or_else(|| "missing compiled wasm".to_string())?;
    t = now_ms();
    let run_res = run_step(&emit, StepName::Run, |_| true, || {
        run_program(
            &loader,
            &wasm,
            RunOptions {
                args: request.args,
                stdin: request.stdin,
                ..Default::default()
            },
        )
    })
    .await?;

    Ok(PlaygroundResult {
        stage: "run".into(),
        deps: deps_stage,
        compile: build.compile,
        link: build.link,
        run: Some(RunStageResult {
            output: run_res.output,
            exit_code: run_res.exit_code,
            ms: now_ms() - t,
        }),
    })
}
