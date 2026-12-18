//! `ptc update [--apply] [--json]`: checks the clone this build came from
//! against `origin/main`, and with `--apply` pulls and reinstalls it.
//! Binary-private, not part of the port.
//!
//! Every git call runs without prompts, with a timeout, and with its output
//! drained on threads so a long log cannot fill a pipe.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use serde::Serialize;

use crate::build;

/// The page an agent can read for the update steps.
pub const STEPS_URL: &str =
    "https://github.com/Al3xWalton/Programmatic-Tool-Calling-in-Rust/blob/main/UPDATE.md";
/// The command that updates, for agents to run in a terminal.
pub const ONE_COMMAND: &str = "ptc update --apply";

/// The prompt an agent is given to update ptc; the README carries the same text.
pub const UPDATE_PROMPT: &str = "Update the Programmatic Tool Calling in Rust (ptc) CLI and its MCP server to the newest version by following https://github.com/Al3xWalton/Programmatic-Tool-Calling-in-Rust/blob/main/UPDATE.md";

/// The steps an agent follows to update: the whole of UPDATE.md, built in at
/// compile time so `--json` is complete without a network read.
const UPDATE_STEPS: &str = include_str!("../UPDATE.md");

/// How long one git call may run before it is killed.
const GIT_TIMEOUT: Duration = Duration::from_secs(60);
/// How long to wait for a finished git's pipes to close.
const DRAIN_WAIT: Duration = Duration::from_secs(2);
/// How many changes the report lists.
const MAX_CHANGES: usize = 30;

/// What was installed, as stamped into this binary at build time.
pub struct Installed {
    pub version_line: String,
    pub commit: Option<String>,
    pub dirty: bool,
    pub source_dir: PathBuf,
}

impl Installed {
    pub fn this() -> Self {
        Self {
            version_line: build::VERSION_LINE.to_owned(),
            commit: (build::COMMIT != "unknown").then(|| build::COMMIT.to_owned()),
            dirty: build::DIRTY,
            source_dir: PathBuf::from(build::SOURCE_DIR),
        }
    }
}

/// The result of an update check. `up_to_date` is `null` when the check could
/// not be completed; `error` then says why, and otherwise holds a caveat.
#[derive(Debug, Serialize)]
pub struct Status {
    pub installed: String,
    pub installed_commit: Option<String>,
    pub latest_commit: Option<String>,
    pub up_to_date: Option<bool>,
    pub behind_by: Option<u32>,
    pub changes: Vec<String>,
    pub source_dir: String,
    pub error: Option<String>,
}

/// What `--json` prints.
#[derive(Debug, Serialize)]
pub struct Report {
    pub latest_steps_url: &'static str,
    pub one_command: &'static str,
    pub prompt: &'static str,
    pub status: Status,
    pub steps: &'static str,
}

pub fn report(status: Status) -> Report {
    Report {
        latest_steps_url: STEPS_URL,
        one_command: ONE_COMMAND,
        prompt: UPDATE_PROMPT,
        status,
        steps: UPDATE_STEPS,
    }
}

/// Runs git in `dir`: no prompts, no optional locks, a timeout, and pipes
/// that are read on threads. Errors read `git <args> failed: <first line>`.
fn git(dir: &Path, args: &[&str], network: bool) -> Result<String, String> {
    let shown = args.join(" ");
    let mut cmd = Command::new("git");
    cmd.arg("--no-optional-locks")
        .arg("-C")
        .arg(dir)
        .args(args)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GCM_INTERACTIVE", "never")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if network {
        cmd.env("GIT_SSH_COMMAND", ssh_command(dir));
    }
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("git {shown} failed: {e}"))?;
    let (tx, rx) = mpsc::channel();
    for (is_err, pipe) in [
        (
            false,
            child
                .stdout
                .take()
                .map(|p| Box::new(p) as Box<dyn Read + Send>),
        ),
        (
            true,
            child
                .stderr
                .take()
                .map(|p| Box::new(p) as Box<dyn Read + Send>),
        ),
    ] {
        let tx = tx.clone();
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            if let Some(mut pipe) = pipe {
                let _ = pipe.read_to_end(&mut buf);
            }
            let _ = tx.send((is_err, buf));
        });
    }
    drop(tx);
    let deadline = Instant::now() + GIT_TIMEOUT;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!(
                    "git {shown} took longer than {} seconds",
                    GIT_TIMEOUT.as_secs()
                ));
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(10)),
            Err(e) => return Err(format!("git {shown} failed: {e}")),
        }
    };
    // A helper that outlives git can keep a pipe open; stop waiting for it.
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let drain_deadline = Instant::now() + DRAIN_WAIT;
    for _ in 0..2 {
        let wait = drain_deadline.saturating_duration_since(Instant::now());
        match rx.recv_timeout(wait) {
            Ok((false, buf)) => out = buf,
            Ok((true, buf)) => err = buf,
            Err(_) => break,
        }
    }
    if status.success() {
        Ok(String::from_utf8_lossy(&out).trim().to_owned())
    } else {
        let err = String::from_utf8_lossy(&err);
        let first = err.lines().find(|l| !l.trim().is_empty()).unwrap_or("");
        let why = if first.is_empty() {
            status.to_string()
        } else {
            first.trim().to_owned()
        };
        Err(format!("git {shown} failed: {why}"))
    }
}

/// The user's own ssh command (`GIT_SSH_COMMAND`, else `core.sshCommand`,
/// else `ssh`) with batch mode added, so ssh never asks anything.
fn ssh_command(dir: &Path) -> String {
    let base = std::env::var("GIT_SSH_COMMAND")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| git(dir, &["config", "--get", "core.sshCommand"], false).ok())
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "ssh".to_owned());
    format!("{base} -o BatchMode=yes")
}

/// Checks `dir` (the clone `installed` was built from) against `origin/main`.
/// Never fails: a check that could not finish has `up_to_date: None`.
pub fn check_in(dir: &Path, installed: &Installed) -> Status {
    let mut status = Status {
        installed: installed.version_line.clone(),
        installed_commit: installed.commit.clone(),
        latest_commit: None,
        up_to_date: None,
        behind_by: None,
        changes: Vec::new(),
        source_dir: dir.display().to_string(),
        error: None,
    };
    let fail = |mut status: Status, msg: String| {
        status.error = Some(msg);
        status
    };
    let Some(commit) = installed.commit.as_deref() else {
        return fail(
            status,
            "this build has no git commit recorded; reinstall from a git clone".into(),
        );
    };
    if !dir.join(".git").exists() {
        return fail(
            status,
            format!(
                "the source folder {} is gone; follow {STEPS_URL}",
                dir.display()
            ),
        );
    }
    if git(dir, &["remote", "get-url", "origin"], false).is_err() {
        return fail(
            status,
            "this clone has no 'origin' remote yet (ptc is not published); nothing to check".into(),
        );
    }
    if let Err(e) = git(dir, &["fetch", "--quiet", "origin", "main"], true) {
        return fail(status, e);
    }
    let latest = match git(dir, &["rev-parse", "origin/main"], false) {
        Ok(l) => l,
        Err(e) => return fail(status, e),
    };
    status.latest_commit = Some(latest);
    let has_commit = git(
        dir,
        &["cat-file", "-e", &format!("{commit}^{{commit}}")],
        false,
    )
    .is_ok();
    if !has_commit {
        status.up_to_date = Some(false);
        status.error = Some(
            "the installed build's commit is not in the clone; `ptc update --apply` reinstalls from main"
                .into(),
        );
        return status;
    }
    let count = |range: String| -> Result<u32, String> {
        git(dir, &["rev-list", "--count", &range], false)?
            .parse()
            .map_err(|_| format!("git rev-list --count {range} failed: not a number"))
    };
    let (behind, ahead) = match (
        count(format!("{commit}..origin/main")),
        count(format!("origin/main..{commit}")),
    ) {
        (Ok(b), Ok(a)) => (b, a),
        (Err(e), _) | (_, Err(e)) => return fail(status, e),
    };
    let changes = match git(
        dir,
        &[
            "log",
            "-n30",
            "--format=%s",
            &format!("{commit}..origin/main"),
        ],
        false,
    ) {
        Ok(log) => log.lines().map(str::to_owned).collect(),
        Err(e) => return fail(status, e),
    };
    status.behind_by = Some(behind);
    status.changes = changes;
    status.up_to_date = Some(behind == 0 && !installed.dirty);
    let mut notes = Vec::new();
    if installed.dirty {
        notes.push(
            "the installed build had uncommitted changes; `ptc update --apply` reinstalls from main"
                .to_owned(),
        );
    }
    if ahead > 0 {
        notes.push(format!(
            "the installed build has {ahead} commit(s) not on main (a local or unmerged build); there is nothing newer to install"
        ));
    }
    if !notes.is_empty() {
        status.error = Some(notes.join("; "));
    }
    status
}

/// The text `ptc update` prints for `status`.
pub fn render(status: &Status) -> String {
    let mut out = format!("Installed  {}\n", status.installed);
    match (status.up_to_date, status.behind_by) {
        (Some(true), _) => out.push_str("Up to date.\n"),
        (_, Some(n)) if n > 0 => {
            out.push_str(&format!("{n} newer change(s) on GitHub:\n"));
            for change in &status.changes {
                out.push_str(&format!("  {change}\n"));
            }
            if n as usize > MAX_CHANGES {
                out.push_str(&format!("  (the newest {MAX_CHANGES} shown)\n"));
            }
        }
        (Some(false), Some(0)) => out.push_str(
            "Nothing new on GitHub, but this build differs from main: --apply reinstalls it.\n",
        ),
        _ => {}
    }
    // A failed check reports its reason as the command's error instead.
    if let Some(note) = status
        .error
        .as_ref()
        .filter(|_| status.up_to_date.is_some())
    {
        out.push_str(&format!("Note: {note}\n"));
    }
    out
}

/// Fails unless `dir/Cargo.toml` names the `ptc` package: `--apply` runs
/// `make install` there, so it must not be some other project's folder.
fn check_is_ptc(dir: &Path, when: &str) -> Result<()> {
    let name = std::fs::read_to_string(dir.join("Cargo.toml"))
        .ok()
        .and_then(|text| text.parse::<toml::Table>().ok())
        .and_then(|t| t.get("package")?.get("name")?.as_str().map(str::to_owned));
    if name.as_deref() != Some("ptc") {
        bail!(
            "{} is not the ptc source{when}: its Cargo.toml doesn't name the `ptc` package, so nothing was built; run `make install` in a clone of the ptc repository to reinstall",
            dir.display()
        );
    }
    Ok(())
}

/// A remote URL for printing: control characters removed, and the
/// `user:token@` of an `https://user:token@host/...` address left out. The
/// path stays, since it says which repository is built.
fn shown(url: &str) -> String {
    let url: String = url.chars().filter(|c| !c.is_control()).collect();
    match url.split_once("://") {
        Some((scheme, rest)) => {
            let end = rest.find('/').unwrap_or(rest.len());
            let host = rest[..end].rsplit('@').next().unwrap_or("");
            format!("{scheme}://{host}{}", &rest[end..])
        }
        None => url,
    }
}

/// Pulls `main` in `dir` and runs `install` there. Refuses, changing nothing,
/// unless `dir` is a ptc clone that is clean and on `main`. Tells the remote
/// and the commit it is about to build.
pub fn apply_in(
    dir: &Path,
    install: &mut dyn FnMut(&Path) -> Result<()>,
    progress: &mut dyn FnMut(&str),
) -> Result<()> {
    if !dir.join(".git").exists() {
        bail!(
            "the source folder {} is gone; follow {STEPS_URL}",
            dir.display()
        );
    }
    check_is_ptc(dir, "")?;
    let dirty = git(
        dir,
        &["status", "--porcelain", "--untracked-files=no"],
        false,
    )
    .map_err(anyhow::Error::msg)?;
    if !dirty.is_empty() {
        bail!(
            "{} has uncommitted changes; commit or stash them first (nothing was changed)",
            dir.display()
        );
    }
    match git(dir, &["symbolic-ref", "--quiet", "--short", "HEAD"], false) {
        Ok(branch) if branch == "main" => {}
        Ok(branch) => bail!(
            "{} is on {branch}, not main; switch it to main first (nothing was changed)",
            dir.display()
        ),
        Err(_) => bail!(
            "{} is on a detached HEAD, not main; switch it to main first (nothing was changed)",
            dir.display()
        ),
    }
    progress(&format!(
        "git pull --ff-only origin main in {}",
        dir.display()
    ));
    git(
        dir,
        &["pull", "--ff-only", "--quiet", "origin", "main"],
        true,
    )
    .map_err(anyhow::Error::msg)?;
    // The pull may have changed what the folder is.
    check_is_ptc(dir, " after the pull")?;
    let remote = git(dir, &["remote", "get-url", "origin"], false).unwrap_or_default();
    let commit = git(dir, &["rev-parse", "HEAD"], false).unwrap_or_default();
    progress(&format!("building commit {commit} from {}", shown(&remote)));
    progress("make install (a few minutes)");
    install(dir).context(
        "`make install` failed; the code was updated, but the new build may not be installed",
    )?;
    Ok(())
}

/// Runs `make install` in `dir`, with the terminal's own stdio.
fn make_install(dir: &Path) -> Result<()> {
    let status = Command::new("make")
        .arg("install")
        .current_dir(dir)
        .status()
        .context("running make")?;
    if !status.success() {
        bail!("make install exited with {status}");
    }
    Ok(())
}

/// `ptc update`: prints the check, and with `apply` installs the update.
pub fn run(apply: bool, json: bool) -> Result<()> {
    if apply && json {
        bail!("--apply prints progress, not JSON; run it without --json");
    }
    let installed = Installed::this();
    let status = check_in(&installed.source_dir, &installed);
    let up_to_date = status.up_to_date;
    let failed = up_to_date.is_none();
    let failure = status.error.clone().unwrap_or_default();
    if json {
        let text = serde_json::to_string_pretty(&report(status)).context("writing the report")?;
        println!("{text}");
    } else {
        print!("{}", render(&status));
    }
    if failed {
        bail!("could not check for updates: {failure}");
    }
    if apply && up_to_date != Some(true) {
        apply_in(&installed.source_dir, &mut make_install, &mut |m| {
            eprintln!("{m}")
        })?;
        println!("Updated. Restart ptc in your agent (reconnect the ptc MCP server) to load it.");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    /// A temp folder holding a bare `origin.git`, a `work` clone that pushes
    /// to it, and the `clone` the "installed" build came from.
    struct Fixture {
        root: PathBuf,
    }

    impl Fixture {
        fn new(name: &str) -> Self {
            let root =
                std::env::temp_dir().join(format!("ptc-update-{name}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&root);
            fs::create_dir_all(&root).unwrap();
            let f = Self { root };
            f.git(&f.root, &["init", "--bare", "-b", "main", "origin.git"]);
            f.git(&f.root, &["init", "-b", "main", "work"]);
            let origin = f.root.join("origin.git").display().to_string();
            f.git(&f.work(), &["remote", "add", "origin", &origin]);
            fs::write(
                f.work().join("Cargo.toml"),
                "[package]\nname = \"ptc\"\nversion = \"0.2.0\"\n",
            )
            .unwrap();
            f.commit(&f.work(), "first");
            f.git(&f.work(), &["push", "origin", "main"]);
            f.git(&f.root, &["clone", &origin, "clone"]);
            f
        }

        fn work(&self) -> PathBuf {
            self.root.join("work")
        }

        fn clone_dir(&self) -> PathBuf {
            self.root.join("clone")
        }

        /// Runs git with the founder's config out of the picture.
        fn git(&self, dir: &Path, args: &[&str]) -> String {
            let out = Command::new("git")
                .args(["-c", "user.name=Test", "-c", "user.email=test@example.com"])
                .args([
                    "-c",
                    "commit.gpgsign=false",
                    "-c",
                    "init.defaultBranch=main",
                ])
                .arg("-C")
                .arg(dir)
                .args(args)
                .env_remove("GIT_DIR")
                .env_remove("GIT_WORK_TREE")
                .env_remove("GIT_INDEX_FILE")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "git {args:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8_lossy(&out.stdout).trim().to_owned()
        }

        fn commit(&self, dir: &Path, subject: &str) -> String {
            let file = dir.join(format!("{}.txt", subject.len() % 7));
            let mut text = fs::read_to_string(&file).unwrap_or_default();
            text.push_str(subject);
            text.push('\n');
            fs::write(&file, text).unwrap();
            self.git(dir, &["add", "-A"]);
            self.git(dir, &["commit", "-m", subject]);
            self.git(dir, &["rev-parse", "HEAD"])
        }

        fn head(&self, dir: &Path) -> String {
            self.git(dir, &["rev-parse", "HEAD"])
        }

        fn push(&self) {
            self.git(&self.work(), &["push", "origin", "main"]);
        }

        fn installed(&self, commit: &str, dirty: bool) -> Installed {
            Installed {
                version_line: "0.2.0 (test)".into(),
                commit: Some(commit.to_owned()),
                dirty,
                source_dir: self.clone_dir(),
            }
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    fn apply(dir: &Path, installs: &mut u32) -> Result<()> {
        apply_in(
            dir,
            &mut |_| {
                *installs += 1;
                Ok(())
            },
            &mut |_| {},
        )
    }

    #[test]
    fn up_to_date_when_the_build_is_at_main() {
        let f = Fixture::new("uptodate");
        let s = check_in(&f.clone_dir(), &f.installed(&f.head(&f.clone_dir()), false));
        assert_eq!(s.up_to_date, Some(true));
        assert_eq!(s.behind_by, Some(0));
        assert!(s.changes.is_empty() && s.error.is_none());
        assert_eq!(s.latest_commit.as_deref(), Some(f.head(&f.work()).as_str()));
        assert_eq!(render(&s), "Installed  0.2.0 (test)\nUp to date.\n");
    }

    #[test]
    fn behind_lists_the_changes_newest_first() {
        let f = Fixture::new("behind");
        let old = f.head(&f.clone_dir());
        f.commit(&f.work(), "second");
        f.commit(&f.work(), "third!");
        f.push();
        let s = check_in(&f.clone_dir(), &f.installed(&old, false));
        assert_eq!(s.up_to_date, Some(false));
        assert_eq!(s.behind_by, Some(2));
        assert_eq!(s.changes, ["third!", "second"]);
        assert_eq!(
            render(&s),
            "Installed  0.2.0 (test)\n2 newer change(s) on GitHub:\n  third!\n  second\n"
        );
    }

    #[test]
    fn many_long_changes_are_capped_and_do_not_hang_the_pipe() {
        let f = Fixture::new("cap");
        let old = f.head(&f.clone_dir());
        for i in 0..35 {
            f.commit(&f.work(), &format!("{i:02} {}", "x".repeat(4000)));
        }
        f.push();
        let s = check_in(&f.clone_dir(), &f.installed(&old, false));
        assert_eq!(s.behind_by, Some(35));
        assert_eq!(s.changes.len(), MAX_CHANGES);
        assert!(s.changes[0].starts_with("34 "));
        assert!(render(&s).contains("(the newest 30 shown)"));
    }

    #[test]
    fn a_dirty_build_is_not_up_to_date() {
        let f = Fixture::new("dirty");
        let s = check_in(&f.clone_dir(), &f.installed(&f.head(&f.clone_dir()), true));
        assert_eq!(s.up_to_date, Some(false));
        assert_eq!(s.behind_by, Some(0));
        let text = render(&s);
        assert!(text.contains("Nothing new on GitHub, but this build differs from main"));
        assert!(text.contains("Note: the installed build had uncommitted changes"));
    }

    #[test]
    fn local_only_commits_are_a_note_not_an_update() {
        let f = Fixture::new("local");
        let local = f.commit(&f.clone_dir(), "local work");
        let s = check_in(&f.clone_dir(), &f.installed(&local, false));
        assert_eq!(s.up_to_date, Some(true));
        let note = s.error.unwrap();
        assert!(note.contains("1 commit(s) not on main"), "{note}");
    }

    #[test]
    fn an_unknown_commit_says_apply_reinstalls() {
        let f = Fixture::new("unknown");
        let s = check_in(&f.clone_dir(), &f.installed(&"0".repeat(40), false));
        assert_eq!(s.up_to_date, Some(false));
        assert_eq!(s.behind_by, None);
        assert!(s.latest_commit.is_some());
        assert!(s.error.unwrap().contains("not in the clone"));
    }

    #[test]
    fn a_build_without_a_stamp_cannot_be_checked() {
        let f = Fixture::new("nostamp");
        let mut installed = f.installed("x", false);
        installed.commit = None;
        let s = check_in(&f.clone_dir(), &installed);
        assert_eq!(s.up_to_date, None);
        assert!(s.error.unwrap().contains("no git commit recorded"));
    }

    #[test]
    fn a_missing_source_folder_is_reported() {
        let f = Fixture::new("gone");
        let mut installed = f.installed("abc", false);
        installed.source_dir = f.root.join("nowhere");
        let s = check_in(&f.root.join("nowhere"), &installed);
        assert_eq!(s.up_to_date, None);
        assert!(s.error.unwrap().contains("is gone"));
    }

    #[test]
    fn no_origin_says_so_plainly() {
        let f = Fixture::new("noorigin");
        let head = f.head(&f.clone_dir());
        f.git(&f.clone_dir(), &["remote", "remove", "origin"]);
        let s = check_in(&f.clone_dir(), &f.installed(&head, false));
        assert_eq!(s.up_to_date, None);
        assert_eq!(render(&s), "Installed  0.2.0 (test)\n");
        assert_eq!(
            s.error.as_deref(),
            Some("this clone has no 'origin' remote yet (ptc is not published); nothing to check")
        );
    }

    #[test]
    fn apply_fast_forwards_a_clean_main_and_keeps_untracked_files() {
        let f = Fixture::new("ff");
        let second = f.commit(&f.work(), "second");
        f.push();
        fs::write(f.clone_dir().join("notes.txt"), "mine").unwrap();
        let mut installs = 0;
        apply(&f.clone_dir(), &mut installs).unwrap();
        assert_eq!(installs, 1);
        assert_eq!(f.head(&f.clone_dir()), second);
        assert_eq!(
            fs::read_to_string(f.clone_dir().join("notes.txt")).unwrap(),
            "mine"
        );
    }

    #[test]
    fn apply_refuses_a_folder_that_is_not_ptc_before_pulling() {
        let f = Fixture::new("notptc");
        fs::write(f.work().join("Cargo.toml"), "[package]\nname = \"other\"\n").unwrap();
        f.commit(&f.work(), "second");
        f.push();
        // The clone's own Cargo.toml is another project's.
        fs::write(
            f.clone_dir().join("Cargo.toml"),
            "[package]\nname = \"not-ptc\"\n",
        )
        .unwrap();
        f.git(&f.clone_dir(), &["commit", "-qam", "rename"]);
        let before = f.head(&f.clone_dir());
        let mut installs = 0;
        let err = apply(&f.clone_dir(), &mut installs).unwrap_err();
        assert!(err.to_string().contains("is not the ptc source"), "{err}");
        assert_eq!(installs, 0);
        assert_eq!(f.head(&f.clone_dir()), before, "nothing was pulled");
        // No Cargo.toml at all is refused the same way.
        fs::remove_file(f.clone_dir().join("Cargo.toml")).unwrap();
        f.git(&f.clone_dir(), &["commit", "-qam", "drop"]);
        let err = apply(&f.clone_dir(), &mut installs).unwrap_err();
        assert!(err.to_string().contains("is not the ptc source"), "{err}");
        assert_eq!(installs, 0);
    }

    #[test]
    fn a_pull_that_turns_the_folder_into_another_project_is_not_built() {
        let f = Fixture::new("turned");
        fs::write(f.work().join("Cargo.toml"), "[package]\nname = \"other\"\n").unwrap();
        f.commit(&f.work(), "second");
        f.push();
        let mut installs = 0;
        let err = apply(&f.clone_dir(), &mut installs).unwrap_err();
        assert!(err.to_string().contains("after the pull"), "{err}");
        assert_eq!(installs, 0);
    }

    #[test]
    fn apply_says_the_remote_and_commit_it_builds_without_a_token() {
        let f = Fixture::new("says");
        let second = f.commit(&f.work(), "second");
        f.push();
        f.git(
            &f.clone_dir(),
            &[
                "remote",
                "set-url",
                "origin",
                &format!("file://{}", f.root.join("origin.git").display()),
            ],
        );
        let mut lines = Vec::new();
        apply_in(&f.clone_dir(), &mut |_| Ok(()), &mut |m| {
            lines.push(m.to_owned())
        })
        .unwrap();
        let said = lines.join("\n");
        assert!(
            said.contains(&format!("building commit {second} from file://")),
            "{said}"
        );
        assert_eq!(
            shown("https://user:TOKEN@github.com/a/b.git"),
            "https://github.com/a/b.git"
        );
        assert_eq!(shown("git@github.com:a/b.git"), "git@github.com:a/b.git");
    }

    #[test]
    fn apply_refuses_a_dirty_tree() {
        let f = Fixture::new("applydirty");
        f.commit(&f.work(), "second");
        f.push();
        let before = f.head(&f.clone_dir());
        let tracked = fs::read_dir(f.clone_dir())
            .unwrap()
            .filter_map(|e| e.ok())
            .find(|e| e.path().extension().is_some_and(|x| x == "txt"))
            .unwrap()
            .path();
        fs::write(&tracked, "changed").unwrap();
        let mut installs = 0;
        let err = apply(&f.clone_dir(), &mut installs).unwrap_err();
        assert!(err.to_string().contains("uncommitted changes"), "{err}");
        assert_eq!(installs, 0);
        assert_eq!(f.head(&f.clone_dir()), before);
    }

    #[test]
    fn apply_refuses_another_branch() {
        let f = Fixture::new("applybranch");
        f.git(&f.clone_dir(), &["checkout", "-b", "other"]);
        let mut installs = 0;
        let err = apply(&f.clone_dir(), &mut installs).unwrap_err();
        assert!(err.to_string().contains("is on other, not main"), "{err}");
        assert_eq!(installs, 0);
    }

    #[test]
    fn apply_refuses_a_detached_head() {
        let f = Fixture::new("applydetached");
        f.git(&f.clone_dir(), &["checkout", "--detach"]);
        let mut installs = 0;
        let err = apply(&f.clone_dir(), &mut installs).unwrap_err();
        assert!(err.to_string().contains("detached HEAD"), "{err}");
        assert_eq!(installs, 0);
    }

    #[test]
    fn apply_fails_on_a_diverged_main_and_changes_nothing() {
        let f = Fixture::new("diverged");
        f.commit(&f.work(), "upstream");
        f.push();
        let local = f.commit(&f.clone_dir(), "local!!");
        let mut installs = 0;
        let err = apply(&f.clone_dir(), &mut installs).unwrap_err();
        assert!(err.to_string().contains("git pull"), "{err}");
        assert_eq!(installs, 0);
        assert_eq!(f.head(&f.clone_dir()), local);
    }

    #[test]
    fn a_failed_install_says_the_code_was_updated() {
        let f = Fixture::new("installfail");
        f.commit(&f.work(), "second");
        f.push();
        let err = apply_in(&f.clone_dir(), &mut |_| bail!("boom"), &mut |_| {}).unwrap_err();
        assert!(
            format!("{err:#}").contains("the code was updated"),
            "{err:#}"
        );
    }

    #[test]
    fn the_report_has_a_stable_shape() {
        let f = Fixture::new("shape");
        let s = check_in(&f.clone_dir(), &f.installed(&f.head(&f.clone_dir()), false));
        let value = serde_json::to_value(report(s)).unwrap();
        let keys: Vec<_> = value.as_object().unwrap().keys().cloned().collect();
        assert_eq!(
            keys,
            [
                "latest_steps_url",
                "one_command",
                "prompt",
                "status",
                "steps"
            ]
        );
        let mut keys: Vec<_> = value["status"]
            .as_object()
            .unwrap()
            .keys()
            .cloned()
            .collect();
        let mut expected = vec![
            "installed",
            "installed_commit",
            "latest_commit",
            "up_to_date",
            "behind_by",
            "changes",
            "source_dir",
            "error",
        ];
        // Without the `preserve-order` feature the keys come out sorted.
        if !cfg!(feature = "preserve-order") {
            expected.sort();
            keys.sort();
        }
        assert_eq!(keys, expected);
        assert_eq!(value["one_command"], "ptc update --apply");
        assert_eq!(value["prompt"], UPDATE_PROMPT);
        assert!(value["prompt"].as_str().unwrap().ends_with(STEPS_URL));
        assert!(value["steps"].as_str().unwrap().contains("make install"));
    }

    #[test]
    fn the_readme_carries_the_update_prompt() {
        let readme = include_str!("../README.md");
        assert!(
            readme.contains(UPDATE_PROMPT),
            "README update prompt differs"
        );
        assert!(UPDATE_STEPS.contains("make install"));
        assert!(UPDATE_STEPS.contains("ptc update --apply"));
    }
}
