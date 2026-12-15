// `.crate` files (gzipped tarballs) and the manifests inside them.

use std::collections::BTreeMap;
use std::io::Read;

use flate2::read::GzDecoder;
use serde::Deserialize;
use tar::Archive;

use crate::cargo::resolve::DepSpec;

pub type Files = BTreeMap<String, Vec<u8>>;

/// The files of a `.crate`, relative to its top directory (`name-version/`).
pub fn unpack_crate(crate_bytes: &[u8]) -> Result<Files, String> {
    let mut archive = Archive::new(GzDecoder::new(crate_bytes));
    let mut files = BTreeMap::new();
    let entries = archive
        .entries()
        .map_err(|e| format!("failed to read crate tarball: {e}"))?;
    for entry in entries {
        let mut entry = entry.map_err(|e| format!("failed to read tar entry: {e}"))?;
        if !entry.header().entry_type().is_file() {
            continue;
        }
        let path = entry
            .path()
            .map_err(|e| format!("invalid tar path: {e}"))?
            .to_string_lossy()
            .into_owned();
        let rel = match path.find('/') {
            Some(idx) => &path[idx + 1..],
            None => path.as_str(),
        };
        if rel.is_empty() {
            continue;
        }
        let mut buf = Vec::new();
        entry
            .read_to_end(&mut buf)
            .map_err(|e| format!("failed to read tar entry {rel}: {e}"))?;
        files.insert(rel.to_string(), buf);
    }
    Ok(files)
}

#[derive(Debug, Clone)]
pub struct LibTarget {
    pub name: String,
    pub path: String,
    pub proc_macro: bool,
}

#[derive(Debug, Clone)]
pub struct CrateManifest {
    pub name: String,
    pub version: String,
    pub edition: String,
    pub lib: Option<LibTarget>,
    pub build: Option<String>,
    pub links: Option<String>,
    pub env: BTreeMap<String, String>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum BuildField {
    Bool(bool),
    Path(String),
}

#[derive(Deserialize)]
struct RawPackage {
    #[serde(default)]
    name: String,
    #[serde(default)]
    version: String,
    #[serde(default)]
    edition: Option<String>,
    #[serde(default)]
    build: Option<BuildField>,
    #[serde(default)]
    autobuild: Option<bool>,
    #[serde(default)]
    links: Option<String>,
    #[serde(default)]
    authors: Vec<String>,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    homepage: Option<String>,
    #[serde(default)]
    repository: Option<String>,
    #[serde(default)]
    license: Option<String>,
    #[serde(default, rename = "license-file")]
    license_file: Option<String>,
    #[serde(default, rename = "rust-version")]
    rust_version: Option<String>,
    #[serde(default)]
    readme: Option<toml::Value>,
}

#[derive(Default, Deserialize)]
struct RawLib {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    path: Option<String>,
    #[serde(default, rename = "proc-macro", alias = "proc_macro")]
    proc_macro: bool,
}

#[derive(Deserialize)]
struct RawCargoToml {
    package: RawPackage,
    #[serde(default)]
    lib: RawLib,
}

pub fn read_manifest(files: &Files) -> Result<CrateManifest, String> {
    let raw = files
        .get("Cargo.toml")
        .ok_or_else(|| "Cargo.toml missing from crate".to_string())?;
    let text = std::str::from_utf8(raw).map_err(|e| format!("Cargo.toml is not UTF-8: {e}"))?;
    let doc: RawCargoToml =
        toml::from_str(text).map_err(|e| format!("invalid Cargo.toml: {e}"))?;
    let pkg = doc.package;
    let edition = pkg.edition.unwrap_or_else(|| "2015".to_string());

    let lib_path = doc
        .lib
        .path
        .or_else(|| files.contains_key("src/lib.rs").then(|| "src/lib.rs".to_string()));
    let lib = lib_path.map(|path| LibTarget {
        name: doc.lib.name.unwrap_or_else(|| pkg.name.clone()).replace('-', "_"),
        path,
        proc_macro: doc.lib.proc_macro,
    });

    let build = match pkg.build {
        Some(BuildField::Bool(false)) => None,
        Some(BuildField::Path(p)) => Some(p),
        _ => (files.contains_key("build.rs") && pkg.autobuild.unwrap_or(true))
            .then(|| "build.rs".to_string()),
    };

    let mut parts = pkg.version.split(['.', '+', '-']);
    let major = parts.next().unwrap_or("").to_string();
    let minor = parts.next().unwrap_or("").to_string();
    let patch = parts.next().unwrap_or("").to_string();
    let pre = match pkg.version.find('-') {
        Some(idx) => pkg.version[idx + 1..]
            .split('+')
            .next()
            .unwrap_or("")
            .to_string(),
        None => String::new(),
    };

    let env = BTreeMap::from([
        ("CARGO_PKG_NAME".into(), pkg.name.clone()),
        ("CARGO_PKG_VERSION".into(), pkg.version.clone()),
        ("CARGO_PKG_VERSION_MAJOR".into(), major),
        ("CARGO_PKG_VERSION_MINOR".into(), minor),
        ("CARGO_PKG_VERSION_PATCH".into(), patch),
        ("CARGO_PKG_VERSION_PRE".into(), pre),
        ("CARGO_PKG_AUTHORS".into(), pkg.authors.join(":")),
        ("CARGO_PKG_DESCRIPTION".into(), pkg.description.unwrap_or_default()),
        ("CARGO_PKG_HOMEPAGE".into(), pkg.homepage.unwrap_or_default()),
        ("CARGO_PKG_REPOSITORY".into(), pkg.repository.unwrap_or_default()),
        ("CARGO_PKG_LICENSE".into(), pkg.license.unwrap_or_default()),
        ("CARGO_PKG_LICENSE_FILE".into(), pkg.license_file.unwrap_or_default()),
        ("CARGO_PKG_RUST_VERSION".into(), pkg.rust_version.unwrap_or_default()),
        (
            "CARGO_PKG_README".into(),
            pkg.readme
                .as_ref()
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .into(),
        ),
    ]);

    Ok(CrateManifest {
        name: pkg.name,
        version: pkg.version,
        edition,
        lib,
        build,
        links: pkg.links,
        env,
    })
}

#[derive(Deserialize)]
#[serde(untagged)]
enum SnippetDepEntry {
    Simple(String),
    Detailed(DetailedSnippetDep),
}

#[derive(Deserialize)]
struct DetailedSnippetDep {
    #[serde(default)]
    version: Option<String>,
    #[serde(default)]
    package: Option<String>,
    #[serde(default)]
    features: Vec<String>,
    #[serde(default = "default_true", rename = "default-features", alias = "default_features")]
    default_features: bool,
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    git: Option<String>,
}

fn default_true() -> bool {
    true
}

#[derive(Default, Deserialize)]
struct TargetTable {
    #[serde(default)]
    dependencies: BTreeMap<String, SnippetDepEntry>,
}

#[derive(Default, Deserialize)]
struct SnippetToml {
    #[serde(default)]
    dependencies: BTreeMap<String, SnippetDepEntry>,
    #[serde(default)]
    target: BTreeMap<String, TargetTable>,
}

/// Extracts the TOML body from cargo-script frontmatter at the top of a snippet:
///
/// ```text
/// ---
/// [dependencies]
/// rand = "0.8"
/// ---
/// ```
fn extract_frontmatter(code: &str) -> Option<&str> {
    // Optionally skip a shebang (but not an inner attribute, `#![...]`).
    let rest = if code.starts_with("#!") && !code.starts_with("#![") {
        let nl = code.find('\n')?;
        &code[nl + 1..]
    } else {
        code
    };
    let trimmed = rest.trim_start();
    if !trimmed.starts_with("---") {
        return None;
    }
    let after_open = trimmed.find('\n')? + 1;
    let body_and_rest = &trimmed[after_open..];
    let mut offset = 0;
    for line in body_and_rest.split('\n') {
        let stripped = line.strip_suffix('\r').unwrap_or(line);
        if stripped.starts_with("---") && stripped[3..].chars().all(|c| c == ' ' || c == '\t') {
            return Some(body_and_rest[..offset].trim_end_matches('\n'));
        }
        offset += line.len() + 1;
    }
    None
}

pub fn snippet_manifest(code: &str) -> Result<Option<Vec<DepSpec>>, String> {
    let Some(body) = extract_frontmatter(code) else {
        return Ok(None);
    };
    let doc: SnippetToml = toml::from_str(body).map_err(|e| format!("{e}"))?;
    let mut deps = Vec::new();
    let mut push_entries =
        |entries: BTreeMap<String, SnippetDepEntry>, target: Option<String>| -> Result<(), String> {
            for (name, entry) in entries {
                match entry {
                    SnippetDepEntry::Simple(req) => deps.push(DepSpec {
                        name,
                        package: None,
                        req,
                        features: Vec::new(),
                        default_features: true,
                        optional: false,
                        target: target.clone(),
                        kind: None,
                    }),
                    SnippetDepEntry::Detailed(d) => {
                        if d.path.is_some() || d.git.is_some() {
                            return Err(format!(
                                "dependency `{name}`: only crates.io dependencies are supported"
                            ));
                        }
                        deps.push(DepSpec {
                            name,
                            package: d.package,
                            req: d.version.unwrap_or_else(|| "*".to_string()),
                            features: d.features,
                            default_features: d.default_features,
                            optional: false,
                            target: target.clone(),
                            kind: None,
                        });
                    }
                }
            }
            Ok(())
        };

    push_entries(doc.dependencies, None)?;
    for (target, table) in doc.target {
        push_entries(table.dependencies, Some(target))?;
    }
    Ok(Some(deps))
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::write::GzEncoder;
    use flate2::Compression;

    #[test]
    fn reads_dependencies_from_frontmatter() {
        let code = "---\n[dependencies]\nrand = \"0.8\"\nserde = { version = \"1\", features = [\"derive\"] }\n---\nfn main() {}\n";
        let deps = snippet_manifest(code).unwrap().unwrap();
        let summary: Vec<_> = deps
            .iter()
            .map(|d| (d.name.as_str(), d.req.as_str(), d.features.clone()))
            .collect();
        assert_eq!(
            summary,
            vec![
                ("rand", "0.8", vec![]),
                ("serde", "1", vec!["derive".to_string()]),
            ]
        );
        assert!(snippet_manifest("fn main() {}\n").unwrap().is_none());
        let with_shebang = "#!/usr/bin/env cargo\n---\n[dependencies]\nx = \"1\"\n---\n";
        assert_eq!(snippet_manifest(with_shebang).unwrap().unwrap().len(), 1);
    }

    #[test]
    fn unpacks_crate_tarball() {
        let mut tar_buf = Vec::new();
        {
            let mut builder = tar::Builder::new(&mut tar_buf);
            let data = b"pub fn f() {}\n";
            let mut header = tar::Header::new_gnu();
            header.set_size(data.len() as u64);
            header.set_mode(0o644);
            header.set_cksum();
            builder
                .append_data(&mut header, "pkg-1.0.0/src/lib.rs", &data[..])
                .unwrap();
            builder.finish().unwrap();
        }
        let mut gz = GzEncoder::new(Vec::new(), Compression::default());
        std::io::Write::write_all(&mut gz, &tar_buf).unwrap();
        let compressed = gz.finish().unwrap();

        let files = unpack_crate(&compressed).unwrap();
        assert_eq!(files.keys().cloned().collect::<Vec<_>>(), vec!["src/lib.rs"]);
        assert_eq!(files["src/lib.rs"], b"pub fn f() {}\n");
    }
}
