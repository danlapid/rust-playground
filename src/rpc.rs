use js_sys::{Array, Function, Promise, Reflect};
use serde::{de::DeserializeOwned, Serialize};
use wasm_bindgen::prelude::*;
use wasm_bindgen_futures::JsFuture;

/// Serializes a Rust value to a plain JS object (maps as plain `{}` objects, `serde_bytes`
/// fields as `Uint8Array`).
pub fn to_js_value<T: Serialize>(value: &T) -> Result<JsValue, String> {
    let ser = serde_wasm_bindgen::Serializer::new().serialize_maps_as_objects(true);
    value.serialize(&ser).map_err(|e| e.to_string())
}

/// Deserializes a JS value (`Uint8Array` -> `serde_bytes` `Vec<u8>`) into a Rust type.
pub fn from_js_value<T: DeserializeOwned>(value: JsValue) -> Result<T, String> {
    serde_wasm_bindgen::from_value(value).map_err(|e| e.to_string())
}

/// Serde helper for `BTreeMap<String, Vec<u8>>` <-> JS `{ [path]: Uint8Array }`.
pub mod js_bytes_map {
    use std::collections::BTreeMap;

    use serde::ser::SerializeMap;
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(
        map: &BTreeMap<String, Vec<u8>>,
        s: S,
    ) -> Result<S::Ok, S::Error> {
        let mut ser_map = s.serialize_map(Some(map.len()))?;
        for (k, v) in map {
            ser_map.serialize_entry(k, serde_bytes::Bytes::new(v))?;
        }
        ser_map.end()
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(
        d: D,
    ) -> Result<BTreeMap<String, Vec<u8>>, D::Error> {
        let raw = BTreeMap::<String, serde_bytes::ByteBuf>::deserialize(d)?;
        Ok(raw.into_iter().map(|(k, v)| (k, v.into_vec())).collect())
    }
}

/// Serde helper for `Vec<Vec<u8>>` <-> JS `Uint8Array[]`.
pub mod js_bytes_vec {
    use serde::ser::SerializeSeq;
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(items: &Vec<Vec<u8>>, s: S) -> Result<S::Ok, S::Error> {
        let mut seq = s.serialize_seq(Some(items.len()))?;
        for item in items {
            seq.serialize_element(serde_bytes::Bytes::new(item))?;
        }
        seq.end()
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<Vec<u8>>, D::Error> {
        let raw = Vec::<serde_bytes::ByteBuf>::deserialize(d)?;
        Ok(raw.into_iter().map(serde_bytes::ByteBuf::into_vec).collect())
    }
}

/// Serde helper for `Option<Vec<Vec<u8>>>` <-> JS `Uint8Array[] | undefined`.
pub mod js_opt_bytes_vec {
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(
        items: &Option<Vec<Vec<u8>>>,
        s: S,
    ) -> Result<S::Ok, S::Error> {
        match items {
            Some(v) => super::js_bytes_vec::serialize(v, s),
            None => s.serialize_none(),
        }
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(
        d: D,
    ) -> Result<Option<Vec<Vec<u8>>>, D::Error> {
        let raw = Option::<Vec<serde_bytes::ByteBuf>>::deserialize(d)?;
        Ok(raw.map(|v| v.into_iter().map(serde_bytes::ByteBuf::into_vec).collect()))
    }
}

/// Extracts a human-readable message from a JS exception or value.
pub fn js_err_string(e: JsValue) -> String {
    if let Ok(msg) = Reflect::get(&e, &JsValue::from_str("message")) {
        if let Some(s) = msg.as_string() {
            if let Ok(name) = Reflect::get(&e, &JsValue::from_str("name")) {
                if let Some(n) = name.as_string() {
                    if !n.is_empty() && n != "Error" {
                        return format!("{n}: {s}");
                    }
                }
            }
            return s;
        }
    }
    js_sys::JsString::from(e)
        .as_string()
        .unwrap_or_else(|| "JavaScript error".to_string())
}

/// Formats a JS error as `Name: message`.
pub fn js_err_full(e: JsValue) -> String {
    if let (Ok(name), Ok(msg)) = (
        Reflect::get(&e, &JsValue::from_str("name")),
        Reflect::get(&e, &JsValue::from_str("message")),
    ) {
        if let (Some(n), Some(m)) = (name.as_string(), msg.as_string()) {
            return format!("{n}: {m}");
        }
    }
    js_sys::JsString::from(e)
        .as_string()
        .unwrap_or_else(|| "JavaScript error".to_string())
}

/// Calls a method on a Cloudflare Workers `RpcStub` / service binding / JS object using
/// `Reflect.apply` (so Proxy-based `RpcStub`s don't treat `.call` as an RPC method name)
/// and `Promise.resolve` (so `RpcPromise` thenables await properly).
pub async fn rpc_call(
    target: &JsValue,
    method: &str,
    args: &[JsValue],
) -> Result<JsValue, JsValue> {
    let func: Function = Reflect::get(target, &JsValue::from_str(method))?.dyn_into()?;
    let js_args = Array::new();
    for a in args {
        js_args.push(a);
    }
    let raw = Reflect::apply(&func, target, &js_args)?;
    let promise = Promise::resolve(&raw);
    JsFuture::from(promise).await
}

/// High-resolution monotonic timestamp in milliseconds (`performance.now()`).
#[cfg(target_arch = "wasm32")]
pub fn now_ms() -> f64 {
    if let Ok(perf) = Reflect::get(&js_sys::global(), &JsValue::from_str("performance")) {
        if let Ok(now_fn) = Reflect::get(&perf, &JsValue::from_str("now")) {
            if let Ok(f) = now_fn.dyn_into::<Function>() {
                if let Ok(v) = f.call0(&perf) {
                    if let Some(ms) = v.as_f64() {
                        return ms;
                    }
                }
            }
        }
    }
    js_sys::Date::now()
}

#[cfg(not(target_arch = "wasm32"))]
pub fn now_ms() -> f64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64() * 1000.0)
        .unwrap_or(0.0)
}

#[cfg(target_arch = "wasm32")]
pub fn date_now_ms() -> f64 {
    js_sys::Date::now()
}

#[cfg(not(target_arch = "wasm32"))]
pub fn date_now_ms() -> f64 {
    now_ms()
}

/// Async sleep in milliseconds using `worker::Delay`.
#[cfg(target_arch = "wasm32")]
pub async fn sleep_ms(ms: u32) {
    let _ = worker::Delay::from(std::time::Duration::from_millis(ms as u64)).await;
}

#[cfg(not(target_arch = "wasm32"))]
pub async fn sleep_ms(_ms: u32) {}
