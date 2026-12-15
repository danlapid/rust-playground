//! Wire-compatible binary packing format for R2/Workers Cache:
//! `[u32_le(json.len()), json_utf8..., blob_0..., blob_1...]`, where every binary blob
//! appears in JSON as `{"$bytes": [offset, length]}`.

use std::cell::RefCell;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

struct PackState {
    blobs: Vec<Vec<u8>>,
    size: usize,
}

thread_local! {
    static PACK: RefCell<Option<PackState>> = const { RefCell::new(None) };
    static UNPACK: RefCell<Option<Vec<u8>>> = const { RefCell::new(None) };
}

struct PackGuard;
impl Drop for PackGuard {
    fn drop(&mut self) {
        PACK.with(|c| *c.borrow_mut() = None);
    }
}

struct UnpackGuard;
impl Drop for UnpackGuard {
    fn drop(&mut self) {
        UNPACK.with(|c| *c.borrow_mut() = None);
    }
}

pub fn pack<T: Serialize>(value: &T) -> Result<Vec<u8>, String> {
    PACK.with(|c| {
        *c.borrow_mut() = Some(PackState {
            blobs: Vec::new(),
            size: 0,
        });
    });
    let _guard = PackGuard;
    let json = serde_json::to_vec(value).map_err(|e| format!("pack json: {e}"))?;
    let state = PACK.with(|c| c.borrow_mut().take()).unwrap();
    let mut out = Vec::with_capacity(4 + json.len() + state.size);
    out.extend_from_slice(&(json.len() as u32).to_le_bytes());
    out.extend_from_slice(&json);
    for b in state.blobs {
        out.extend_from_slice(&b);
    }
    Ok(out)
}

pub fn unpack<T: for<'de> Deserialize<'de>>(bytes: &[u8]) -> Result<T, String> {
    if bytes.len() < 4 {
        return Err("packed payload too short".to_string());
    }
    let json_len = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) as usize;
    let base = 4 + json_len;
    if base > bytes.len() {
        return Err("packed payload truncated".to_string());
    }
    UNPACK.with(|c| {
        *c.borrow_mut() = Some(bytes[base..].to_vec());
    });
    let _guard = UnpackGuard;
    serde_json::from_slice(&bytes[4..base]).map_err(|e| format!("unpack json: {e}"))
}

#[derive(Serialize, Deserialize)]
struct BlobRef {
    #[serde(rename = "$bytes")]
    bytes: [usize; 2],
}

fn serialize_bytes_slice<S: Serializer>(data: &[u8], s: S) -> Result<S::Ok, S::Error> {
    let maybe_ref = PACK.with(|c| {
        let mut guard = c.borrow_mut();
        guard.as_mut().map(|state| {
            let offset = state.size;
            let len = data.len();
            state.blobs.push(data.to_vec());
            state.size += len;
            BlobRef {
                bytes: [offset, len],
            }
        })
    });
    match maybe_ref {
        Some(r) => r.serialize(s),
        None => data.serialize(s),
    }
}

fn deserialize_bytes_vec<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<u8>, D::Error> {
    let has_unpack = UNPACK.with(|c| c.borrow().is_some());
    if has_unpack {
        let r = BlobRef::deserialize(d)?;
        let [offset, len] = r.bytes;
        UNPACK.with(|c| {
            let guard = c.borrow();
            let buf = guard.as_ref().unwrap();
            if offset + len > buf.len() {
                return Err(serde::de::Error::custom("packed blob out of bounds"));
            }
            Ok(buf[offset..offset + len].to_vec())
        })
    } else {
        Vec::<u8>::deserialize(d)
    }
}

pub mod bytes {
    use super::*;

    pub fn serialize<S: Serializer>(data: &Vec<u8>, s: S) -> Result<S::Ok, S::Error> {
        serialize_bytes_slice(data, s)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<u8>, D::Error> {
        deserialize_bytes_vec(d)
    }
}

pub mod opt_bytes {
    use super::*;

    pub fn serialize<S: Serializer>(data: &Option<Vec<u8>>, s: S) -> Result<S::Ok, S::Error> {
        match data {
            Some(v) => serialize_bytes_slice(v, s),
            None => s.serialize_none(),
        }
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Option<Vec<u8>>, D::Error> {
        #[derive(Deserialize)]
        struct Wrapper(#[serde(with = "super::bytes")] Vec<u8>);
        Option::<Wrapper>::deserialize(d).map(|o| o.map(|w| w.0))
    }
}

pub mod bytes_map {
    use std::collections::BTreeMap;

    use serde::ser::SerializeMap;

    use super::*;

    pub fn serialize<S: Serializer>(
        map: &BTreeMap<String, Vec<u8>>,
        s: S,
    ) -> Result<S::Ok, S::Error> {
        #[derive(Serialize)]
        struct Wrap<'a>(#[serde(with = "super::bytes")] &'a Vec<u8>);
        let mut ser_map = s.serialize_map(Some(map.len()))?;
        for (k, v) in map {
            ser_map.serialize_entry(k, &Wrap(v))?;
        }
        ser_map.end()
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(
        d: D,
    ) -> Result<BTreeMap<String, Vec<u8>>, D::Error> {
        #[derive(Deserialize)]
        struct Wrap(#[serde(with = "super::bytes")] Vec<u8>);
        let raw = BTreeMap::<String, Wrap>::deserialize(d)?;
        Ok(raw.into_iter().map(|(k, v)| (k, v.0)).collect())
    }
}

pub mod bytes_vec {
    use serde::ser::SerializeSeq;

    use super::*;

    pub fn serialize<S: Serializer>(items: &Vec<Vec<u8>>, s: S) -> Result<S::Ok, S::Error> {
        #[derive(Serialize)]
        struct Wrap<'a>(#[serde(with = "super::bytes")] &'a Vec<u8>);
        let mut seq = s.serialize_seq(Some(items.len()))?;
        for item in items {
            seq.serialize_element(&Wrap(item))?;
        }
        seq.end()
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<Vec<u8>>, D::Error> {
        #[derive(Deserialize)]
        struct Wrap(#[serde(with = "super::bytes")] Vec<u8>);
        let raw = Vec::<Wrap>::deserialize(d)?;
        Ok(raw.into_iter().map(|w| w.0).collect())
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;

    #[derive(Debug, PartialEq, Serialize, Deserialize)]
    struct Sample {
        name: String,
        #[serde(with = "bytes")]
        data: Vec<u8>,
        #[serde(default, skip_serializing_if = "Option::is_none", with = "opt_bytes")]
        extra: Option<Vec<u8>>,
        #[serde(with = "bytes_map")]
        files: BTreeMap<String, Vec<u8>>,
        #[serde(with = "bytes_vec")]
        objects: Vec<Vec<u8>>,
    }

    #[test]
    fn roundtrips_wire_compatible_format() {
        let mut files = BTreeMap::new();
        files.insert("a.bin".into(), vec![10, 20, 30]);
        let orig = Sample {
            name: "test".into(),
            data: vec![1, 2, 3, 4],
            extra: Some(vec![9, 8]),
            files,
            objects: vec![vec![5, 6], vec![7]],
        };
        let packed = pack(&orig).unwrap();
        let json_len = u32::from_le_bytes(packed[0..4].try_into().unwrap()) as usize;
        let json_str = std::str::from_utf8(&packed[4..4 + json_len]).unwrap();
        assert!(json_str.contains(r#""$bytes":[0,4]"#));
        assert!(json_str.contains(r#""$bytes":[4,2]"#));

        let restored: Sample = unpack(&packed).unwrap();
        assert_eq!(restored, orig);
    }
}
