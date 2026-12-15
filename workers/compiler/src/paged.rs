use std::cell::RefCell;
use std::io::Read;
use std::panic::AssertUnwindSafe;

use flate2::read::DeflateDecoder;
use js_sys::{Function, Promise, Uint8Array};
use wasm_bindgen::prelude::*;

/// The size of the pages: the size rustc reads metadata in.
pub const PAGE: usize = 16 * 1024;

// Single reusable 16 KiB scratch buffer for inflating pages into, avoiding churn.
thread_local! {
    static SCRATCH: RefCell<Vec<u8>> = RefCell::new(vec![0u8; PAGE]);
}

fn inflate_page(compressed: &[u8], out: &mut [u8]) -> usize {
    let mut decoder = DeflateDecoder::new(compressed);
    let mut total = 0;
    while total < out.len() {
        match decoder.read(&mut out[total..]) {
            Ok(0) => break,
            Ok(n) => total += n,
            Err(e) => panic!("failed to inflate metadata page: {e}"),
        }
    }
    total
}

/// Reads `length` bytes at `position` of a `size`-byte file from its compressed pages.
pub fn read_pages<F>(size: usize, mut get_page: F, position: usize, length: usize) -> Vec<u8>
where
    F: FnMut(usize) -> Vec<u8>,
{
    let end = (position + length).min(size);
    if end <= position {
        return Vec::new();
    }
    let first = position / PAGE;
    if end <= (first + 1) * PAGE {
        let compressed = get_page(first);
        return SCRATCH.with(|s| {
            let mut scratch = s.borrow_mut();
            let inflated = inflate_page(&compressed, &mut scratch);
            let start = position - first * PAGE;
            let stop = (end - first * PAGE).min(inflated);
            scratch[start..stop].to_vec()
        });
    }
    let mut out = vec![0u8; end - position];
    let mut p = first;
    while p * PAGE < end {
        let compressed = get_page(p);
        SCRATCH.with(|s| {
            let mut scratch = s.borrow_mut();
            let inflated = inflate_page(&compressed, &mut scratch);
            let from = position.max(p * PAGE);
            let to = end.min((p + 1) * PAGE);
            let src_start = from - p * PAGE;
            let src_end = (to - p * PAGE).min(inflated);
            let dst_start = from - position;
            let n = src_end.saturating_sub(src_start);
            out[dst_start..dst_start + n].copy_from_slice(&scratch[src_start..src_start + n]);
        });
        p += 1;
    }
    out
}

fn read_u32_le(blob: &Uint8Array, offset: u32) -> u32 {
    let mut buf = [0u8; 4];
    blob.subarray(offset, offset + 4).copy_to(&mut buf);
    u32::from_le_bytes(buf)
}

/// Mounts a `compressPages` buffer at `path` in rustc's Emscripten FS, keeping the
/// compressed blob on the JS heap and inflating pages on demand in Rust.
pub fn mount_paged(
    fs: &JsValue,
    mount_remote_fn: &Function,
    path: &str,
    blob: Uint8Array,
    closures: &mut Vec<Closure<dyn FnMut(u32, u32) -> Promise>>,
) -> Result<(), JsValue> {
    let size = read_u32_le(&blob, 0) as usize;
    let blob_ref = AssertUnwindSafe(blob);
    let read_cb = Closure::<dyn FnMut(u32, u32) -> Promise>::new(move |position: u32, length: u32| {
        let bytes = read_pages(
            size,
            |p| {
                let start = read_u32_le(&blob_ref, 8 + 4 * p as u32);
                let end = read_u32_le(&blob_ref, 8 + 4 * (p as u32 + 1));
                blob_ref.subarray(start, end).to_vec()
            },
            position as usize,
            length as usize,
        );
        let arr = Uint8Array::from(bytes.as_slice());
        Promise::resolve(&JsValue::from(arr))
    });
    mount_remote_fn.call4(
        &JsValue::NULL,
        fs,
        &JsValue::from_str(path),
        &JsValue::from_f64(size as f64),
        read_cb.as_ref(),
    )?;
    closures.push(read_cb);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::write::DeflateEncoder;
    use flate2::Compression;
    use std::io::Write;

    fn compress_test_pages(data: &[u8]) -> (usize, Vec<Vec<u8>>) {
        let pages = data
            .chunks(PAGE)
            .map(|chunk| {
                let mut enc = DeflateEncoder::new(Vec::new(), Compression::new(6));
                enc.write_all(chunk).unwrap();
                enc.finish().unwrap()
            })
            .collect();
        (data.len(), pages)
    }

    #[test]
    fn reads_single_and_cross_page_ranges() {
        let data: Vec<u8> = (0..(PAGE * 2 + 500)).map(|i| (i % 251) as u8).collect();
        let (size, pages) = compress_test_pages(&data);

        // Single-page slice
        let got = read_pages(size, |p| pages[p].clone(), 100, 200);
        assert_eq!(got, &data[100..300]);

        // Cross-page slice
        let start = PAGE - 50;
        let got = read_pages(size, |p| pages[p].clone(), start, 150);
        assert_eq!(got, &data[start..start + 150]);

        // Past-EOF clamp
        let got = read_pages(size, |p| pages[p].clone(), size - 20, 100);
        assert_eq!(got, &data[size - 20..]);
    }
}
