use std::cmp::Ordering;
use std::fmt;
use std::path::Path;

use objc2_foundation::{NSBundle, NSString};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SemVer {
    pub major: u64,
    pub minor: u64,
    pub patch: u64,
}

impl SemVer {
    /// Parses a stable `MAJOR.MINOR.PATCH` version string (with optional leading `v`).
    /// Pre-release (`-rc.1`) and build metadata (`+...`) strings return `None`.
    pub fn parse(raw: &str) -> Option<Self> {
        let trimmed = raw.trim();
        let cleaned = trimmed
            .strip_prefix('v')
            .or_else(|| trimmed.strip_prefix('V'))
            .unwrap_or(trimmed);
        if cleaned.contains('-') || cleaned.contains('+') {
            return None;
        }
        let mut parts = cleaned.split('.');
        let major = parse_numeric_part(parts.next()?)?;
        let minor = parse_numeric_part(parts.next()?)?;
        let patch = parse_numeric_part(parts.next()?)?;
        if parts.next().is_some() {
            return None;
        }
        Some(Self {
            major,
            minor,
            patch,
        })
    }

    pub fn as_tag(self) -> String {
        format!("v{self}")
    }
}

fn parse_numeric_part(part: &str) -> Option<u64> {
    if part.is_empty() || !part.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    part.parse().ok()
}

impl Ord for SemVer {
    fn cmp(&self, other: &Self) -> Ordering {
        (self.major, self.minor, self.patch).cmp(&(other.major, other.minor, other.patch))
    }
}

impl PartialOrd for SemVer {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl fmt::Display for SemVer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)
    }
}

pub fn current_platform_key() -> &'static str {
    #[cfg(target_arch = "aarch64")]
    {
        "macos-arm64"
    }
    #[cfg(target_arch = "x86_64")]
    {
        "macos-x86_64"
    }
    #[cfg(not(any(target_arch = "aarch64", target_arch = "x86_64")))]
    {
        "macos-unknown"
    }
}

pub fn current_arch() -> &'static str {
    #[cfg(target_arch = "aarch64")]
    {
        "arm64"
    }
    #[cfg(target_arch = "x86_64")]
    {
        "x86_64"
    }
    #[cfg(not(any(target_arch = "aarch64", target_arch = "x86_64")))]
    {
        "unknown"
    }
}

fn bundle_short_version() -> Option<String> {
    let bundle = NSBundle::mainBundle();
    let bundle_path = bundle.bundlePath().to_string();
    if Path::new(&bundle_path).extension().and_then(|e| e.to_str()) != Some("app") {
        return None;
    }
    let info = bundle.infoDictionary()?;
    let key = NSString::from_str("CFBundleShortVersionString");
    let value = info.objectForKey(&key)?;
    let ns_str = value.downcast::<NSString>().ok()?;
    let ver = ns_str.to_string();
    SemVer::parse(&ver).map(|v| v.to_string())
}

pub fn current_version_string() -> String {
    if let Some(ver) = bundle_short_version() {
        return ver;
    }
    if let Some(ver) = option_env!("DEVICIT_VERSION") {
        if let Some(parsed) = SemVer::parse(ver) {
            return parsed.to_string();
        }
    }
    env!("CARGO_PKG_VERSION").to_string()
}

pub fn current_version() -> SemVer {
    SemVer::parse(&current_version_string()).unwrap_or(SemVer {
        major: 0,
        minor: 1,
        patch: 0,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_valid_semver_with_and_without_v_prefix() {
        assert_eq!(
            SemVer::parse("0.1.0"),
            Some(SemVer {
                major: 0,
                minor: 1,
                patch: 0
            })
        );
        assert_eq!(
            SemVer::parse("v1.12.3"),
            Some(SemVer {
                major: 1,
                minor: 12,
                patch: 3
            })
        );
        assert_eq!(
            SemVer::parse("  V2.0.5  "),
            Some(SemVer {
                major: 2,
                minor: 0,
                patch: 5
            })
        );
    }

    #[test]
    fn rejects_prerelease_and_malformed_versions() {
        assert_eq!(SemVer::parse("1.0.0-rc.1"), None);
        assert_eq!(SemVer::parse("1.0.0+build.1"), None);
        assert_eq!(SemVer::parse("1.0"), None);
        assert_eq!(SemVer::parse("1.0.0.0"), None);
        assert_eq!(SemVer::parse("latest"), None);
        assert_eq!(SemVer::parse(""), None);
    }

    #[test]
    fn orders_semver_numerically() {
        let a = SemVer::parse("v0.2.0").unwrap();
        let b = SemVer::parse("v0.9.9").unwrap();
        let c = SemVer::parse("v0.10.0").unwrap();
        let d = SemVer::parse("v1.0.0").unwrap();
        assert!(a < b);
        assert!(b < c);
        assert!(c < d);
        assert_eq!(c.as_tag(), "v0.10.0");
    }
}
