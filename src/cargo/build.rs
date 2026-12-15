// Builds resolved dependencies the way Cargo would: build scripts run as programs in a
// Dynamic Worker, libraries compile with rustc in the compiler Worker, and every unit is
// cached by a hash of everything that goes into it.

use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::Write;
use std::rc::Rc;

use async_lock::Semaphore;
use base64::Engine;
use flate2::write::DeflateEncoder;
use flate2::Compression;
use futures_util::future::{join_all, try_join_all, FutureExt, LocalBoxFuture, Shared};
use serde::{Deserialize, Serialize};
use wasm_bindgen::prelude::*;

use crate::cargo::ar::stub_rlib;
use crate::cargo::cfg::{TARGET, TARGET_CFG};
use crate::cargo::crate_file::{read_manifest, unpack_crate, CrateManifest, Files};
use crate::cargo::registry::{BlobCache, BoxFut, Registry};
use crate::cargo::resolve::{Edge, Package, Resolution};
use crate::events::{CacheWhat, Emit, Outcome, RunEvent, State, WorkerName};
use crate::hash::sha256_str;
use crate::pack;
use crate::rpc::{
    from_js_value, js_bytes_map, js_err_string, now_ms, rpc_call, sleep_ms, to_js_value,
};
use crate::runner::{run_program, ChildProcess, ChildResult, RunOptions};

/// Changes whenever compiled artifacts stop being reusable (std included).
pub const RUSTC_ID: &str =
    "rustc 1.98.1 (48a229cea 2026-09-01) wasm32-unknown-emscripten, std with posix_spawn and split metadata";

/// Where build scripts find rustc (`$RUSTC`), which they may run to probe it.
const RUSTC_PATH: &str = "/usr/bin/rustc";

/// What the proc-macro module exports to its Dynamic Worker (see `toolchain/proc-macro`).
const PROC_MACRO_EXPORTS: &[&str] = &["pm_alloc", "pm_count", "pm_output", "pm_run"];

/// How many crates compile at once.
const CONCURRENCY: usize = 4;

/// Bump when `DepsResult`, or how it's put together, changes: results are cached by key.
const DEPS_FORMAT: u32 = 2;

/// Page size for compressed metadata pages (matches `workers/compiler/src/paged.rs`).
const PAGE: usize = 16 * 1024;

const SHIM_SOURCE: &str = include_str!("../../toolchain/proc-macro/shim.rs");

/// Compresses crate metadata in 16 KiB raw-deflate pages (wire-compatible with
/// `workers/compiler/src/paged.rs`).
pub fn compress_pages(data: &[u8]) -> Vec<u8> {
    let mut pages = Vec::new();
    for chunk in data.chunks(PAGE) {
        let mut enc = DeflateEncoder::new(Vec::new(), Compression::new(6));
        enc.write_all(chunk).unwrap();
        pages.push(enc.finish().unwrap());
    }
    let header_len = 4 * (2 + pages.len() + 1);
    let total_pages: usize = pages.iter().map(|p| p.len()).sum();
    let mut out = Vec::with_capacity(header_len + total_pages);
    out.extend_from_slice(&(data.len() as u32).to_le_bytes());
    out.extend_from_slice(&(pages.len() as u32).to_le_bytes());
    let mut at = header_len as u32;
    for p in &pages {
        out.extend_from_slice(&at.to_le_bytes());
        at += p.len() as u32;
    }
    out.extend_from_slice(&at.to_le_bytes());
    for p in pages {
        out.extend_from_slice(&p);
    }
    out
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProcMacroModule {
    pub hash: String,
    #[serde(with = "pack::bytes")]
    pub wasm: Vec<u8>,
    pub count: i32,
}

/// JS-wire projection of `ProcMacroModule` using `serde_bytes` (`Uint8Array`).
#[derive(Serialize)]
pub struct JsProcMacroModule<'a> {
    pub hash: &'a str,
    #[serde(with = "serde_bytes")]
    pub wasm: &'a [u8],
    pub count: i32,
}

impl<'a> From<&'a ProcMacroModule> for JsProcMacroModule<'a> {
    fn from(m: &'a ProcMacroModule) -> Self {
        Self {
            hash: &m.hash,
            wasm: &m.wasm,
            count: m.count,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UnitReport {
    pub id: String,
    pub cached: bool,
    pub start: f64,
    pub ms: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub proc_macro: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub build_script: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExternEntry {
    pub name: String,
    pub path: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DepsResult {
    pub ok: bool,
    pub diagnostics: String,
    pub externs: Vec<ExternEntry>,
    #[serde(with = "pack::bytes_map")]
    pub files: BTreeMap<String, Vec<u8>>,
    #[serde(with = "pack::bytes_map")]
    pub paged: BTreeMap<String, Vec<u8>>,
    #[serde(with = "pack::bytes_vec")]
    pub objects: Vec<Vec<u8>>,
    pub proc_macros: BTreeMap<String, ProcMacroModule>,
    pub units: Vec<UnitReport>,
}

/// A unit's artifacts, as cached once it's built (wire-compatible with R2).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum CachedUnit {
    ProcMacro {
        #[serde(rename = "libName")]
        lib_name: String,
        #[serde(rename = "buildScript", skip_serializing_if = "Option::is_none")]
        build_script: Option<bool>,
        #[serde(with = "pack::bytes")]
        rmeta: Vec<u8>,
        #[serde(with = "pack::bytes")]
        wasm: Vec<u8>,
        count: i32,
    },
    Lib {
        #[serde(rename = "libName")]
        lib_name: String,
        #[serde(rename = "buildScript", skip_serializing_if = "Option::is_none")]
        build_script: Option<bool>,
        #[serde(with = "pack::bytes")]
        pages: Vec<u8>,
        #[serde(with = "pack::bytes")]
        rlib: Vec<u8>,
    },
}

#[derive(Deserialize)]
struct UnitMetaJson {
    #[serde(rename = "libName")]
    lib_name: String,
    #[serde(rename = "procMacro")]
    proc_macro: Option<ProcMacroMeta>,
    #[serde(rename = "buildScript")]
    build_script: Option<bool>,
}

#[derive(Deserialize)]
struct ProcMacroMeta {
    count: i32,
}

/// Reads a built unit's artifacts from R2, if it was built before.
pub async fn read_unit(cache: &dyn BlobCache, hash: &str) -> Result<Option<CachedUnit>, String> {
    let Some(meta_bytes) = cache.get(&format!("units/{hash}.json")).await? else {
        return Ok(None);
    };
    let meta: UnitMetaJson =
        serde_json::from_slice(&meta_bytes).map_err(|e| format!("invalid unit meta: {e}"))?;
    if let Some(pm) = meta.proc_macro {
        let rmeta_key = format!("units/{hash}.rmeta");
        let wasm_key = format!("units/{hash}.wasm");
        let (rmeta, wasm) =
            futures_util::future::try_join(cache.get(&rmeta_key), cache.get(&wasm_key)).await?;
        Ok(match (rmeta, wasm) {
            (Some(rmeta), Some(wasm)) => Some(CachedUnit::ProcMacro {
                lib_name: meta.lib_name,
                build_script: meta.build_script,
                rmeta,
                wasm,
                count: pm.count,
            }),
            _ => None,
        })
    } else {
        let pages_key = format!("units/{hash}.pages");
        let rlib_key = format!("units/{hash}.rlib");
        let (pages, rlib) =
            futures_util::future::try_join(cache.get(&pages_key), cache.get(&rlib_key)).await?;
        Ok(match (pages, rlib) {
            (Some(pages), Some(rlib)) => Some(CachedUnit::Lib {
                lib_name: meta.lib_name,
                build_script: meta.build_script,
                pages,
                rlib,
            }),
            _ => None,
        })
    }
}

/// Computes every package's unit hash (wire-identical to existing R2 keys).
pub fn compute_unit_hashes(resolution: &Resolution, opt_level: &str) -> HashMap<String, String> {
    let mut cache = HashMap::new();
    fn hash_of(
        id: &str,
        resolution: &Resolution,
        opt_level: &str,
        cache: &mut HashMap<String, String>,
    ) -> String {
        if let Some(h) = cache.get(id) {
            return h.clone();
        }
        let pkg = &resolution.packages[id];
        let mut deps: Vec<[String; 3]> = pkg
            .deps
            .iter()
            .map(|e| {
                let dh = hash_of(&e.id, resolution, opt_level, cache);
                [e.name.clone(), e.kind.clone(), dh]
            })
            .collect();
        deps.sort_by(|a, b| {
            format!("{},{},{}", a[0], a[1], a[2]).cmp(&format!("{},{},{}", b[0], b[1], b[2]))
        });
        #[derive(Serialize)]
        struct UnitHashKey<'a> {
            rustc: &'a str,
            id: &'a str,
            features: &'a [String],
            #[serde(rename = "optLevel")]
            opt_level: &'a str,
            deps: &'a [[String; 3]],
        }
        let json = serde_json::to_string(&UnitHashKey {
            rustc: RUSTC_ID,
            id,
            features: &pkg.features,
            opt_level,
            deps: &deps,
        })
        .unwrap();
        let h = sha256_str(&json)[..16].to_string();
        cache.insert(id.to_string(), h.clone());
        h
    }
    for id in resolution.packages.keys() {
        hash_of(id, resolution, opt_level, &mut cache);
    }
    cache
}

/// A key for what `build_dependencies` returns for a resolution.
pub fn deps_key(resolution: &Resolution, opt_level: &str) -> String {
    let hashes = compute_unit_hashes(resolution, opt_level);
    let roots: Vec<(String, bool, String)> = resolution
        .root
        .iter()
        .map(|e| (e.name.clone(), e.renamed, hashes[&e.id].clone()))
        .collect();
    #[derive(Serialize)]
    struct DepsKeyPayload {
        format: u32,
        roots: Vec<(String, bool, String)>,
    }
    let json = serde_json::to_string(&DepsKeyPayload {
        format: DEPS_FORMAT,
        roots,
    })
    .unwrap();
    sha256_str(&json)[..32].to_string()
}

fn feature_cfgs(features: &[String]) -> Vec<String> {
    let mut out = Vec::with_capacity(features.len() * 2);
    for f in features {
        out.push("--cfg".to_string());
        out.push(format!("feature=\"{f}\""));
    }
    out
}

/// Environment Cargo gives build scripts, beyond the package's own.
fn build_script_env(
    pkg: &Package,
    manifest: &CrateManifest,
    dir: &str,
    out_dir: &str,
    opt_level: &str,
) -> BTreeMap<String, String> {
    let mut cfgs: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for &(name, value) in TARGET_CFG {
        let key = format!("CARGO_CFG_{}", name.to_ascii_uppercase());
        let entry = cfgs.entry(key).or_default();
        if let Some(v) = value {
            entry.push(v.to_string());
        }
    }
    let mut env = manifest.env.clone();
    for (k, v) in cfgs {
        env.insert(k, v.join(","));
    }
    for f in &pkg.features {
        env.insert(
            format!("CARGO_FEATURE_{}", f.to_ascii_uppercase().replace('-', "_")),
            "1".to_string(),
        );
    }
    if let Some(ref links) = manifest.links {
        env.insert("CARGO_MANIFEST_LINKS".into(), links.clone());
    }
    env.insert("CARGO_MANIFEST_DIR".into(), dir.into());
    env.insert("CARGO_MANIFEST_PATH".into(), format!("{dir}/Cargo.toml"));
    env.insert("CARGO".into(), "/usr/bin/cargo".into());
    env.insert("RUSTC".into(), RUSTC_PATH.into());
    env.insert("RUSTDOC".into(), "/usr/bin/rustdoc".into());
    env.insert("CARGO_ENCODED_RUSTFLAGS".into(), String::new());
    env.insert("OUT_DIR".into(), out_dir.into());
    env.insert("TARGET".into(), TARGET.into());
    env.insert("HOST".into(), TARGET.into());
    env.insert("NUM_JOBS".into(), "1".into());
    env.insert("OPT_LEVEL".into(), opt_level.into());
    env.insert(
        "DEBUG".into(),
        if opt_level == "0" { "true" } else { "false" }.into(),
    );
    env.insert(
        "PROFILE".into(),
        if opt_level == "0" { "debug" } else { "release" }.into(),
    );
    env
}

#[derive(Debug, Clone)]
struct BuildScriptOutput {
    cfgs: Vec<String>,
    env: BTreeMap<String, String>,
    out_files: Files,
    warnings: Vec<String>,
}

/// Parses `cargo:` and `cargo::` directives.
fn parse_directives(stdout: &[String]) -> BuildScriptOutput {
    let mut cfgs = Vec::new();
    let mut env = BTreeMap::new();
    let mut warnings = Vec::new();
    for line in stdout {
        let rest = if let Some(r) = line.strip_prefix("cargo::") {
            r
        } else if let Some(r) = line.strip_prefix("cargo:") {
            r
        } else {
            continue;
        };
        let Some((key, value)) = rest.split_once('=') else {
            continue;
        };
        if !key.chars().all(|c| c.is_ascii_lowercase() || c == '-') || key.is_empty() {
            continue;
        }
        match key {
            "rustc-cfg" => cfgs.push(value.to_string()),
            "rustc-env" => {
                if let Some((ek, ev)) = value.split_once('=') {
                    if !ek.is_empty() {
                        env.insert(ek.to_string(), ev.to_string());
                    }
                }
            }
            "warning" => warnings.push(value.to_string()),
            _ => {}
        }
    }
    BuildScriptOutput {
        cfgs,
        env,
        out_files: BTreeMap::new(),
        warnings,
    }
}

#[derive(Serialize, Deserialize)]
struct CachedBuildScriptJson {
    cfgs: Vec<String>,
    env: BTreeMap<String, String>,
    warnings: Vec<String>,
    #[serde(rename = "outFiles")]
    out_files: BTreeMap<String, String>,
}

#[derive(Clone)]
struct BuiltUnit {
    pkg: Package,
    lib_name: String,
    rmeta: String,
    rlib: Option<String>,
    metadata: Files,
    paged: Files,
    objects: Files,
    proc_macros: BTreeMap<String, ProcMacroModule>,
}

#[derive(Debug, Clone)]
enum BuildError {
    Build(String),
    Fatal(String),
}

type ReadUnitFn =
    Rc<dyn Fn(String) -> LocalBoxFuture<'static, Result<(Option<CachedUnit>, Outcome), String>>>;

pub struct BuildOptions {
    pub opt_level: String,
    pub cache: Option<Rc<dyn BlobCache>>,
    pub read_unit: Option<ReadUnitFn>,
    pub emit: Emit,
}

struct RustcReq {
    args: Vec<String>,
    env: BTreeMap<String, String>,
    stdin: Option<Vec<u8>>,
    files: BTreeMap<String, Vec<u8>>,
    paged: BTreeMap<String, Vec<u8>>,
    proc_macros: BTreeMap<String, ProcMacroModule>,
    link: bool,
    collect: Vec<String>,
    cwd: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct JsRustcReq<'a> {
    args: &'a [String],
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    env: &'a BTreeMap<String, String>,
    #[serde(skip_serializing_if = "Option::is_none", with = "serde_bytes")]
    stdin: Option<&'a [u8]>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty", with = "js_bytes_map")]
    files: &'a BTreeMap<String, Vec<u8>>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty", with = "js_bytes_map")]
    paged: &'a BTreeMap<String, Vec<u8>>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    proc_macros: BTreeMap<&'a str, JsProcMacroModule<'a>>,
    link: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    collect: &'a Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cwd: Option<&'a String>,
}

#[derive(Deserialize)]
struct RustcRes {
    code: i32,
    #[serde(default)]
    diagnostics: String,
    #[serde(default, with = "serde_bytes")]
    stdout: Vec<u8>,
    #[serde(default, with = "serde_bytes")]
    stderr: Vec<u8>,
    #[serde(default, with = "js_bytes_map")]
    files: BTreeMap<String, Vec<u8>>,
}

async fn call_compiler_rustc(compiler: &JsValue, req: RustcReq) -> Result<RustcRes, String> {
    let pm = req
        .proc_macros
        .iter()
        .map(|(k, v)| (k.as_str(), JsProcMacroModule::from(v)))
        .collect();
    let js_req = to_js_value(&JsRustcReq {
        args: &req.args,
        env: &req.env,
        stdin: req.stdin.as_deref(),
        files: &req.files,
        paged: &req.paged,
        proc_macros: pm,
        link: req.link,
        collect: &req.collect,
        cwd: req.cwd.as_ref(),
    })?;
    let res = rpc_call(compiler, "rustc", &[js_req])
        .await
        .map_err(js_err_string)?;
    from_js_value(res)
}

async fn call_compiler_proc_macro_count(
    compiler: &JsValue,
    hash: &str,
    wasm: &[u8],
) -> Result<i32, String> {
    #[derive(Serialize)]
    struct CountReq<'a> {
        hash: &'a str,
        #[serde(with = "serde_bytes")]
        wasm: &'a [u8],
    }
    let js_req = to_js_value(&CountReq { hash, wasm })?;
    let res = rpc_call(compiler, "procMacroCount", &[js_req])
        .await
        .map_err(js_err_string)?;
    Ok(res.as_f64().unwrap_or(0.0) as i32)
}

type SharedUnitFut = Shared<LocalBoxFuture<'static, Result<Rc<BuiltUnit>, BuildError>>>;

struct BuildContext {
    compiler: JsValue,
    loader: JsValue,
    registry: Rc<dyn Registry>,
    resolution: Resolution,
    hashes: HashMap<String, String>,
    opt_level: String,
    cache: Option<Rc<dyn BlobCache>>,
    read_unit: Option<ReadUnitFn>,
    emit: Emit,
    limit: Semaphore,
    t0: f64,
    units: RefCell<HashMap<String, SharedUnitFut>>,
    reports: RefCell<Vec<UnitReport>>,
    warnings: RefCell<Vec<String>>,
    started: RefCell<HashSet<String>>,
}

impl BuildContext {
    async fn working<T, F, Fut>(
        &self,
        pkg: &Package,
        worker: WorkerName,
        what: String,
        work: F,
    ) -> Result<T, BuildError>
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = Result<T, BuildError>>,
    {
        (self.emit)(RunEvent::Work {
            id: pkg.id.clone(),
            worker,
            what: what.clone(),
            state: State::Start,
            ok: None,
        });
        match work().await {
            Ok(v) => {
                (self.emit)(RunEvent::Work {
                    id: pkg.id.clone(),
                    worker,
                    what,
                    state: State::End,
                    ok: Some(true),
                });
                Ok(v)
            }
            Err(e) => {
                (self.emit)(RunEvent::Work {
                    id: pkg.id.clone(),
                    worker,
                    what,
                    state: State::End,
                    ok: Some(false),
                });
                Err(e)
            }
        }
    }

    async fn rustc(&self, pkg: &Package, req: RustcReq, what: &str) -> Result<RustcRes, BuildError> {
        let _permit = self.limit.acquire().await;
        let result = self
            .working(pkg, WorkerName::Compiler, format!("compile {what}"), || async {
                call_compiler_rustc(&self.compiler, req)
                    .await
                    .map_err(BuildError::Fatal)
            })
            .await?;
        if result.code != 0 {
            return Err(BuildError::Build(format!(
                "error: failed to compile {what} of `{} v{}`\n\n{}",
                pkg.name, pkg.version, result.diagnostics
            )));
        }
        Ok(result)
    }

    fn extern_name(edge: &Edge, unit: &BuiltUnit) -> String {
        if edge.renamed {
            edge.name.replace('-', "_")
        } else {
            unit.lib_name.clone()
        }
    }

    fn externs(pkg: &Package, deps: &[Rc<BuiltUnit>], kind: &str, link: bool) -> Vec<String> {
        let mut out = Vec::new();
        for e in pkg.deps.iter().filter(|e| e.kind == kind) {
            let dep = deps.iter().find(|d| d.pkg.id == e.id).unwrap();
            let name = Self::extern_name(e, dep);
            out.push(format!("--extern={name}={}", dep.rmeta));
            if link {
                if let Some(ref rlib) = dep.rlib {
                    out.push(format!("--extern={name}={rlib}"));
                }
            }
        }
        out
    }

    async fn run_build_script(
        self: &Rc<Self>,
        pkg: &Package,
        manifest: &CrateManifest,
        src: &Files,
        dir: &str,
        deps: &[Rc<BuiltUnit>],
        hash: &str,
    ) -> Result<BuildScriptOutput, BuildError> {
        let key = format!("build-out/{hash}.json");
        if let Some(ref cache) = self.cache {
            if let Some(cached) = cache.get(&key).await.map_err(BuildError::Fatal)? {
                let parsed: CachedBuildScriptJson =
                    serde_json::from_slice(&cached).map_err(|e| BuildError::Fatal(e.to_string()))?;
                let mut out_files = BTreeMap::new();
                for (p, b64) in parsed.out_files {
                    let bytes = base64::engine::general_purpose::STANDARD
                        .decode(&b64)
                        .map_err(|e| BuildError::Fatal(e.to_string()))?;
                    out_files.insert(p, bytes);
                }
                return Ok(BuildScriptOutput {
                    cfgs: parsed.cfgs,
                    env: parsed.env,
                    out_files,
                    warnings: parsed.warnings,
                });
            }
        }

        let build_deps: Vec<Rc<BuiltUnit>> = deps
            .iter()
            .filter(|d| pkg.deps.iter().any(|e| e.kind == "build" && e.id == d.pkg.id))
            .cloned()
            .collect();

        let build_path = manifest.build.as_deref().unwrap();
        let mut args = vec![
            format!("{dir}/{build_path}"),
            "--crate-name=build_script_build".into(),
            "--crate-type=bin".into(),
            format!("--edition={}", manifest.edition),
            "-Copt-level=0".into(),
            "--cap-lints=allow".into(),
        ];
        args.extend(feature_cfgs(&pkg.features));
        args.push("-L".into());
        args.push("dependency=/deps".into());
        args.extend(Self::externs(pkg, &build_deps, "build", true));
        args.push("-o".into());
        args.push("/out/build-script-build.wasm".into());

        let mut env_map = manifest.env.clone();
        env_map.insert("CARGO_MANIFEST_DIR".into(), dir.into());
        env_map.insert("CARGO_CRATE_NAME".into(), "build_script_build".into());

        let mut files = src.clone();
        let mut paged = BTreeMap::new();
        let mut proc_macros = BTreeMap::new();
        for d in &build_deps {
            files.extend(d.metadata.clone());
            files.extend(d.objects.clone());
            paged.extend(d.paged.clone());
            proc_macros.extend(d.proc_macros.clone());
        }

        let compiled = self
            .rustc(
                pkg,
                RustcReq {
                    args,
                    env: env_map,
                    stdin: None,
                    files,
                    paged,
                    proc_macros,
                    link: true,
                    collect: vec!["/out/build-script-build.wasm".into()],
                    cwd: None,
                },
                "the build script",
            )
            .await?;

        let out_dir = format!("/out/{}-{hash}", pkg.name);
        let mut run_files = src.clone();
        run_files.insert(format!("{out_dir}/.keep"), Vec::new());

        let ctx_spawn = self.clone();
        let pkg_spawn = pkg.clone();
        let spawn_files = run_files.clone();
        let spawn_fn: crate::runner::SpawnFn = Rc::new(move |child: ChildProcess| {
            let ctx = ctx_spawn.clone();
            let pkg = pkg_spawn.clone();
            let files = spawn_files.clone();
            Box::pin(async move {
                let what: String = format!("rustc {}", child.args.join(" "))
                    .chars()
                    .take(80)
                    .collect();
                let res = ctx
                    .working(&pkg, WorkerName::Compiler, what, || async {
                        call_compiler_rustc(
                            &ctx.compiler,
                            RustcReq {
                                args: child.args,
                                env: child.env,
                                stdin: Some(child.stdin),
                                files,
                                paged: BTreeMap::new(),
                                proc_macros: BTreeMap::new(),
                                link: false,
                                collect: Vec::new(),
                                cwd: Some(child.cwd),
                            },
                        )
                        .await
                        .map_err(BuildError::Fatal)
                    })
                    .await
                    .map_err(|e| match e {
                        BuildError::Build(m) | BuildError::Fatal(m) => m,
                    })?;
                Ok(ChildResult {
                    status: res.code,
                    stdout: res.stdout,
                    stderr: res.stderr,
                })
            })
        });

        let wasm = compiled
            .files
            .get("/out/build-script-build.wasm")
            .ok_or_else(|| BuildError::Build("build script did not produce wasm".into()))?;
        let run = self
            .working(
                pkg,
                WorkerName::Dynamic,
                "run the build script".into(),
                || async {
                    run_program(
                        &self.loader,
                        wasm,
                        RunOptions {
                            env: Some(build_script_env(pkg, manifest, dir, &out_dir, &self.opt_level)),
                            files: Some(run_files),
                            cwd: Some(dir.into()),
                            collect: Some(vec![out_dir.clone()]),
                            programs: Some(vec![RUSTC_PATH.into()]),
                            spawn: Some(spawn_fn),
                            ..Default::default()
                        },
                    )
                    .await
                    .map_err(BuildError::Fatal)
                },
            )
            .await?;

        let stdout: Vec<String> = run
            .output
            .iter()
            .filter(|o| o.stream == "stdout")
            .map(|o| o.text.clone())
            .collect();
        if run.exit_code != Some(0) {
            let log = run
                .output
                .iter()
                .map(|o| o.text.as_str())
                .collect::<Vec<_>>()
                .join("\n");
            return Err(BuildError::Build(format!(
                "error: failed to run the build script of `{} v{}` (exit code {:?})\n\n{log}",
                pkg.name, pkg.version, run.exit_code
            )));
        }
        let mut out_files = run.files;
        out_files.remove(&format!("{out_dir}/.keep"));
        let mut parsed = parse_directives(&stdout);
        parsed.out_files = out_files;

        if let Some(ref cache) = self.cache {
            let b64_files: BTreeMap<String, String> = parsed
                .out_files
                .iter()
                .map(|(p, b)| (p.clone(), base64::engine::general_purpose::STANDARD.encode(b)))
                .collect();
            let payload = serde_json::to_vec(&CachedBuildScriptJson {
                cfgs: parsed.cfgs.clone(),
                env: parsed.env.clone(),
                warnings: parsed.warnings.clone(),
                out_files: b64_files,
            })
            .unwrap();
            cache.put(&key, &payload).await.map_err(BuildError::Fatal)?;
        }

        Ok(parsed)
    }

    async fn link_proc_macro(
        &self,
        pkg: &Package,
        hash: &str,
        objects: &[String],
        mut files: Files,
    ) -> Result<ProcMacroModule, BuildError> {
        let rlibs: Vec<String> = files
            .keys()
            .filter(|f| f.ends_with(".rlib"))
            .cloned()
            .collect();
        let out = format!("/out/pm/{}-{hash}.wasm", pkg.name);
        let mut args = vec![
            "/pm/shim.rs".into(),
            "--crate-name=proc_macro_module".into(),
            "--crate-type=bin".into(),
            "--edition=2024".into(),
            format!("-Copt-level={}", self.opt_level),
        ];
        for o in objects {
            args.push(format!("-Clink-arg={o}"));
        }
        for r in &rlibs {
            args.push(format!("-Clink-arg={r}"));
        }
        for e in PROC_MACRO_EXPORTS {
            args.push(format!("-Clink-arg=--export={e}"));
        }
        args.push("-o".into());
        args.push(out.clone());
        files.insert("/pm/shim.rs".into(), SHIM_SOURCE.as_bytes().to_vec());

        let linked = self
            .rustc(
                pkg,
                RustcReq {
                    args,
                    env: BTreeMap::new(),
                    stdin: None,
                    files,
                    paged: BTreeMap::new(),
                    proc_macros: BTreeMap::new(),
                    link: true,
                    collect: vec![out.clone()],
                    cwd: None,
                },
                "the proc-macro module",
            )
            .await?;

        let wasm = linked
            .files
            .get(&out)
            .cloned()
            .ok_or_else(|| BuildError::Build(format!("missing linked proc-macro {out}")))?;
        let count = call_compiler_proc_macro_count(&self.compiler, hash, &wasm)
            .await
            .map_err(BuildError::Fatal)?;
        Ok(ProcMacroModule {
            hash: hash.to_string(),
            wasm,
            count,
        })
    }

    fn unit(self: &Rc<Self>, id: &str) -> SharedUnitFut {
        if let Some(existing) = self.units.borrow().get(id) {
            return existing.clone();
        }
        let ctx = self.clone();
        let id_owned = id.to_string();
        let fut: LocalBoxFuture<'static, Result<Rc<BuiltUnit>, BuildError>> =
            Box::pin(async move {
                let res = ctx.build_unit(&id_owned).await;
                if res.is_err() && ctx.started.borrow().contains(&id_owned) {
                    (ctx.emit)(RunEvent::Unit {
                        id: id_owned.clone(),
                        state: State::End,
                        ok: Some(false),
                        cached: None,
                        proc_macro: None,
                        build_script: None,
                    });
                }
                res
            });
        let shared = fut.shared();
        self.units
            .borrow_mut()
            .insert(id.to_string(), shared.clone());
        shared
    }

    async fn build_unit(self: &Rc<Self>, id: &str) -> Result<Rc<BuiltUnit>, BuildError> {
        let pkg = self.resolution.packages[id].clone();
        let hash = self.hashes[id].clone();

        // Read from cache while dependencies build.
        let lookup = now_ms();
        let cache_fut: LocalBoxFuture<'static, Result<(Option<CachedUnit>, Outcome), String>> =
            if let Some(ref read_fn) = self.read_unit {
                read_fn(hash.clone())
            } else if let Some(ref cache) = self.cache {
                let c = cache.clone();
                let h = hash.clone();
                Box::pin(async move {
                    let u = read_unit(c.as_ref(), &h).await?;
                    let outcome = if u.is_some() {
                        Outcome::R2
                    } else {
                        Outcome::Miss
                    };
                    Ok((u, outcome))
                })
            } else {
                Box::pin(async { Ok((None, Outcome::Miss)) })
            };
        let emit_cache = self.emit.clone();
        let pkg_id_cache = pkg.id.clone();
        let cached_shared = (async move {
            let found = cache_fut.await;
            if let Ok((_, outcome)) = &found {
                (emit_cache)(RunEvent::Cache {
                    what: CacheWhat::Unit,
                    id: Some(pkg_id_cache),
                    outcome: *outcome,
                    ms: now_ms() - lookup,
                });
            }
            found
        })
        .boxed_local()
        .shared();

        let cached_bg = cached_shared.clone();
        #[cfg(target_arch = "wasm32")]
        wasm_bindgen_futures::spawn_local(async move {
            let _ = cached_bg.await;
        });
        #[cfg(not(target_arch = "wasm32"))]
        let _ = cached_bg;

        let dep_ids: Vec<String> = {
            let mut seen = HashSet::new();
            pkg.deps
                .iter()
                .filter(|e| seen.insert(e.id.clone()))
                .map(|e| e.id.clone())
                .collect()
        };
        let deps = try_join_all(dep_ids.iter().map(|d| self.unit(d))).await?;
        let normal_deps: Vec<Rc<BuiltUnit>> = deps
            .iter()
            .filter(|d| pkg.deps.iter().any(|e| e.kind == "normal" && e.id == d.pkg.id))
            .cloned()
            .collect();

        let mut metadata: Files = BTreeMap::new();
        let mut paged: Files = BTreeMap::new();
        let mut objects: Files = BTreeMap::new();
        let mut proc_macros: BTreeMap<String, ProcMacroModule> = BTreeMap::new();
        for d in &normal_deps {
            metadata.extend(d.metadata.clone());
            paged.extend(d.paged.clone());
            objects.extend(d.objects.clone());
            proc_macros.extend(d.proc_macros.clone());
        }

        let start = now_ms();
        self.started.borrow_mut().insert(pkg.id.clone());
        (self.emit)(RunEvent::Unit {
            id: pkg.id.clone(),
            state: State::Start,
            ok: None,
            cached: None,
            proc_macro: None,
            build_script: None,
        });

        let (hit, _) = cached_shared.await.map_err(BuildError::Fatal)?;
        if let Some(hit) = hit {
            match hit {
                CachedUnit::ProcMacro {
                    lib_name,
                    build_script,
                    rmeta,
                    wasm,
                    count,
                } => {
                    self.reports.borrow_mut().push(UnitReport {
                        id: pkg.id.clone(),
                        cached: true,
                        start: start - self.t0,
                        ms: now_ms() - start,
                        proc_macro: Some(true),
                        build_script,
                    });
                    (self.emit)(RunEvent::Unit {
                        id: pkg.id.clone(),
                        state: State::End,
                        ok: Some(true),
                        cached: Some(true),
                        proc_macro: Some(true),
                        build_script,
                    });
                    return Ok(Rc::new(proc_macro_unit(
                        pkg,
                        &hash,
                        lib_name,
                        rmeta,
                        ProcMacroModule {
                            hash: hash.clone(),
                            wasm,
                            count,
                        },
                    )));
                }
                CachedUnit::Lib {
                    lib_name,
                    build_script,
                    pages,
                    rlib,
                } => {
                    self.reports.borrow_mut().push(UnitReport {
                        id: pkg.id.clone(),
                        cached: true,
                        start: start - self.t0,
                        ms: now_ms() - start,
                        proc_macro: Some(false),
                        build_script,
                    });
                    (self.emit)(RunEvent::Unit {
                        id: pkg.id.clone(),
                        state: State::End,
                        ok: Some(true),
                        cached: Some(true),
                        proc_macro: Some(false),
                        build_script,
                    });
                    return Ok(Rc::new(lib_unit(
                        pkg,
                        &hash,
                        lib_name,
                        pages,
                        rlib,
                        metadata,
                        paged,
                        objects,
                        proc_macros,
                    )));
                }
            }
        }

        let crate_bytes = self
            .working(&pkg, WorkerName::CratesIo, "download".into(), || async {
                self.registry
                    .download(&pkg.entry)
                    .await
                    .map_err(BuildError::Fatal)
            })
            .await?;
        let src = unpack_crate(&crate_bytes).map_err(BuildError::Build)?;
        let manifest = read_manifest(&src).map_err(BuildError::Build)?;
        let lib = manifest.lib.as_ref().ok_or_else(|| {
            BuildError::Build(format!("`{} v{}` has no library target", pkg.name, pkg.version))
        })?;

        let dir = format!("/src/{}-{}", pkg.name, pkg.version);
        let files: Files = src
            .into_iter()
            .map(|(p, b)| (format!("{dir}/{p}"), b))
            .collect();

        let script = if manifest.build.is_some() {
            let out = self
                .run_build_script(&pkg, &manifest, &files, &dir, &deps, &hash)
                .await?;
            for w in &out.warnings {
                self.warnings
                    .borrow_mut()
                    .push(format!("warning: {}@{}: {w}", pkg.name, pkg.version));
            }
            Some(out)
        } else {
            None
        };

        let out_dir = format!("/out/{}-{hash}", pkg.name);
        let lib_name = lib.name.clone();
        let is_proc_macro = lib.proc_macro;
        let rlib = format!("/deps/lib{lib_name}-{hash}.rlib");
        let rmeta = if is_proc_macro {
            format!("/deps/{lib_name}-{hash}.wasm")
        } else {
            format!("/deps/lib{lib_name}-{hash}.rmeta")
        };

        let mut args = vec![
            format!("{dir}/{}", lib.path),
            format!("--crate-name={lib_name}"),
        ];
        if is_proc_macro {
            args.extend([
                "--crate-type=proc-macro".into(),
                "--extern=proc_macro".into(),
                "-Ccodegen-units=1".into(),
                format!("--emit=metadata={rmeta},obj=/out/pm/{lib_name}.o"),
            ]);
        } else {
            args.extend([
                "--crate-type=lib".into(),
                "--emit=metadata,link".into(),
                "-Zembed-metadata=no".into(),
                "--out-dir=/deps".into(),
            ]);
        }
        args.extend([
            format!("--edition={}", manifest.edition),
            format!("-Copt-level={}", self.opt_level),
            format!("-Cmetadata={hash}"),
            format!("-Cextra-filename=-{hash}"),
            "--cap-lints=allow".into(),
        ]);
        args.extend(feature_cfgs(&pkg.features));
        if let Some(ref s) = script {
            for c in &s.cfgs {
                args.push("--cfg".into());
                args.push(c.clone());
            }
        }
        args.push("-L".into());
        args.push("dependency=/deps".into());
        args.extend(Self::externs(&pkg, &normal_deps, "normal", false));

        let mut env_map = manifest.env.clone();
        env_map.insert("CARGO_MANIFEST_DIR".into(), dir.clone());
        env_map.insert("CARGO_MANIFEST_PATH".into(), format!("{dir}/Cargo.toml"));
        env_map.insert("CARGO_CRATE_NAME".into(), lib_name.clone());
        if let Some(ref s) = script {
            env_map.insert("OUT_DIR".into(), out_dir);
            env_map.extend(s.env.clone());
        }

        let mut rustc_files = files;
        if let Some(ref s) = script {
            rustc_files.extend(s.out_files.clone());
        }
        rustc_files.extend(metadata.clone());

        let collect = if is_proc_macro {
            vec![rmeta.clone(), format!("/out/pm/{lib_name}.o")]
        } else {
            vec![rmeta.clone(), rlib.clone()]
        };

        let compiled = self
            .rustc(
                &pkg,
                RustcReq {
                    args,
                    env: env_map,
                    stdin: None,
                    files: rustc_files,
                    paged: paged.clone(),
                    proc_macros: proc_macros.clone(),
                    link: false,
                    collect,
                    cwd: None,
                },
                "the library",
            )
            .await?;

        let has_build_script = script.is_some();
        if is_proc_macro {
            let object_files: Vec<String> = compiled
                .files
                .keys()
                .filter(|f| f.ends_with(".o"))
                .cloned()
                .collect();
            let mut link_files = objects;
            link_files.extend(compiled.files.clone());
            let module = self
                .link_proc_macro(&pkg, &hash, &object_files, link_files)
                .await?;
            let rmeta_bytes = compiled
                .files
                .get(&rmeta)
                .cloned()
                .ok_or_else(|| BuildError::Build(format!("missing proc-macro metadata {rmeta}")))?;
            if let Some(ref cache) = self.cache {
                cache
                    .put(&format!("units/{hash}.rmeta"), &rmeta_bytes)
                    .await
                    .map_err(BuildError::Fatal)?;
                cache
                    .put(&format!("units/{hash}.wasm"), &module.wasm)
                    .await
                    .map_err(BuildError::Fatal)?;
                let meta_json = serde_json::json!({
                    "libName": lib_name,
                    "procMacro": { "count": module.count },
                    "buildScript": has_build_script,
                });
                cache
                    .put(
                        &format!("units/{hash}.json"),
                        meta_json.to_string().as_bytes(),
                    )
                    .await
                    .map_err(BuildError::Fatal)?;
            }
            self.reports.borrow_mut().push(UnitReport {
                id: pkg.id.clone(),
                cached: false,
                start: start - self.t0,
                ms: now_ms() - start,
                proc_macro: Some(true),
                build_script: Some(has_build_script),
            });
            (self.emit)(RunEvent::Unit {
                id: pkg.id.clone(),
                state: State::End,
                ok: Some(true),
                cached: Some(false),
                proc_macro: Some(true),
                build_script: Some(has_build_script),
            });
            return Ok(Rc::new(proc_macro_unit(
                pkg,
                &hash,
                lib_name,
                rmeta_bytes,
                module,
            )));
        }

        let rmeta_out = compiled.files.get(&rmeta);
        let rlib_out = compiled.files.get(&rlib);
        let (Some(rmeta_out), Some(rlib_out)) = (rmeta_out, rlib_out) else {
            return Err(BuildError::Build(format!(
                "rustc did not produce {rmeta} and {rlib} for `{}`",
                pkg.name
            )));
        };
        let pages = compress_pages(rmeta_out);
        if let Some(ref cache) = self.cache {
            cache
                .put(&format!("units/{hash}.pages"), &pages)
                .await
                .map_err(BuildError::Fatal)?;
            cache
                .put(&format!("units/{hash}.rlib"), rlib_out)
                .await
                .map_err(BuildError::Fatal)?;
            let meta_json = serde_json::json!({
                "libName": lib_name,
                "buildScript": has_build_script,
            });
            cache
                .put(
                    &format!("units/{hash}.json"),
                    meta_json.to_string().as_bytes(),
                )
                .await
                .map_err(BuildError::Fatal)?;
        }
        self.reports.borrow_mut().push(UnitReport {
            id: pkg.id.clone(),
            cached: false,
            start: start - self.t0,
            ms: now_ms() - start,
            proc_macro: None,
            build_script: Some(has_build_script),
        });
        (self.emit)(RunEvent::Unit {
            id: pkg.id.clone(),
            state: State::End,
            ok: Some(true),
            cached: Some(false),
            proc_macro: None,
            build_script: Some(has_build_script),
        });
        Ok(Rc::new(lib_unit(
            pkg,
            &hash,
            lib_name,
            pages,
            rlib_out.clone(),
            metadata,
            paged,
            objects,
            proc_macros,
        )))
    }
}

#[allow(clippy::too_many_arguments)]
fn lib_unit(
    pkg: Package,
    hash: &str,
    lib_name: String,
    pages: Vec<u8>,
    rlib_bytes: Vec<u8>,
    metadata: Files,
    mut paged: Files,
    mut objects: Files,
    proc_macros: BTreeMap<String, ProcMacroModule>,
) -> BuiltUnit {
    let rmeta = format!("/deps/lib{lib_name}-{hash}.rmeta");
    let rlib = format!("/deps/lib{lib_name}-{hash}.rlib");
    paged.insert(rmeta.clone(), pages);
    objects.insert(rlib.clone(), rlib_bytes);
    BuiltUnit {
        pkg,
        lib_name,
        rmeta,
        rlib: Some(rlib),
        metadata,
        paged,
        objects,
        proc_macros,
    }
}

fn proc_macro_unit(
    pkg: Package,
    hash: &str,
    lib_name: String,
    rmeta: Vec<u8>,
    module: ProcMacroModule,
) -> BuiltUnit {
    let path = format!("/deps/{lib_name}-{hash}.wasm");
    let mut metadata = BTreeMap::new();
    metadata.insert(path.clone(), rmeta);
    let mut proc_macros = BTreeMap::new();
    proc_macros.insert(path.clone(), module);
    BuiltUnit {
        pkg,
        lib_name,
        rmeta: path,
        rlib: None,
        metadata,
        paged: BTreeMap::new(),
        objects: BTreeMap::new(),
        proc_macros,
    }
}

pub async fn build_dependencies(
    compiler: JsValue,
    loader: JsValue,
    registry: Rc<dyn Registry>,
    resolution: Resolution,
    options: BuildOptions,
) -> Result<DepsResult, String> {
    let hashes = compute_unit_hashes(&resolution, &options.opt_level);
    let ctx = Rc::new(BuildContext {
        compiler,
        loader,
        registry,
        resolution,
        hashes,
        opt_level: options.opt_level,
        cache: options.cache,
        read_unit: options.read_unit,
        emit: options.emit,
        limit: Semaphore::new(CONCURRENCY),
        t0: now_ms(),
        units: RefCell::new(HashMap::new()),
        reports: RefCell::new(Vec::new()),
        warnings: RefCell::new(Vec::new()),
        started: RefCell::new(HashSet::new()),
    });

    let root_edges = ctx.resolution.root.clone();
    let root_futs = root_edges.iter().map(|e| {
        let ctx = ctx.clone();
        let edge = e.clone();
        async move {
            let u = ctx.unit(&edge.id).await?;
            Ok::<_, BuildError>((edge, u))
        }
    });

    match try_join_all(root_futs).await {
        Ok(roots) => {
            let mut objects_map: Files = BTreeMap::new();
            let mut files_map: Files = BTreeMap::new();
            let mut paged_map: Files = BTreeMap::new();
            let mut proc_macros_map: BTreeMap<String, ProcMacroModule> = BTreeMap::new();
            let mut externs = Vec::new();

            for (edge, u) in &roots {
                objects_map.extend(u.objects.clone());
                files_map.extend(u.metadata.clone());
                paged_map.extend(u.paged.clone());
                proc_macros_map.extend(u.proc_macros.clone());
                let name = BuildContext::extern_name(edge, u);
                externs.push(ExternEntry {
                    name: name.clone(),
                    path: u.rmeta.clone(),
                });
                if let Some(ref rlib) = u.rlib {
                    externs.push(ExternEntry {
                        name,
                        path: rlib.clone(),
                    });
                }
            }
            for (path, rlib) in &objects_map {
                let stub = stub_rlib(rlib)?;
                files_map.insert(path.clone(), stub);
            }
            let objects: Vec<Vec<u8>> = objects_map.into_values().collect();
            let diagnostics = ctx.warnings.borrow().join("\n");
            let units = ctx.reports.borrow().clone();

            Ok(DepsResult {
                ok: true,
                diagnostics,
                externs,
                files: files_map,
                paged: paged_map,
                objects,
                proc_macros: proc_macros_map,
                units,
            })
        }
        Err(err) => {
            // Let in-flight units finish (and be cached) before reporting.
            let inflight: Vec<_> = ctx.units.borrow().values().cloned().collect();
            join_all(inflight).await;
            match err {
                BuildError::Build(msg) => {
                    let mut lines = ctx.warnings.borrow().clone();
                    lines.push(msg);
                    Ok(DepsResult {
                        ok: false,
                        diagnostics: lines.join("\n"),
                        externs: Vec::new(),
                        files: BTreeMap::new(),
                        paged: BTreeMap::new(),
                        objects: Vec::new(),
                        proc_macros: BTreeMap::new(),
                        units: ctx.reports.borrow().clone(),
                    })
                }
                BuildError::Fatal(msg) => Err(msg),
            }
        }
    }
}

/// A `BlobCache` over `worker::Bucket` (`env.bucket("ARTIFACTS")`), retrying transient errors.
pub struct R2Cache {
    bucket: Rc<worker::Bucket>,
}

impl R2Cache {
    pub fn new(bucket: Rc<worker::Bucket>) -> Rc<Self> {
        Rc::new(Self { bucket })
    }
}

async fn retrying<T, F, Fut>(mut work: F) -> Result<T, String>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = worker::Result<T>>,
{
    for attempt in 1u32..=3 {
        match work().await {
            Ok(v) => return Ok(v),
            Err(e) => {
                let msg = e.to_string();
                let transient = msg.contains("Network connection lost")
                    || msg.contains("retryable");
                if attempt == 3 || !transient {
                    return Err(msg);
                }
                sleep_ms(200 * attempt).await;
            }
        }
    }
    unreachable!()
}

impl BlobCache for R2Cache {
    fn get<'a>(&'a self, key: &'a str) -> BoxFut<'a, Result<Option<Vec<u8>>, String>> {
        Box::pin(async move {
            retrying(|| async {
                match self.bucket.get(key).execute().await? {
                    Some(obj) => match obj.body() {
                        Some(body) => Ok(Some(body.bytes().await?)),
                        None => Ok(Some(Vec::new())),
                    },
                    None => Ok(None),
                }
            })
            .await
        })
    }

    fn put<'a>(&'a self, key: &'a str, value: &'a [u8]) -> BoxFut<'a, Result<(), String>> {
        Box::pin(async move {
            retrying(|| async {
                self.bucket.put(key, value.to_vec()).execute().await?;
                Ok(())
            })
            .await
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_cargo_directives() {
        let lines = vec![
            "cargo:rustc-cfg=has_foo".into(),
            "cargo::rustc-cfg=feature=\"bar\"".into(),
            "cargo:rustc-env=FOO=a=b".into(),
            "cargo::warning=heads up".into(),
            "ignored line".into(),
        ];
        let parsed = parse_directives(&lines);
        assert_eq!(parsed.cfgs, vec!["has_foo", "feature=\"bar\""]);
        assert_eq!(parsed.env.get("FOO").map(String::as_str), Some("a=b"));
        assert_eq!(parsed.warnings, vec!["heads up"]);
    }
}
