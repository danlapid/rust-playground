// `cfg(...)` expressions in `[target.'cfg(...)'.dependencies]`, evaluated for the target
// using Cargo's own `cargo-platform` crate.

use std::str::FromStr;
use std::sync::OnceLock;

use cargo_platform::{Cfg, Ident, Platform};

pub const TARGET: &str = "wasm32-unknown-emscripten";

/// `rustc --print cfg --target wasm32-unknown-emscripten`, without `debug_assertions`.
pub const TARGET_CFG: &[(&str, Option<&str>)] = &[
    ("panic", Some("unwind")),
    ("target_abi", Some("")),
    ("target_arch", Some("wasm32")),
    ("target_endian", Some("little")),
    ("target_env", Some("")),
    ("target_family", Some("unix")),
    ("target_family", Some("wasm")),
    ("target_feature", Some("bulk-memory")),
    ("target_feature", Some("crt-static")),
    ("target_feature", Some("multivalue")),
    ("target_feature", Some("mutable-globals")),
    ("target_feature", Some("nontrapping-fptoint")),
    ("target_feature", Some("reference-types")),
    ("target_feature", Some("sign-ext")),
    ("target_has_atomic", Some("16")),
    ("target_has_atomic", Some("32")),
    ("target_has_atomic", Some("64")),
    ("target_has_atomic", Some("8")),
    ("target_has_atomic", Some("ptr")),
    ("target_os", Some("emscripten")),
    ("target_pointer_width", Some("32")),
    ("target_vendor", Some("unknown")),
    ("unix", None),
];

fn target_cfgs() -> &'static [Cfg] {
    static CFGS: OnceLock<Vec<Cfg>> = OnceLock::new();
    CFGS.get_or_init(|| {
        TARGET_CFG
            .iter()
            .map(|&(name, value)| {
                let ident = Ident {
                    name: name.to_string(),
                    raw: false,
                };
                match value {
                    Some(v) => Cfg::KeyPair(ident, v.to_string()),
                    None => Cfg::Name(ident),
                }
            })
            .collect()
    })
}

/// Whether a dependency's `target` (a triple or `cfg(...)`) applies to the target.
pub fn target_matches(target: Option<&str>) -> bool {
    let Some(t) = target else {
        return true;
    };
    Platform::from_str(t.trim())
        .map(|p| p.matches(TARGET, target_cfgs()))
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn evaluates_target_cfgs_for_wasm32_unknown_emscripten() {
        assert!(target_matches(Some("cfg(unix)")));
        assert!(!target_matches(Some("cfg(windows)")));
        assert!(target_matches(Some(
            r#"cfg(all(target_arch = "wasm32", not(target_os = "unknown")))"#
        )));
        assert!(!target_matches(Some(
            r#"cfg(any(target_os = "linux", target_os = "macos"))"#
        )));
        assert!(target_matches(Some("wasm32-unknown-emscripten")));
        assert!(!target_matches(Some("x86_64-unknown-linux-gnu")));
    }
}
