// Compile-time facts, shared between `build.rs` and the crate.
//
// `build.rs` pulls this file in with `include!` (it cannot depend on the
// crate), and the same function is unit-tested here against the real
// `Cargo.lock`. That way the version `config capabilities` prints is the
// version Cargo actually resolved — not `CARGO_PKG_VERSION`, which is this
// project's own version and used to be printed under an `idevice` label.

/// Extract the resolved version of `package` from a `Cargo.lock`.
///
/// `Cargo.lock` is TOML, but the shape we need is two adjacent key/value
/// lines inside a `[[package]]` table, and a full TOML parser is not worth a
/// build dependency. Returns `None` when the package is absent or the block
/// is malformed, so the caller can report `unknown` instead of inventing a
/// version.
// Included by `build.rs` via `include!` (build scripts cannot depend on the
// crate), so the only in-crate readers are the unit tests below.
#[allow(dead_code)]
pub fn locked_package_version(lock: &str, package: &str) -> Option<String> {
    let want = format!("name = \"{package}\"");
    let mut lines = lock.lines();
    while let Some(line) = lines.next() {
        if line.trim() != want {
            continue;
        }
        for next in lines.by_ref() {
            let next = next.trim();
            if next.starts_with('[') {
                // Next package table started before a version line: the
                // block was malformed.
                break;
            }
            if let Some(rest) = next.strip_prefix("version = \"") {
                return rest.strip_suffix('"').map(str::to_string);
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_idevice_version_cargo_resolved() {
        // The real lock file, not a fixture: the point of this function is
        // that the reported version tracks `cargo update`.
        let lock = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/Cargo.lock"))
            .expect("Cargo.lock is part of the repository");
        let version = locked_package_version(&lock, "idevice")
            .expect("idevice is a direct dependency and must be locked");
        assert!(
            version.split('.').count() >= 2,
            "not a version: {version:?}"
        );
    }

    #[test]
    fn a_missing_package_is_none_not_a_neighbouring_version() {
        let lock = "[[package]]\nname = \"idevice\"\nversion = \"9.9.9\"\n\n\
                    [[package]]\nname = \"idevice-other\"\nversion = \"1.0.0\"\n";
        assert_eq!(
            locked_package_version(lock, "idevice"),
            Some("9.9.9".to_string())
        );
        assert_eq!(
            locked_package_version(lock, "idevice-other"),
            Some("1.0.0".into())
        );
        assert_eq!(locked_package_version(lock, "idevice-nope"), None);
    }

    #[test]
    fn a_name_without_a_version_line_is_none() {
        let lock = "[[package]]\nname = \"idevice\"\n\n[[package]]\nversion = \"1.0.0\"\n";
        assert_eq!(locked_package_version(lock, "idevice"), None);
    }
}
