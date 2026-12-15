// Versions and version requirements, with Cargo's semantics.

pub use semver::{Version, VersionReq};

pub fn parse_version(s: &str) -> Result<Version, String> {
    Version::parse(s.trim()).map_err(|e| format!("invalid version: {s} ({e})"))
}

pub fn parse_req(s: &str) -> Result<VersionReq, String> {
    let trimmed = s.trim();
    if trimmed.is_empty() || trimmed == "*" {
        return Ok(VersionReq::STAR);
    }
    VersionReq::parse(trimmed).map_err(|e| format!("invalid version requirement: {s} ({e})"))
}

pub fn matches(req: &VersionReq, v: &Version) -> bool {
    req.matches(v)
}

/// Versions that Cargo considers compatible share a key, and only one version per key is
/// built: `1.x.y` -> `1`, `0.3.y` -> `0.3`, `0.0.4` -> `0.0.4`.
pub fn compat_key(v: &Version) -> String {
    if v.major > 0 {
        format!("{}", v.major)
    } else if v.minor > 0 {
        format!("0.{}", v.minor)
    } else {
        format!("0.0.{}", v.patch)
    }
}

/// `rust-version` may omit the minor or patch.
pub fn normalize_version(s: &str) -> String {
    let mut parts: Vec<&str> = s.trim().split('.').collect();
    while parts.len() < 3 {
        parts.push("0");
    }
    parts[..3].join(".")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn m(req: &str, v: &str) -> bool {
        matches(&parse_req(req).unwrap(), &parse_version(v).unwrap())
    }

    #[test]
    fn follows_cargo_requirement_semantics() {
        assert_eq!([m("1.2.3", "1.9.0"), m("1.2.3", "2.0.0"), m("1.2.3", "1.2.2")], [true, false, false]);
        assert_eq!([m("0.2.3", "0.2.9"), m("0.2.3", "0.3.0")], [true, false]);
        assert_eq!([m("0.0.3", "0.0.3"), m("0.0.3", "0.0.4")], [true, false]);
        assert_eq!(
            [m("~1.2", "1.2.9"), m("~1.2", "1.3.0"), m("=1.2", "1.2.5"), m("=1.2.3", "1.2.4")],
            [true, false, true, false]
        );
        assert_eq!(
            [m(">=1.0, <1.5", "1.4.9"), m(">=1.0, <1.5", "1.5.0"), m("*", "7.0.0"), m("1.*", "1.8.0")],
            [true, false, true, true]
        );
        assert_eq!([m(">1.2", "1.2.9"), m(">1.2", "1.3.0"), m("<=1.2", "1.2.9")], [false, true, true]);
    }

    #[test]
    fn only_matches_requested_prereleases() {
        assert!(!m("1", "1.5.0-beta.1"));
        assert!(m("1.5.0-beta.1", "1.5.0-beta.2"));
        assert!(m("1.5.0-beta.1", "1.5.0"));
    }
}
