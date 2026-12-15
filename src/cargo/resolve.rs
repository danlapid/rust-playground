// Dependency resolution: versions and features, roughly as Cargo does it for one target
// (build scripts and proc macros also run on wasm32-unknown-emscripten here, so host and
// target dependencies unify into one graph).

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};

use serde::{Deserialize, Serialize};

use crate::cargo::cfg::target_matches;
use crate::cargo::registry::{IndexDep, IndexEntry, Registry};
use crate::cargo::semver::{compat_key, matches, normalize_version, parse_req, parse_version, Version};

/// The Rust version of the playground's compiler, for `rust-version`-aware resolution.
fn rust_version() -> Version {
    parse_version("1.98.1").unwrap()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DepSpec {
    /// The name the dependent uses for it (the key in `[dependencies]`).
    pub name: String,
    /// The crate on crates.io, if renamed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub package: Option<String>,
    pub req: String,
    #[serde(default)]
    pub features: Vec<String>,
    #[serde(default = "default_true")]
    pub default_features: bool,
    #[serde(default)]
    pub optional: bool,
    #[serde(default)]
    pub target: Option<String>,
    #[serde(default)]
    pub kind: Option<String>,
}

fn default_true() -> bool {
    true
}

impl From<&IndexDep> for DepSpec {
    fn from(d: &IndexDep) -> Self {
        Self {
            name: d.name.clone(),
            package: d.package.clone(),
            req: d.req.clone(),
            features: d.features.clone(),
            default_features: d.default_features,
            optional: d.optional,
            target: d.target.clone(),
            kind: d.kind.clone(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Edge {
    /// The dependency's name in the dependent (`--extern` name, if it was renamed).
    pub name: String,
    pub renamed: bool,
    pub id: String,
    pub kind: String, // "normal" | "build"
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Package {
    pub id: String,
    pub name: String,
    pub version: String,
    pub entry: IndexEntry,
    pub features: Vec<String>,
    pub deps: Vec<Edge>,
}

#[derive(Debug, Clone)]
pub struct Resolution {
    pub root: Vec<Edge>,
    pub packages: BTreeMap<String, Package>,
}

struct Node {
    entry: IndexEntry,
    version: Version,
    features: BTreeSet<String>,
    enabled_optional: HashSet<String>,
    /// Features to enable on a dependency (by name in this package) once it is active.
    dep_features: HashMap<String, BTreeSet<String>>,
    edges: BTreeMap<String, Edge>,
}

enum ResolveOutcome {
    Done(Resolution),
    Restart,
}

fn applicable(d: &DepSpec) -> bool {
    d.kind.as_deref() != Some("dev") && target_matches(d.target.as_deref())
}

pub async fn resolve(registry: &dyn Registry, root_deps: &[DepSpec]) -> Result<Resolution, String> {
    let mut preferred: HashMap<String, String> = HashMap::new();
    for attempt in 0..=20 {
        match resolve_once(registry, root_deps, &mut preferred).await? {
            ResolveOutcome::Done(res) => return Ok(res),
            ResolveOutcome::Restart => {
                if attempt == 20 {
                    return Err("dependency resolution exceeded restart limit".to_string());
                }
            }
        }
    }
    unreachable!()
}

struct PendingActivation {
    parent_id: Option<String>,
    dep: DepSpec,
}

async fn resolve_once(
    registry: &dyn Registry,
    root_deps: &[DepSpec],
    preferred: &mut HashMap<String, String>,
) -> Result<ResolveOutcome, String> {
    let mut nodes: BTreeMap<String, Node> = BTreeMap::new();
    let mut reqs_by_slot: HashMap<String, Vec<String>> = HashMap::new();
    let mut queue: VecDeque<PendingActivation> = VecDeque::new();
    let mut root: Vec<Edge> = Vec::new();
    let rust_ver = rust_version();

    let enqueue = |queue: &mut VecDeque<PendingActivation>,
                   parent_id: Option<String>,
                   dep: DepSpec| {
        let crate_name = dep.package.as_deref().unwrap_or(&dep.name);
        registry.prefetch(crate_name);
        queue.push_back(PendingActivation { parent_id, dep });
    };

    for dep in root_deps {
        if applicable(dep) {
            enqueue(&mut queue, None, dep.clone());
        }
    }

    while let Some(PendingActivation { parent_id, dep }) = queue.pop_front() {
        let crate_name = dep.package.as_deref().unwrap_or(&dep.name);
        let parsed_req = parse_req(&dep.req)?;

        // Check if an already-picked node satisfies this requirement.
        let existing_id = nodes
            .iter()
            .find(|(_, node)| node.entry.name == crate_name && matches(&parsed_req, &node.version))
            .map(|(id, _)| id.clone());

        let node_id = if let Some(id) = existing_id {
            id
        } else {
            let versions = registry.versions(crate_name).await?;
            let mut candidates: Vec<(&IndexEntry, Version)> = Vec::new();
            for e in versions.iter() {
                if e.yanked {
                    continue;
                }
                if let Ok(v) = parse_version(&e.vers) {
                    if matches(&parsed_req, &v) {
                        candidates.push((e, v));
                    }
                }
            }
            candidates.sort_by(|a, b| b.1.cmp(&a.1));
            if candidates.is_empty() {
                return Err(format!("no version of `{crate_name}` matches `{}`", dep.req));
            }
            let supported: Vec<_> = candidates
                .iter()
                .filter(|(e, _)| match &e.rust_version {
                    None => true,
                    Some(rv) => parse_version(&normalize_version(rv))
                        .map(|v| v <= rust_ver)
                        .unwrap_or(true),
                })
                .cloned()
                .collect();
            let mut chosen = if !supported.is_empty() {
                supported[0].clone()
            } else {
                candidates[0].clone()
            };

            let slot = format!("{crate_name}@{}", compat_key(&chosen.1));
            if let Some(pin) = preferred.get(&slot) {
                if let Some(pinned) = candidates.iter().find(|(e, _)| &e.vers == pin) {
                    chosen = pinned.clone();
                }
            }

            let reqs = reqs_by_slot.entry(slot.clone()).or_default();
            reqs.push(dep.req.clone());

            let same_slot = nodes.values().any(|n| {
                n.entry.name == crate_name && compat_key(&n.version) == compat_key(&chosen.1)
            });
            if same_slot {
                let all_reqs: Result<Vec<_>, _> = reqs.iter().map(|r| parse_req(r)).collect();
                let all_reqs = all_reqs?;
                let both = candidates
                    .iter()
                    .find(|(_, v)| all_reqs.iter().all(|r| matches(r, v)));
                let Some((both_entry, _)) = both else {
                    return Err(format!(
                        "conflicting requirements for `{crate_name}`: {}",
                        reqs.join(", ")
                    ));
                };
                preferred.insert(slot, both_entry.vers.clone());
                return Ok(ResolveOutcome::Restart);
            }

            let id = format!("{crate_name}@{}", chosen.0.vers);
            let initial_deps: Vec<DepSpec> = chosen
                .0
                .deps
                .iter()
                .map(DepSpec::from)
                .filter(|d| !d.optional && applicable(d))
                .collect();
            nodes.insert(
                id.clone(),
                Node {
                    entry: chosen.0.clone(),
                    version: chosen.1,
                    features: BTreeSet::new(),
                    enabled_optional: HashSet::new(),
                    dep_features: HashMap::new(),
                    edges: BTreeMap::new(),
                },
            );
            for child_dep in initial_deps {
                enqueue(&mut queue, Some(id.clone()), child_dep);
            }
            id
        };

        let kind = if dep.kind.as_deref() == Some("build") {
            "build".to_string()
        } else {
            "normal".to_string()
        };
        let renamed = dep.package.as_deref().is_some_and(|p| p != dep.name);
        let edge = Edge {
            name: dep.name.clone(),
            renamed,
            id: node_id.clone(),
            kind: kind.clone(),
        };

        let parent_dep_features: Vec<String> = if let Some(ref pid) = parent_id {
            let parent = nodes.get_mut(pid).unwrap();
            parent.edges.insert(format!("{kind}:{}", dep.name), edge);
            parent
                .dep_features
                .get(&dep.name)
                .map(|s| s.iter().cloned().collect())
                .unwrap_or_default()
        } else {
            root.push(edge);
            Vec::new()
        };

        let has_default = nodes[&node_id].entry.features.contains_key("default");
        if dep.default_features && has_default {
            enable_feature(&mut nodes, &mut queue, registry, &node_id, "default")?;
        }
        for f in &dep.features {
            enable_feature(&mut nodes, &mut queue, registry, &node_id, f)?;
        }
        for f in &parent_dep_features {
            enable_feature(&mut nodes, &mut queue, registry, &node_id, f)?;
        }
    }

    let mut packages = BTreeMap::new();
    for (id, node) in nodes {
        packages.insert(
            id.clone(),
            Package {
                id,
                name: node.entry.name.clone(),
                version: node.entry.vers.clone(),
                entry: node.entry,
                features: node.features.into_iter().collect(),
                deps: node.edges.into_values().collect(),
            },
        );
    }

    Ok(ResolveOutcome::Done(Resolution { root, packages }))
}

fn enable_optional(
    nodes: &mut BTreeMap<String, Node>,
    queue: &mut VecDeque<PendingActivation>,
    registry: &dyn Registry,
    node_id: &str,
    name: &str,
) {
    let to_activate: Vec<DepSpec> = {
        let node = nodes.get_mut(node_id).unwrap();
        if !node.enabled_optional.insert(name.to_string()) {
            return;
        }
        node.entry
            .deps
            .iter()
            .map(DepSpec::from)
            .filter(|d| d.name == name && d.optional && applicable(d))
            .collect()
    };
    for dep in to_activate {
        let crate_name = dep.package.as_deref().unwrap_or(&dep.name);
        registry.prefetch(crate_name);
        queue.push_back(PendingActivation {
            parent_id: Some(node_id.to_string()),
            dep,
        });
    }
}

fn enable_dep_feature(
    nodes: &mut BTreeMap<String, Node>,
    queue: &mut VecDeque<PendingActivation>,
    registry: &dyn Registry,
    node_id: &str,
    dep_name: &str,
    feature: &str,
) -> Result<(), String> {
    let target_ids: Vec<String> = {
        let node = nodes.get_mut(node_id).unwrap();
        node.dep_features
            .entry(dep_name.to_string())
            .or_default()
            .insert(feature.to_string());
        node.edges
            .values()
            .filter(|e| e.name == dep_name)
            .map(|e| e.id.clone())
            .collect()
    };
    for tid in target_ids {
        enable_feature(nodes, queue, registry, &tid, feature)?;
    }
    Ok(())
}

fn enable_feature(
    nodes: &mut BTreeMap<String, Node>,
    queue: &mut VecDeque<PendingActivation>,
    registry: &dyn Registry,
    node_id: &str,
    feature: &str,
) -> Result<(), String> {
    let (values, explicit_deps, opt_deps) = {
        let node = nodes.get_mut(node_id).unwrap();
        if node.features.contains(feature) {
            return Ok(());
        }
        let table = &node.entry.features;
        let explicit_deps: HashSet<String> = table
            .values()
            .flatten()
            .filter_map(|v| v.strip_prefix("dep:").map(String::from))
            .collect();
        let opt_deps: HashSet<String> = node
            .entry
            .deps
            .iter()
            .filter(|d| d.optional)
            .map(|d| d.name.clone())
            .collect();
        if !table.contains_key(feature) && !(opt_deps.contains(feature) && !explicit_deps.contains(feature)) {
            return Err(format!(
                "`{}` {} has no feature `{feature}`",
                node.entry.name, node.entry.vers
            ));
        }
        node.features.insert(feature.to_string());
        let values = table
            .get(feature)
            .cloned()
            .unwrap_or_else(|| vec![format!("dep:{feature}")]);
        (values, explicit_deps, opt_deps)
    };

    for value in values {
        if let Some(opt_name) = value.strip_prefix("dep:") {
            enable_optional(nodes, queue, registry, node_id, opt_name);
        } else if let Some(slash) = value.find('/') {
            let (dep_part, feat_part) = (&value[..slash], &value[slash + 1..]);
            let (dep_name, weak) = match dep_part.strip_suffix('?') {
                Some(n) => (n, true),
                None => (dep_part, false),
            };
            if !weak && opt_deps.contains(dep_name) {
                let in_table = nodes[node_id].entry.features.contains_key(dep_name);
                if !explicit_deps.contains(dep_name) && in_table {
                    enable_feature(nodes, queue, registry, node_id, dep_name)?;
                }
                enable_optional(nodes, queue, registry, node_id, dep_name);
            }
            enable_dep_feature(nodes, queue, registry, node_id, dep_name, feat_part)?;
        } else {
            enable_feature(nodes, queue, registry, node_id, &value)?;
        }
    }
    Ok(())
}

/// Packages ordered so that every package comes after its dependencies.
pub fn build_order(resolution: &Resolution) -> Vec<&Package> {
    let mut order = Vec::new();
    let mut seen = HashSet::new();
    fn visit<'a>(
        id: &str,
        resolution: &'a Resolution,
        seen: &mut HashSet<String>,
        order: &mut Vec<&'a Package>,
    ) {
        if !seen.insert(id.to_string()) {
            return;
        }
        let pkg = &resolution.packages[id];
        for dep in &pkg.deps {
            visit(&dep.id, resolution, seen, order);
        }
        order.push(pkg);
    }
    for edge in &resolution.root {
        visit(&edge.id, resolution, &mut seen, &mut order);
    }
    order
}

#[cfg(test)]
mod tests {
    use std::rc::Rc;
    use std::task::{Context, Poll, Waker};

    fn block_on<F: std::future::Future>(f: F) -> F::Output {
        let mut f = std::pin::pin!(f);
        let waker = Waker::noop();
        let mut cx = Context::from_waker(waker);
        loop {
            if let Poll::Ready(v) = f.as_mut().poll(&mut cx) {
                return v;
            }
        }
    }

    use super::*;
    use crate::cargo::registry::BoxFut;

    struct FakeRegistry {
        crates: HashMap<String, Vec<IndexEntry>>,
    }

    impl Registry for FakeRegistry {
        fn versions(&self, name: &str) -> BoxFut<'_, Result<Rc<Vec<IndexEntry>>, String>> {
            let res = self
                .crates
                .get(name)
                .cloned()
                .map(Rc::new)
                .ok_or_else(|| format!("no crate {name}"));
            Box::pin(async move { res })
        }

        fn download<'a>(&'a self, _entry: &'a IndexEntry) -> BoxFut<'a, Result<Vec<u8>, String>> {
            Box::pin(async { Err("not here".to_string()) })
        }
    }

    fn make_dep(name: &str, req: &str) -> IndexDep {
        IndexDep {
            name: name.into(),
            req: req.into(),
            features: vec![],
            optional: false,
            default_features: true,
            target: None,
            kind: Some("normal".into()),
            package: None,
        }
    }

    fn make_entry(name: &str, vers: &str) -> IndexEntry {
        IndexEntry {
            name: name.into(),
            vers: vers.into(),
            deps: vec![],
            cksum: String::new(),
            features: BTreeMap::new(),
            features2: None,
            yanked: false,
            links: None,
            rust_version: None,
        }
    }

    fn root_dep(name: &str, req: &str) -> DepSpec {
        DepSpec {
            name: name.into(),
            package: None,
            req: req.into(),
            features: vec![],
            default_features: true,
            optional: false,
            target: None,
            kind: None,
        }
    }

    #[test]
    fn picks_newest_matching_version_and_unifies_features() {
        let mut crates = HashMap::new();
        let mut app = make_entry("app", "1.0.0");
        let mut d_lib = make_dep("lib", "1");
        d_lib.features = vec!["a".into()];
        app.deps = vec![d_lib, make_dep("mid", "1")];
        crates.insert("app".into(), vec![app]);

        let mut mid = make_entry("mid", "1.0.0");
        let mut d_lib2 = make_dep("lib", "1.1");
        d_lib2.features = vec!["b".into()];
        d_lib2.default_features = false;
        mid.deps = vec![d_lib2];
        crates.insert("mid".into(), vec![mid]);

        let mut lib10 = make_entry("lib", "1.0.0");
        lib10.features.insert("default".into(), vec![]);
        lib10.features.insert("a".into(), vec![]);
        lib10.features.insert("b".into(), vec![]);
        let mut lib12 = make_entry("lib", "1.2.0");
        lib12.features.insert("default".into(), vec!["std".into()]);
        lib12.features.insert("std".into(), vec![]);
        lib12.features.insert("a".into(), vec![]);
        lib12.features.insert("b".into(), vec![]);
        let mut lib13 = make_entry("lib", "1.3.0");
        lib13.yanked = true;
        let lib20 = make_entry("lib", "2.0.0");
        crates.insert("lib".into(), vec![lib10, lib12, lib13, lib20]);

        let reg = FakeRegistry { crates };
        let r = block_on(resolve(&reg, &[root_dep("app", "1")])).unwrap();
        let keys: Vec<_> = r.packages.keys().cloned().collect();
        assert_eq!(keys, vec!["app@1.0.0", "lib@1.2.0", "mid@1.0.0"]);
        assert_eq!(r.packages["lib@1.2.0"].features, vec!["a", "b", "default", "std"]);
        let order: Vec<_> = build_order(&r).into_iter().map(|p| p.name.as_str()).collect();
        assert_eq!(order, vec!["lib", "mid", "app"]);
    }

    #[test]
    fn enables_optional_dependencies_through_features() {
        let mut crates = HashMap::new();
        let mut app = make_entry("app", "1.0.0");
        app.features.insert("default".into(), vec!["json".into()]);
        app.features
            .insert("json".into(), vec!["dep:serde_json".into(), "log?/std".into()]);
        app.features.insert("fast".into(), vec!["simd/avx".into()]);
        let mut d_sj = make_dep("serde_json", "1");
        d_sj.optional = true;
        let mut d_simd = make_dep("simd", "1");
        d_simd.optional = true;
        let mut d_log = make_dep("log", "1");
        d_log.optional = true;
        let mut d_win = make_dep("winapi", "1");
        d_win.target = Some("cfg(windows)".into());
        let mut d_dev = make_dep("tester", "1");
        d_dev.kind = Some("dev".into());
        app.deps = vec![d_sj, d_simd, d_log, d_win, d_dev];
        crates.insert("app".into(), vec![app]);
        crates.insert("serde_json".into(), vec![make_entry("serde_json", "1.0.0")]);
        let mut simd = make_entry("simd", "1.0.0");
        simd.features.insert("avx".into(), vec![]);
        crates.insert("simd".into(), vec![simd]);
        let mut log = make_entry("log", "1.0.0");
        log.features.insert("std".into(), vec![]);
        crates.insert("log".into(), vec![log]);
        crates.insert("winapi".into(), vec![make_entry("winapi", "1.0.0")]);
        crates.insert("tester".into(), vec![make_entry("tester", "1.0.0")]);

        let reg = FakeRegistry { crates };
        let plain = block_on(resolve(&reg, &[root_dep("app", "1")])).unwrap();
        assert_eq!(
            plain.packages.keys().cloned().collect::<Vec<_>>(),
            vec!["app@1.0.0", "serde_json@1.0.0"]
        );

        let mut fast_req = root_dep("app", "1");
        fast_req.features = vec!["fast".into()];
        fast_req.default_features = false;
        let fast = block_on(resolve(&reg, &[fast_req])).unwrap();
        assert_eq!(
            fast.packages.keys().cloned().collect::<Vec<_>>(),
            vec!["app@1.0.0", "simd@1.0.0"]
        );
        assert_eq!(fast.packages["simd@1.0.0"].features, vec!["avx"]);

        let mut both_req = root_dep("app", "1");
        both_req.features = vec!["log".into()];
        let both = block_on(resolve(&reg, &[both_req])).unwrap();
        assert_eq!(both.packages["log@1.0.0"].features, vec!["std"]);
    }

    #[test]
    fn settles_one_version_per_compatible_range() {
        let mut crates = HashMap::new();
        let mut a = make_entry("a", "1.0.0");
        a.deps = vec![make_dep("x", "1.0")];
        let mut b = make_entry("b", "1.0.0");
        b.deps = vec![make_dep("x", "=1.1.0")];
        crates.insert("a".into(), vec![a]);
        crates.insert("b".into(), vec![b]);
        crates.insert(
            "x".into(),
            vec![
                make_entry("x", "1.0.0"),
                make_entry("x", "1.1.0"),
                make_entry("x", "1.2.0"),
                make_entry("x", "2.0.0"),
            ],
        );

        let reg = FakeRegistry { crates };
        let r = block_on(resolve(
            &reg,
            &[root_dep("a", "1"), root_dep("b", "1"), root_dep("x", "2")],
        ))
        .unwrap();
        let xs: Vec<_> = r
            .packages
            .keys()
            .filter(|k| k.starts_with("x@"))
            .cloned()
            .collect();
        assert_eq!(xs, vec!["x@1.1.0", "x@2.0.0"]);
    }

    #[test]
    fn keeps_renames_and_skips_newer_rust_version() {
        let mut crates = HashMap::new();
        let mut app = make_entry("app", "1.0.0");
        let mut d = make_dep("rand_old", "0.7");
        d.package = Some("rand".into());
        app.deps = vec![d];
        crates.insert("app".into(), vec![app]);

        let r73 = make_entry("rand", "0.7.3");
        let mut r74 = make_entry("rand", "0.7.4");
        r74.rust_version = Some("1.99".into());
        crates.insert("rand".into(), vec![r73, r74]);

        let reg = FakeRegistry { crates };
        let r = block_on(resolve(&reg, &[root_dep("app", "1")])).unwrap();
        assert_eq!(
            r.packages["app@1.0.0"].deps,
            vec![Edge {
                name: "rand_old".into(),
                renamed: true,
                id: "rand@0.7.3".into(),
                kind: "normal".into(),
            }]
        );
    }
}
