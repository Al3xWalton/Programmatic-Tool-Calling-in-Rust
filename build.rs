//! Stamps the build with the git commit it came from, so `ptc --version` and
//! the update check can name it exactly.
//!
//! Sets `PTC_COMMIT` (full hash), `PTC_COMMIT_DATE` (`YYYY-MM-DD`),
//! `PTC_DIRTY` (`1` when the source differed from the commit), `PTC_SOURCE_DIR`
//! (this folder) and `PTC_STAMP`, the text shown in `--version`. Outside a git
//! checkout, or when git is missing, commit and date are `unknown`.
//!
//! The stamp is refreshed after a commit, pull or checkout and after a change
//! to the source; it is not recomputed on every build.

use std::path::{Path, PathBuf};
use std::process::Command;

const UNKNOWN: &str = "unknown";

/// Runs git in `root` only: never in a repository above it, and without
/// taking locks that would get in the way of the user's own git commands.
fn git(root: &Path, args: &[&str]) -> Option<String> {
    let out = Command::new("git")
        .arg("--no-optional-locks")
        .arg("-C")
        .arg(root)
        .args(args)
        .env("GIT_CEILING_DIRECTORIES", root.parent().unwrap_or(root))
        .output()
        .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

fn main() {
    let root = PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").unwrap_or_default());
    // The files that change the binary, and the git state that says which
    // commit they are at.
    let sources = ["src", "examples", "build.rs", "Cargo.toml", "Cargo.lock"];
    let mut watched: Vec<PathBuf> = [".git/HEAD", ".git/logs/HEAD", ".git/index"]
        .iter()
        .map(|p| root.join(p))
        .collect();
    watched.extend(sources.iter().map(|p| root.join(p)));
    for path in watched.iter().filter(|p| p.exists()) {
        println!("cargo:rerun-if-changed={}", path.display());
    }

    let in_repo = root.join(".git").exists();
    let ask = |args: &[&str]| {
        if in_repo {
            git(&root, args).filter(|s| !s.is_empty())
        } else {
            None
        }
    };
    let commit = ask(&["rev-parse", "HEAD"]);
    let date = ask(&["log", "-1", "--format=%cs"]);
    let mut status = vec!["status", "--porcelain", "--untracked-files=normal", "--"];
    status.extend(sources);
    let dirty = in_repo && git(&root, &status).is_some_and(|s| !s.is_empty());

    let stamp = match (&commit, &date) {
        (Some(commit), Some(date)) => format!(
            "{} {}{}",
            commit.get(..7).unwrap_or(commit),
            date,
            if dirty { ", modified" } else { "" }
        ),
        _ => UNKNOWN.to_owned(),
    };
    println!(
        "cargo:rustc-env=PTC_COMMIT={}",
        commit.as_deref().unwrap_or(UNKNOWN)
    );
    println!(
        "cargo:rustc-env=PTC_COMMIT_DATE={}",
        date.as_deref().unwrap_or(UNKNOWN)
    );
    println!("cargo:rustc-env=PTC_DIRTY={}", if dirty { "1" } else { "" });
    println!("cargo:rustc-env=PTC_SOURCE_DIR={}", root.display());
    println!("cargo:rustc-env=PTC_STAMP={stamp}");
}
