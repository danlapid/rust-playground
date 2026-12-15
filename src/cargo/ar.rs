// Minimal rlib stubbing using the `ar` crate: keeps only the `lib.rmeta` member so
// rustc running with `-Zno-link` doesn't need the crate's object code (which goes to
// the linker Worker instead).

use std::io::Read;

use ar::{Archive, Builder, Header};

/// Returns an `ar` archive containing only the original rlib's `lib.rmeta` member.
pub fn stub_rlib(rlib: &[u8]) -> Result<Vec<u8>, String> {
    let mut archive = Archive::new(rlib);
    while let Some(entry) = archive.next_entry() {
        let mut entry = entry.map_err(|e| format!("invalid ar archive: {e}"))?;
        if entry.header().identifier() == b"lib.rmeta" {
            let mut rmeta = Vec::new();
            entry
                .read_to_end(&mut rmeta)
                .map_err(|e| format!("failed to read lib.rmeta: {e}"))?;
            let mut out = Vec::new();
            {
                let mut builder = Builder::new(&mut out);
                let mut header = Header::new(b"lib.rmeta".to_vec(), rmeta.len() as u64);
                header.set_mode(0o644);
                builder
                    .append(&header, rmeta.as_slice())
                    .map_err(|e| format!("failed to write stub rlib: {e}"))?;
            }
            return Ok(out);
        }
    }
    Err("rlib has no lib.rmeta".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_object_members_keeping_lib_rmeta() {
        let mut rlib = Vec::new();
        {
            let mut builder = Builder::new(&mut rlib);
            builder
                .append(&Header::new(b"foo.o".to_vec(), 12), &b"object-bytes"[..])
                .unwrap();
            builder
                .append(&Header::new(b"lib.rmeta".to_vec(), 6), &b"rmeta!"[..])
                .unwrap();
        }

        let stub = stub_rlib(&rlib).unwrap();
        let mut archive = Archive::new(stub.as_slice());
        let mut names = Vec::new();
        let mut rmeta = Vec::new();
        while let Some(entry) = archive.next_entry() {
            let mut entry = entry.unwrap();
            names.push(String::from_utf8_lossy(entry.header().identifier()).into_owned());
            entry.read_to_end(&mut rmeta).unwrap();
        }
        assert_eq!(names, vec!["lib.rmeta"]);
        assert_eq!(rmeta, b"rmeta!");
    }
}
