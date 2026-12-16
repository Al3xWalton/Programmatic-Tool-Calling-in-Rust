//! Where `ptc` keeps its OAuth sign-ins. This is private to the binary and
//! not a port of Code Mode.
//!
//! One JSON file per server in an `auth/` folder next to the config file. The
//! folder is mode 0700 and every file in it 0600; the folder is never
//! chmod-ed, and an existing one that group or others can reach is refused.
//! Nothing here prints or logs a token, code, verifier or client secret, and
//! the errors name paths only.

use std::fs::{File, OpenOptions};
use std::future::Future;
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::pin::Pin;

use anyhow::{Context, Result, anyhow, bail};
use rmcp::transport::auth::{
    AuthError, CredentialRefreshGuard, CredentialStore, StoredCredentials,
};
use serde::{Deserialize, Serialize};

/// The auth folder for a config file: `auth/` beside it, so `~/.ptc/auth/` by
/// default and `/x/auth/` for `--config /x/y.toml`.
pub fn auth_dir(config_path: &Path) -> PathBuf {
    config_path
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join("auth")
}

/// What one server's file holds.
#[derive(Clone, Serialize, Deserialize)]
pub struct Saved {
    pub server: String,
    pub url: String,
    /// The secret DCR returned, if any: rmcp doesn't persist it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_secret: Option<String>,
    pub credentials: StoredCredentials,
}

impl std::fmt::Debug for Saved {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Saved")
            .field("server", &self.server)
            .field("url", &self.url)
            .field(
                "client_secret",
                &self.client_secret.as_ref().map(|_| "[REDACTED]"),
            )
            .field("credentials", &self.credentials)
            .finish()
    }
}

/// One server's sign-in, stored in `dir`.
#[derive(Debug, Clone)]
pub struct Store {
    dir: PathBuf,
    server: String,
    url: String,
    /// `config::script_name(server)`: safe as a file name.
    name: String,
}

impl Store {
    pub fn new(dir: PathBuf, server: &str, url: &str) -> Self {
        Store {
            dir,
            server: server.to_string(),
            url: url.to_string(),
            name: crate::config::script_name(server),
        }
    }

    fn file_path(&self) -> PathBuf {
        self.dir.join(format!("{}.json", self.name))
    }

    fn lock_path(&self) -> PathBuf {
        self.dir.join(format!("{}.lock", self.name))
    }

    /// Creates the folder (mode 0700) when missing and refuses one that group
    /// or others can reach. An existing folder is never chmod-ed.
    pub fn ensure_dir(&self) -> Result<()> {
        let mut builder = std::fs::DirBuilder::new();
        builder.recursive(true).mode(0o700);
        builder
            .create(&self.dir)
            .with_context(|| format!("creating {}", self.dir.display()))?;
        self.check_dir()
    }

    /// The same permission check as [`Store::ensure_dir`], without creating
    /// the folder: reading and deleting must not leave one behind.
    fn check_dir(&self) -> Result<()> {
        let mode = match std::fs::metadata(&self.dir) {
            Ok(meta) => meta.permissions().mode(),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(anyhow!("reading {}: {e}", self.dir.display())),
        };
        if mode & 0o077 != 0 {
            bail!(
                "{} is accessible to other users (mode {:o}); run `chmod 700 \"{}\"`",
                self.dir.display(),
                mode & 0o777,
                self.dir.display()
            );
        }
        Ok(())
    }

    /// The stored sign-in, or `None` when there is no file or it is for a
    /// different URL than the config's.
    pub fn read(&self) -> Result<Option<Saved>> {
        self.check_dir()?;
        let path = self.file_path();
        let Some(mut file) = open_existing(&path)? else {
            return Ok(None);
        };
        let mut bytes = Vec::new();
        std::io::Read::read_to_end(&mut file, &mut bytes)
            .with_context(|| format!("reading {}", path.display()))?;
        // serde's messages can quote the offending value, so keep only the
        // position.
        let saved: Saved = serde_json::from_slice(&bytes).map_err(|e| {
            anyhow!(
                "{} is not a valid sign-in file (line {}, column {}); run `ptc auth logout {}` and sign in again",
                path.display(),
                e.line(),
                e.column(),
                self.server
            )
        })?;
        Ok((saved.url == self.url).then_some(saved))
    }

    /// Writes the file atomically: a 0600 temp file in the same folder, then a
    /// rename over the old one.
    pub fn write(&self, saved: &Saved) -> Result<()> {
        self.ensure_dir()?;
        let path = self.file_path();
        let tmp = self
            .dir
            .join(format!(".{}.json.tmp{}", self.name, std::process::id()));
        // A leftover from a crashed run of this process id.
        let _ = std::fs::remove_file(&tmp);
        let json = serde_json::to_vec_pretty(saved)
            .map_err(|e| anyhow!("encoding the sign-in file ({})", e.classify_name()))?;
        let result = (|| -> std::io::Result<()> {
            let mut file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&tmp)?;
            file.write_all(&json)?;
            file.sync_all()?;
            std::fs::rename(&tmp, &path)
        })();
        if let Err(e) = result {
            let _ = std::fs::remove_file(&tmp);
            return Err(anyhow!("writing {}: {e}", path.display()));
        }
        Ok(())
    }

    /// Deletes the file. `true` when there was one.
    pub fn delete(&self) -> Result<bool> {
        self.check_dir()?;
        let path = self.file_path();
        let existed = match std::fs::remove_file(&path) {
            Ok(()) => true,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
            Err(e) => return Err(anyhow!("deleting {}: {e}", path.display())),
        };
        // The lock file only holds a lock; it can go with the sign-in.
        let _ = std::fs::remove_file(self.lock_path());
        Ok(existed)
    }

    /// Opens (creating, mode 0600) this server's lock file.
    fn open_lock(&self) -> Result<File> {
        self.ensure_dir()?;
        let path = self.lock_path();
        refuse_symlink(&path)?;
        OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(&path)
            .with_context(|| format!("opening {}", path.display()))
    }

    /// Waits for the cross-process refresh lock. Dropping the file releases it.
    fn lock_blocking(&self) -> Result<File> {
        let file = self.open_lock()?;
        file.lock()
            .with_context(|| format!("locking {}", self.lock_path().display()))?;
        Ok(file)
    }
}

/// Opens an existing file for reading without following a symlink: it is an
/// error if the path is one. `None` when the file doesn't exist.
fn open_existing(path: &Path) -> Result<Option<File>> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => {
            bail!("{} is a symbolic link; refusing to read it", path.display())
        }
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(anyhow!("reading {}: {e}", path.display())),
    }
    let file = File::open(path).with_context(|| format!("opening {}", path.display()))?;
    // The folder is private (0700), so nobody else could swap the path between
    // the check and the open; check the opened file is a regular one anyway.
    if !file.metadata()?.is_file() {
        bail!("{} is not a regular file", path.display());
    }
    Ok(Some(file))
}

fn refuse_symlink(path: &Path) -> Result<()> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => {
            bail!("{} is a symbolic link; refusing to use it", path.display())
        }
        _ => Ok(()),
    }
}

/// Error text made safe to print: control characters (ESC included) are
/// removed, so it can't send terminal escape sequences, and every `http://`
/// or `https://` address is cut down to its origin (scheme://host[:port]).
/// A server's path or query can hold an API key, and rmcp and reqwest quote
/// the whole URL in their errors. Nothing else is cut.
pub fn plain(error: &impl std::fmt::Display) -> String {
    let text: String = error
        .to_string()
        .chars()
        .filter(|c| !c.is_control())
        .collect();
    origins_only(&text)
}

/// Whether `url` is an address on this machine (`localhost`, `127.0.0.0/8`
/// or `::1`). Anything that doesn't parse is not.
pub fn is_loopback(url: &str) -> bool {
    let Ok(parsed) = reqwest::Url::parse(url) else {
        return false;
    };
    let Some(host) = parsed.host_str() else {
        return false;
    };
    let host = host.trim_start_matches('[').trim_end_matches(']');
    host.eq_ignore_ascii_case("localhost")
        || host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

/// `text` with the path, query, fragment and any `user:pass@` of each
/// `http(s)://` address removed.
fn origins_only(text: &str) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some(at) = ["https://", "http://"]
        .iter()
        .filter_map(|s| rest.to_ascii_lowercase().find(s).map(|i| (i, s.len())))
        .min()
    {
        let (start, scheme_len) = at;
        let after = &rest[start + scheme_len..];
        let end = after
            .find(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | '<' | '>' | ')' | '\\'))
            .unwrap_or(after.len());
        let (address, tail) = after.split_at(end);
        let authority = &address[..address.find(['/', '?', '#']).unwrap_or(address.len())];
        let host = authority.rsplit('@').next().unwrap_or(authority);
        out.push_str(&rest[..start + scheme_len]);
        out.push_str(host);
        rest = tail;
    }
    out.push_str(rest);
    out
}

/// serde_json's error category, for messages that must not quote data.
trait ClassifyName {
    fn classify_name(&self) -> &'static str;
}

impl ClassifyName for serde_json::Error {
    fn classify_name(&self) -> &'static str {
        match self.classify() {
            serde_json::error::Category::Io => "io",
            serde_json::error::Category::Syntax => "syntax",
            serde_json::error::Category::Data => "data",
            serde_json::error::Category::Eof => "eof",
        }
    }
}

fn store_error(e: anyhow::Error) -> AuthError {
    AuthError::CredentialStoreError(format!("{e:#}"))
}

type Fut<'a, T> = Pin<Box<dyn Future<Output = Result<T, AuthError>> + Send + 'a>>;

// rmcp declares these with `#[async_trait]`, which expands to exactly these
// boxed-future signatures; writing them out avoids a direct dependency on the
// macro crate.
impl CredentialStore for Store {
    fn load<'a, 'b>(&'a self) -> Fut<'b, Option<StoredCredentials>>
    where
        'a: 'b,
        Self: 'b,
    {
        Box::pin(async move {
            Ok(self
                .read()
                .map_err(store_error)?
                .map(|saved| saved.credentials))
        })
    }

    fn save<'a, 'b>(&'a self, credentials: StoredCredentials) -> Fut<'b, ()>
    where
        'a: 'b,
        Self: 'b,
    {
        Box::pin(async move {
            // Keep the client secret that login stored: rmcp doesn't hand it
            // back on a refresh.
            let client_secret = self
                .read()
                .map_err(store_error)?
                .and_then(|saved| saved.client_secret);
            self.write(&Saved {
                server: self.server.clone(),
                url: self.url.clone(),
                client_secret,
                credentials,
            })
            .map_err(store_error)
        })
    }

    fn clear<'a, 'b>(&'a self) -> Fut<'b, ()>
    where
        'a: 'b,
        Self: 'b,
    {
        Box::pin(async move { self.delete().map(|_| ()).map_err(store_error) })
    }

    fn acquire_refresh_guard<'a, 'b>(&'a self) -> Fut<'b, Option<CredentialRefreshGuard>>
    where
        'a: 'b,
        Self: 'b,
    {
        Box::pin(async move {
            let store = self.clone();
            let file = tokio::task::spawn_blocking(move || store.lock_blocking())
                .await
                .map_err(|e| AuthError::CredentialStoreError(format!("lock task failed: {e}")))?
                .map_err(store_error)?;
            Ok(Some(CredentialRefreshGuard::new(file)))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    static NEXT: AtomicU32 = AtomicU32::new(0);

    /// A fresh temp config folder, removed on drop.
    struct Temp(PathBuf);

    impl Temp {
        fn new() -> Self {
            let dir = std::env::temp_dir().join(format!(
                "ptc-auth-test-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            std::fs::create_dir_all(&dir).unwrap();
            Temp(dir)
        }
        fn store(&self, server: &str, url: &str) -> Store {
            Store::new(auth_dir(&self.0.join("config.toml")), server, url)
        }
    }

    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    const URL: &str = "https://example.com/mcp";

    fn creds(access: &str) -> StoredCredentials {
        let token = serde_json::from_value(serde_json::json!({
            "access_token": access,
            "token_type": "bearer",
            "refresh_token": "REFRESH-SECRET",
            "expires_in": 3600,
        }))
        .unwrap();
        StoredCredentials::new(
            "client-1".into(),
            Some(token),
            vec!["read".into()],
            Some(1000),
        )
        .with_issuer(Some("https://issuer.example".into()))
    }

    fn saved(access: &str) -> Saved {
        Saved {
            server: "fake".into(),
            url: URL.into(),
            client_secret: Some("CLIENT-SECRET".into()),
            credentials: creds(access),
        }
    }

    fn mode(path: &Path) -> u32 {
        std::fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    #[test]
    fn error_text_shows_origins_only() {
        let text = plain(
            &"error sending request for url (http://127.0.0.1:1/mcp/PATHSECRET?api_key=QUERYSECRET) and \"https://u:pw@Example.com/a/b#f\" then http://h",
        );
        assert_eq!(
            text,
            "error sending request for url (http://127.0.0.1:1) and \"https://Example.com\" then http://h"
        );
        assert_eq!(plain(&"no address here"), "no address here");
    }

    #[test]
    fn loopback_hosts_are_recognised() {
        for yes in [
            "http://127.0.0.1:8080/mcp",
            "http://127.1.2.3/",
            "http://localhost/x",
            "http://LOCALHOST:3/x",
            "http://[::1]:9/mcp",
        ] {
            assert!(is_loopback(yes), "{yes}");
        }
        for no in [
            "http://example.com/mcp",
            "http://10.0.0.5/",
            "http://localhost.evil.com/",
            "http://127.0.0.1.evil.com/",
            "http://[::2]/",
            "not a url",
        ] {
            assert!(!is_loopback(no), "{no}");
        }
    }

    #[test]
    fn server_error_text_loses_control_characters_only() {
        let text = plain(&"bad \u{1b}[31mred\u{7}\r\n thing: {\"error\": \"x y\"}");
        assert_eq!(text, "bad [31mred thing: {\"error\": \"x y\"}");
    }

    #[test]
    fn auth_dir_is_next_to_the_config() {
        assert_eq!(auth_dir(Path::new("/x/y.toml")), PathBuf::from("/x/auth"));
    }

    #[test]
    fn folder_is_0700_and_files_are_0600() {
        let t = Temp::new();
        let s = t.store("fake", URL);
        s.write(&saved("AT")).unwrap();
        drop(s.open_lock().unwrap());
        assert_eq!(mode(&s.dir), 0o700);
        assert_eq!(mode(&s.file_path()), 0o600);
        assert_eq!(mode(&s.lock_path()), 0o600);
    }

    #[test]
    fn refuses_a_folder_others_can_reach() {
        let t = Temp::new();
        let s = t.store("fake", URL);
        s.ensure_dir().unwrap();
        std::fs::set_permissions(&s.dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        let err = s.read().unwrap_err().to_string();
        assert!(err.contains("accessible to other users"), "{err}");
        assert!(s.write(&saved("AT")).is_err());
        // Never chmod-ed.
        assert_eq!(mode(&s.dir), 0o755);
    }

    #[test]
    fn round_trips_stored_credentials() {
        let t = Temp::new();
        let s = t.store("fake", URL);
        assert!(s.read().unwrap().is_none());
        s.write(&saved("AT-1")).unwrap();
        let back = s.read().unwrap().unwrap();
        assert_eq!(back.server, "fake");
        assert_eq!(back.client_secret.as_deref(), Some("CLIENT-SECRET"));
        assert_eq!(
            serde_json::to_value(&back.credentials).unwrap(),
            serde_json::to_value(creds("AT-1")).unwrap()
        );
    }

    #[test]
    fn overwrite_is_atomic_and_leaves_no_temp_file() {
        let t = Temp::new();
        let s = t.store("fake", URL);
        s.write(&saved("AT-1")).unwrap();
        s.write(&saved("AT-2")).unwrap();
        let text = std::fs::read_to_string(s.file_path()).unwrap();
        assert!(text.contains("AT-2") && !text.contains("AT-1"));
        let names: Vec<_> = std::fs::read_dir(&s.dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, vec!["fake.json".to_string()]);
    }

    #[test]
    fn a_different_url_means_not_signed_in() {
        let t = Temp::new();
        t.store("fake", URL).write(&saved("AT")).unwrap();
        assert!(
            t.store("fake", "https://other.example/mcp")
                .read()
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn a_symlinked_file_is_refused() {
        let t = Temp::new();
        let s = t.store("fake", URL);
        s.ensure_dir().unwrap();
        let target = t.0.join("elsewhere.json");
        std::fs::write(&target, serde_json::to_vec(&saved("AT")).unwrap()).unwrap();
        std::os::unix::fs::symlink(&target, s.file_path()).unwrap();
        let err = s.read().unwrap_err().to_string();
        assert!(err.contains("symbolic link"), "{err}");
        std::fs::remove_file(s.file_path()).unwrap();
        std::os::unix::fs::symlink(&target, s.lock_path()).unwrap();
        assert!(s.open_lock().is_err());
    }

    #[test]
    fn the_lock_excludes_a_second_holder() {
        let t = Temp::new();
        let s = t.store("fake", URL);
        let held = s.lock_blocking().unwrap();
        let other = s.open_lock().unwrap();
        assert!(matches!(
            other.try_lock(),
            Err(std::fs::TryLockError::WouldBlock)
        ));
        drop(held);
        // Another test's child process, forked at this moment, can hold a
        // copy of the descriptor until it execs, so give the release a moment.
        let mut released = false;
        for _ in 0..200 {
            if other.try_lock().is_ok() {
                released = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(released, "the lock was never released");
    }

    #[test]
    fn delete_reports_whether_there_was_a_file() {
        let t = Temp::new();
        let s = t.store("fake", URL);
        assert!(!s.delete().unwrap());
        s.write(&saved("AT")).unwrap();
        assert!(s.delete().unwrap());
        assert!(!s.file_path().exists());
    }

    #[tokio::test]
    async fn credential_store_trait_saves_keeps_the_secret_and_locks() {
        let t = Temp::new();
        let s = t.store("fake", URL);
        assert!(s.load().await.unwrap().is_none());
        s.write(&saved("AT-1")).unwrap();
        s.save(creds("AT-2")).await.unwrap();
        let back = s.read().unwrap().unwrap();
        assert_eq!(back.client_secret.as_deref(), Some("CLIENT-SECRET"));
        let loaded = s.load().await.unwrap().unwrap();
        assert_eq!(
            serde_json::to_value(&loaded).unwrap(),
            serde_json::to_value(creds("AT-2")).unwrap()
        );
        // load and save don't take the lock, so they work while it is held.
        let guard = s.acquire_refresh_guard().await.unwrap();
        assert!(guard.is_some());
        s.save(creds("AT-3")).await.unwrap();
        drop(guard);
        s.clear().await.unwrap();
        assert!(s.load().await.unwrap().is_none());
    }

    #[test]
    fn no_token_text_in_debug_or_errors() {
        let t = Temp::new();
        let s = t.store("fake", URL);
        let debug = format!(
            "{:?} {:?} {:?}",
            saved("ACCESS-SECRET"),
            s,
            creds("ACCESS-SECRET")
        );
        for secret in ["ACCESS-SECRET", "REFRESH-SECRET", "CLIENT-SECRET"] {
            assert!(!debug.contains(secret), "{secret} leaked: {debug}");
        }
        // A corrupt file whose value is a token: the error mustn't quote it.
        s.ensure_dir().unwrap();
        std::fs::write(
            s.file_path(),
            br#"{"server": "ACCESS-SECRET", "url": 5, "credentials": "REFRESH-SECRET"}"#,
        )
        .unwrap();
        let err = format!("{:#}", s.read().unwrap_err());
        assert!(!err.contains("SECRET"), "{err}");
        let store_err = format!("{:?}", store_error(s.read().unwrap_err()));
        assert!(!store_err.contains("SECRET"), "{store_err}");
    }
}
