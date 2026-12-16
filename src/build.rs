//! What this build is: its version, git commit and source folder, stamped at
//! compile time by `build.rs`. Binary-private, not part of the port.

/// The crate version, e.g. `0.2.0`.
#[allow(dead_code)] // read by the update check
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Full git commit hash this build came from, or `unknown`.
#[allow(dead_code)] // read by the update check
pub const COMMIT: &str = env!("PTC_COMMIT");

/// Commit date as `YYYY-MM-DD`, or `unknown`.
#[allow(dead_code)] // read by the update check
pub const COMMIT_DATE: &str = env!("PTC_COMMIT_DATE");

/// True if the source differed from the commit when the stamp was made.
#[allow(dead_code)] // read by the update check
pub const DIRTY: bool = !env!("PTC_DIRTY").is_empty();

/// The folder the source was built from.
#[allow(dead_code)] // read by the update check
pub const SOURCE_DIR: &str = env!("PTC_SOURCE_DIR");

/// What `ptc --version` prints after the name, e.g.
/// `0.2.0 (c3c8eb9 2026-12-16)`, `0.2.0 (c3c8eb9 2026-12-16, modified)` or
/// `0.2.0 (unknown)`. A constant, so clap can take it as `version`.
pub const VERSION_LINE: &str = concat!(env!("CARGO_PKG_VERSION"), " (", env!("PTC_STAMP"), ")");

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_line_has_the_version_and_a_stamp() {
        assert_eq!(VERSION, env!("CARGO_PKG_VERSION"));
        let stamp = VERSION_LINE
            .strip_prefix(VERSION)
            .and_then(|s| s.strip_prefix(" ("))
            .and_then(|s| s.strip_suffix(')'))
            .expect("version (stamp)");
        if COMMIT == "unknown" {
            assert_eq!(stamp, "unknown");
        } else {
            let short = &COMMIT[..7];
            assert!(stamp.starts_with(&format!("{short} {COMMIT_DATE}")));
            assert_eq!(stamp.ends_with(", modified"), DIRTY);
        }
    }
}
