// What's worth keeping between requests, behind Workers Cache: the `Cached` entrypoint's
// GET responses are cached by Cloudflare (see wrangler.jsonc), tiered and shared across
// deploys. The playground calls it through its loopback binding, `exports.Cached`. What's
// expensive to make is stored in R2, and Workers Cache serves it from there.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::future::Future;
use std::rc::Rc;

use futures_util::future::{select, Either, FutureExt};
use js_sys::Reflect;
use percent_encoding::{utf8_percent_encode, NON_ALPHANUMERIC};
use serde::{Deserialize, Serialize};
use wasm_bindgen::prelude::*;
use worker::{Bucket, Context, Env, Headers, Response};

use crate::cargo::build::{
    build_dependencies, deps_key, read_unit, BuildOptions, CachedUnit, DepsResult, R2Cache,
};
use crate::cargo::registry::{BlobCache, CratesIo};
use crate::cargo::resolve::{resolve, DepSpec, Edge, Package, Resolution};
use crate::events::{CacheWhat, Emit, Outcome, RunEvent, State};
use crate::pack::{pack, unpack};
use crate::rpc::{js_err_string, now_ms, rpc_call, sleep_ms};

const CACHE_CONTROL_RESOLVE: &str = "public, max-age=600, stale-while-revalidate=86400";
const CACHE_CONTROL_IMMUTABLE: &str = "public, max-age=31536000, immutable";
const CACHE_CONTROL_NONE: &str = "no-store";

/// How long a cache hit takes, at most, in practice.
const HIT_MS: u32 = 50;

thread_local! {
    static WORKER_EXPORTS: RefCell<Option<JsValue>> = const { RefCell::new(None) };
}

pub fn set_worker_exports(exports: JsValue) {
    WORKER_EXPORTS.with(|c| *c.borrow_mut() = Some(exports));
}

fn get_cached_entrypoint() -> Result<JsValue, String> {
    WORKER_EXPORTS.with(|c| {
        let guard = c.borrow();
        let exports = guard
            .as_ref()
            .ok_or_else(|| "worker exports not initialized".to_string())?;
        Reflect::get(exports, &JsValue::from_str("Cached")).map_err(js_err_string)
    })
}

fn stored_prefix(route: &str) -> Option<&'static str> {
    match route {
        "deps" => Some("deps"),
        "build" => Some("builds"),
        _ => None,
    }
}

#[derive(Serialize, Deserialize)]
struct SerializedResolution {
    root: Vec<Edge>,
    packages: Vec<Package>,
}

fn with_cache_headers(
    mut res: Response,
    status: u16,
    content_type: Option<&str>,
    cache_control: &str,
) -> worker::Result<Response> {
    let headers = Headers::new();
    headers.set("cache-control", cache_control)?;
    if let Some(ct) = content_type {
        headers.set("content-type", ct)?;
    }
    res = res.with_status(status).with_headers(headers);
    Ok(res)
}

/// Implementation of the `Cached` named `WorkerEntrypoint`'s `fetch` handler.
pub async fn handle_cached_fetch(request: JsValue, env_js: JsValue) -> Result<JsValue, JsValue> {
    let req: worker::Request = request
        .dyn_into::<web_sys::Request>()
        .map(worker::Request::from)?;
    let env = Env::from(env_js);
    match handle_cached_fetch_inner(req, env).await {
        Ok(res) => Ok(web_sys::Response::from(res).into()),
        Err(e) => {
            let msg = e.to_string();
            worker::console_error!("{msg}");
            let res = with_cache_headers(
                Response::from_bytes(msg.into_bytes())
                    .map_err(|err| JsValue::from_str(&err.to_string()))?,
                500,
                None,
                CACHE_CONTROL_NONE,
            )
            .map_err(|err| JsValue::from_str(&err.to_string()))?;
            Ok(web_sys::Response::from(res).into())
        }
    }
}

async fn handle_cached_fetch_inner(req: worker::Request, env: Env) -> worker::Result<Response> {
    let url = req.url()?;
    let path = url.path();
    let mut segs = path.trim_start_matches('/').splitn(2, '/');
    let route = segs.next().unwrap_or("");
    let rest = segs.next().unwrap_or("");

    let bucket = Rc::new(env.bucket("ARTIFACTS")?);

    if route == "resolve" {
        let deps_json = url
            .query_pairs()
            .find(|(k, _)| k == "deps")
            .map(|(_, v)| v.into_owned())
            .ok_or_else(|| worker::Error::RustError("missing deps query param".into()))?;
        let deps: Vec<DepSpec> = serde_json::from_str(&deps_json)
            .map_err(|e| worker::Error::RustError(e.to_string()))?;
        let registry = CratesIo::new(Some(R2Cache::new(bucket)));
        let resolution = match resolve(&registry, &deps).await {
            Ok(r) => r,
            Err(msg) => {
                return with_cache_headers(
                    Response::from_bytes(msg.into_bytes())?,
                    422,
                    None,
                    CACHE_CONTROL_NONE,
                );
            }
        };
        let body = serde_json::to_vec(&SerializedResolution {
            root: resolution.root,
            packages: resolution.packages.into_values().collect(),
        })
        .map_err(|e| worker::Error::RustError(e.to_string()))?;
        return with_cache_headers(
            Response::from_bytes(body)?,
            200,
            Some("application/json"),
            CACHE_CONTROL_RESOLVE,
        );
    }

    if route == "unit" {
        let r2 = R2Cache::new(bucket);
        let unit = read_unit(r2.as_ref(), rest)
            .await
            .map_err(worker::Error::RustError)?;
        let Some(unit) = unit else {
            return with_cache_headers(Response::empty()?, 404, None, CACHE_CONTROL_NONE);
        };
        let packed = pack(&unit).map_err(worker::Error::RustError)?;
        return with_cache_headers(
            Response::from_bytes(packed)?,
            200,
            None,
            CACHE_CONTROL_IMMUTABLE,
        );
    }

    if let Some(prefix) = stored_prefix(route) {
        let key = format!("{prefix}/{rest}");
        let Some(obj) = bucket.get(&key).execute().await? else {
            return with_cache_headers(Response::empty()?, 404, None, CACHE_CONTROL_NONE);
        };
        let res = match obj.body() {
            Some(body) => Response::from_body(body.response_body()?)?,
            None => Response::empty()?,
        };
        return with_cache_headers(res, 200, None, CACHE_CONTROL_IMMUTABLE);
    }

    with_cache_headers(
        Response::from_bytes(b"not found".to_vec())?,
        404,
        None,
        CACHE_CONTROL_NONE,
    )
}

async fn cached_get(path: &str) -> Result<Response, String> {
    let ep = get_cached_entrypoint()?;
    let url = format!("http://cache{path}");
    let res = rpc_call(&ep, "fetch", &[JsValue::from_str(&url)])
        .await
        .map_err(|e| {
            let clean_path = path.split('?').next().unwrap_or(path);
            format!("the cache ({clean_path}): {}", js_err_string(e))
        })?;
    let raw: web_sys::Response = res.dyn_into().map_err(js_err_string)?;
    Ok(Response::from(raw))
}

fn is_cache_hit(res: &Response) -> bool {
    let status = res
        .headers()
        .get("cf-cache-status")
        .ok()
        .flatten()
        .unwrap_or_default();
    matches!(
        status.to_ascii_uppercase().as_str(),
        "HIT" | "STALE" | "UPDATING" | "REVALIDATED"
    )
}

/// Races `from_cache` against a 50 ms timer; if the cache hasn't answered quickly (or failed),
/// starts `local` and returns whichever succeeds first. When `local` wins, `from_cache` is
/// kept alive via `ctx.wait_until` so Workers Cache finishes filling for the next request.
async fn hedged<T, FC, FL, FutL>(ctx: &Context, from_cache: FC, local: FL) -> Result<T, String>
where
    T: 'static,
    FC: Future<Output = Result<T, String>> + 'static,
    FL: FnOnce() -> FutL,
    FutL: Future<Output = Result<T, String>>,
{
    let from_cache = Box::pin(from_cache);
    let timer = Box::pin(sleep_ms(HIT_MS));

    let cache_err_or_pending = match select(from_cache, timer).await {
        Either::Left((Ok(v), _)) => return Ok(v),
        Either::Left((Err(_), _)) => None,
        Either::Right((_, remaining_cache)) => Some(remaining_cache),
    };

    let Some(remaining_cache) = cache_err_or_pending else {
        return local().await;
    };

    let local_fut = Box::pin(local());
    match select(remaining_cache, local_fut).await {
        Either::Left((Ok(v), _)) => Ok(v),
        Either::Left((Err(_), remaining_local)) => remaining_local.await,
        Either::Right((Ok(v), remaining_cache)) => {
            ctx.wait_until(async move {
                let _ = remaining_cache.await;
            });
            Ok(v)
        }
        Either::Right((Err(local_err), remaining_cache)) => match remaining_cache.await {
            Ok(v) => Ok(v),
            Err(_) => Err(local_err),
        },
    }
}

fn lookup_outcome<T>(value: &Option<T>, hit: bool) -> Outcome {
    if value.is_none() {
        Outcome::Miss
    } else if hit {
        Outcome::Hit
    } else {
        Outcome::R2
    }
}

async fn stored<T>(
    ctx: &Context,
    bucket: &Rc<Bucket>,
    route: &str,
    key: &str,
) -> Result<(Option<T>, Outcome), String>
where
    T: for<'de> Deserialize<'de> + 'static,
{
    let route_owned = route.to_string();
    let key_owned = key.to_string();
    let from_cache = async move {
        let mut res = cached_get(&format!("/{route_owned}/{key_owned}")).await?;
        let status = res.status_code();
        if status == 404 {
            return Ok((None, false));
        }
        if !(200..300).contains(&status) {
            let text = res.text().await.unwrap_or_default();
            return Err(format!("cache: {status} for {route_owned} {key_owned}: {text}"));
        }
        let hit = is_cache_hit(&res);
        let bytes = res.bytes().await.map_err(|e| e.to_string())?;
        Ok((Some(unpack::<T>(&bytes)?), hit))
    };

    let r2_prefix = stored_prefix(route).ok_or_else(|| format!("unknown stored route {route}"))?;
    let r2_key = format!("{r2_prefix}/{key}");
    let r2 = R2Cache::new(bucket.clone());
    let (value, hit) = hedged(ctx, from_cache, || async move {
        let bytes = r2.get(&r2_key).await?;
        match bytes {
            Some(b) => Ok((Some(unpack::<T>(&b)?), false)),
            None => Ok((None, false)),
        }
    })
    .await?;
    let outcome = lookup_outcome(&value, hit);
    Ok((value, outcome))
}

fn store<T: Serialize>(ctx: &Context, bucket: &Rc<Bucket>, route: &str, key: &str, value: &T) {
    if let (Some(prefix), Ok(packed)) = (stored_prefix(route), pack(value)) {
        let r2 = R2Cache::new(bucket.clone());
        let r2_key = format!("{prefix}/{key}");
        let cache_path = format!("/{route}/{key}");
        ctx.wait_until(async move {
            if r2.put(&r2_key, &packed).await.is_ok() {
                // Warm Workers Cache from R2 in the background so the next request hits edge cache.
                if let Ok(mut res) = cached_get(&cache_path).await {
                    let _ = res.bytes().await;
                }
            }
        });
    }
}

async fn cached_unit(
    ctx: Rc<Context>,
    r2: Rc<dyn BlobCache>,
    hash: String,
) -> Result<(Option<CachedUnit>, Outcome), String> {
    let hash_cache = hash.clone();
    let from_cache = async move {
        let mut res = cached_get(&format!("/unit/{hash_cache}")).await?;
        let status = res.status_code();
        if status == 404 {
            return Ok((None, false));
        }
        if !(200..300).contains(&status) {
            let text = res.text().await.unwrap_or_default();
            return Err(format!("cache: {status} for unit {hash_cache}: {text}"));
        }
        let hit = is_cache_hit(&res);
        let bytes = res.bytes().await.map_err(|e| e.to_string())?;
        Ok((Some(unpack::<CachedUnit>(&bytes)?), hit))
    };
    let (unit, hit) = hedged(&ctx, from_cache, || async move {
        Ok((read_unit(r2.as_ref(), &hash).await?, false))
    })
    .await?;
    let outcome = lookup_outcome(&unit, hit);
    Ok((unit, outcome))
}

pub async fn cached_resolve(
    ctx: &Context,
    bucket: &Rc<Bucket>,
    deps: &[DepSpec],
) -> Result<(Resolution, Outcome), String> {
    let deps_json = serde_json::to_string(deps).map_err(|e| e.to_string())?;
    let encoded = utf8_percent_encode(&deps_json, NON_ALPHANUMERIC).to_string();
    let from_cache = async move {
        let mut res = cached_get(&format!("/resolve?deps={encoded}")).await?;
        let status = res.status_code();
        if !(200..300).contains(&status) {
            return Err(res.text().await.unwrap_or_default());
        }
        let hit = is_cache_hit(&res);
        let parsed: SerializedResolution = res.json().await.map_err(|e| e.to_string())?;
        let packages: BTreeMap<String, Package> = parsed
            .packages
            .into_iter()
            .map(|p| (p.id.clone(), p))
            .collect();
        Ok((
            Resolution {
                root: parsed.root,
                packages,
            },
            hit,
        ))
    };

    let bucket_local = bucket.clone();
    let deps_local = deps.to_vec();
    let (resolution, hit) = hedged(ctx, from_cache, || async move {
        let reg = CratesIo::new(Some(R2Cache::new(bucket_local)));
        Ok((resolve(&reg, &deps_local).await?, false))
    })
    .await?;
    let outcome = if hit { Outcome::Hit } else { Outcome::Miss };
    Ok((resolution, outcome))
}

pub async fn cached_build<T>(
    ctx: &Context,
    bucket: &Rc<Bucket>,
    key: &str,
) -> Result<(Option<T>, Outcome), String>
where
    T: for<'de> Deserialize<'de> + 'static,
{
    stored(ctx, bucket, "build", key).await
}

pub fn store_build<T: Serialize>(ctx: &Context, bucket: &Rc<Bucket>, key: &str, build: &T) {
    store(ctx, bucket, "build", key, build);
}

pub async fn cached_deps(
    env: &Env,
    ctx: &Rc<Context>,
    bucket: &Rc<Bucket>,
    resolution: Resolution,
    opt_level: &str,
    emit: Emit,
) -> Result<(DepsResult, String), String> {
    let env_js: &JsValue = env.as_ref();
    let compiler = Reflect::get(env_js, &JsValue::from_str("COMPILER")).map_err(js_err_string)?;
    let loader = Reflect::get(env_js, &JsValue::from_str("LOADER")).map_err(js_err_string)?;

    let key = deps_key(&resolution, opt_level);
    let t0 = now_ms();
    let (found, outcome) = stored::<DepsResult>(ctx, bucket, "deps", &key).await?;
    (emit)(RunEvent::Cache {
        what: CacheWhat::Deps,
        id: None,
        outcome,
        ms: now_ms() - t0,
    });
    if let Some(mut deps) = found {
        let ms = now_ms() - t0;
        for u in &mut deps.units {
            u.cached = true;
            u.start = 0.0;
            u.ms = ms;
            (emit)(RunEvent::Unit {
                id: u.id.clone(),
                state: State::Start,
                ok: None,
                cached: None,
                proc_macro: u.proc_macro,
                build_script: u.build_script,
            });
            (emit)(RunEvent::Unit {
                id: u.id.clone(),
                state: State::End,
                ok: Some(true),
                cached: Some(true),
                proc_macro: u.proc_macro,
                build_script: u.build_script,
            });
        }
        return Ok((deps, key));
    }

    let r2: Rc<dyn BlobCache> = R2Cache::new(bucket.clone());
    let r2_for_read = r2.clone();
    let ctx_for_read = ctx.clone();
    let read_unit_fn = Rc::new(move |hash: String| {
        let r2 = r2_for_read.clone();
        let ctx = ctx_for_read.clone();
        cached_unit(ctx, r2, hash).boxed_local()
    });
    let registry = Rc::new(CratesIo::new(Some(r2.clone())));
    let result = build_dependencies(
        compiler,
        loader,
        registry,
        resolution,
        BuildOptions {
            opt_level: opt_level.to_string(),
            cache: Some(r2),
            read_unit: Some(read_unit_fn),
            emit,
        },
    )
    .await?;
    if result.ok {
        store(ctx, bucket, "deps", &key, &result);
    }
    Ok((result, key))
}
