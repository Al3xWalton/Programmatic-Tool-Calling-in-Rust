//! `ptc auth login | status | logout`: browser sign-in (OAuth) for the `url`
//! servers in the config. Private to the binary, not a port of Code Mode.
//!
//! Login drives rmcp's `AuthorizationManager`: discovery, dynamic client
//! registration, a PKCE authorization URL, and the code exchange (which checks
//! `state` and `iss`). The browser comes back to a one-request listener on
//! 127.0.0.1. Nothing here prints a token, code, verifier or client secret.

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow, bail};
use rmcp::transport::AuthorizationManager;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

use crate::auth::{Store, auth_dir, is_loopback, plain};
use crate::config::{self, ServerConfig};

/// How long login waits for the browser to come back.
const LOGIN_TIMEOUT: Duration = Duration::from_secs(5 * 60);

/// The config file `auth` works on: found the way `serve` finds it.
fn config_path(flag: Option<PathBuf>) -> Result<PathBuf> {
    config::default_path(flag).ok_or_else(|| anyhow!("no home directory; pass --config"))
}

/// The `url` server called `name`, with its store.
fn url_server(path: &Path, name: &str) -> Result<(ServerConfig, Store)> {
    let loaded = config::load(path)?;
    let Some(server) = loaded.servers.get(name) else {
        bail!("no server named \"{name}\" in {}", path.display());
    };
    let Some(url) = &server.url else {
        bail!("\"{name}\" is a `command` server; only `url` servers sign in");
    };
    let store = Store::new(auth_dir(path), name, url);
    Ok((server.clone(), store))
}

// ---- login ----

pub async fn login(config_flag: Option<PathBuf>, name: &str, no_browser: bool) -> Result<()> {
    let path = config_path(config_flag)?;
    let (server, store) = url_server(&path, name)?;
    let url = server.url.clone().unwrap_or_default();
    store.ensure_dir()?;

    // Bound before anything is registered, so the redirect URI is known.
    let listener = TcpListener::bind(("127.0.0.1", 0))
        .await
        .context("opening the local sign-in listener on 127.0.0.1")?;
    let redirect = format!(
        "http://127.0.0.1:{}/callback",
        listener.local_addr()?.port()
    );

    eprintln!("ptc: looking up how {name} signs in");
    let mut manager = AuthorizationManager::new(url.as_str())
        .await
        .map_err(|e| anyhow!("{name}: {}", plain(&e)))?;
    manager.set_credential_store(store.clone());
    let resolution = manager
        .resolve_metadata()
        .await
        .map_err(|e| anyhow!("{name}: finding the sign-in server failed: {}", plain(&e)))?;
    manager.set_metadata(resolution.metadata);
    let scopes = manager.select_initial_scopes(&[]).await;
    let scope_refs: Vec<&str> = scopes.iter().map(String::as_str).collect();
    // `register_client` hands back the client secret, which rmcp doesn't keep.
    let client = manager
        .register_client("ptc", &redirect, &scope_refs)
        .await
        .map_err(|e| anyhow!("{name}: registering ptc failed: {}", plain(&e)))?;
    let auth_url = manager
        .get_authorization_url(&scope_refs)
        .await
        .map_err(|e| anyhow!("{name}: {}", plain(&e)))?;

    if no_browser || !open_browser(&auth_url) {
        eprintln!("ptc: open this address in your browser to sign in to {name}:");
        eprintln!("{auth_url}");
    } else {
        eprintln!("ptc: opened your browser to sign in to {name}");
    }
    eprintln!("ptc: waiting for the sign-in (up to 5 minutes)");

    let mut callback = wait_for_callback(&listener, LOGIN_TIMEOUT).await?;
    let exchanged = manager
        .exchange_code_for_token_with_issuer(
            &callback.code,
            &callback.state,
            callback.issuer.as_deref(),
        )
        .await;
    match exchanged {
        Ok(_) => {
            // rmcp saved the tokens through the store; add the secret.
            let mut saved = store
                .read()?
                .ok_or_else(|| anyhow!("{name}: the sign-in was not saved"))?;
            saved.client_secret = client.client_secret.clone();
            store.write(&saved)?;
            respond(
                &mut callback.stream,
                "200 OK",
                &page(&format!("Signed in to {name}; you can close this window.")),
            )
            .await;
            println!("Signed in to {name}.");
            Ok(())
        }
        Err(e) => {
            respond(
                &mut callback.stream,
                "400 Bad Request",
                &page("Sign-in failed; see the terminal."),
            )
            .await;
            Err(anyhow!("{name}: sign-in failed: {}", plain(&e)))
        }
    }
}

/// Only web addresses are opened: the address comes from server metadata, so
/// `file:` or an app scheme must be printed, never handed to the opener.
fn is_web_url(url: &str) -> bool {
    let lower = url.trim_start().to_ascii_lowercase();
    lower.starts_with("https://") || lower.starts_with("http://")
}

/// Whether `url` may be handed to the opener: `https://` always, `http://`
/// only for a loopback host, since a cleartext sign-in page elsewhere could
/// be altered on the way.
fn may_open(url: &str) -> bool {
    is_web_url(url)
        && (url
            .trim_start()
            .to_ascii_lowercase()
            .starts_with("https://")
            || is_loopback(url.trim()))
}

/// Opens `url` with the system opener. `false` when that didn't work or the
/// address may not be opened (see [`may_open`]).
fn open_browser(url: &str) -> bool {
    if !may_open(url) {
        return false;
    }
    let opener = if cfg!(target_os = "macos") {
        "open"
    } else {
        "xdg-open"
    };
    std::process::Command::new(opener)
        .arg(url)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// What the browser sends back, with the connection still open to answer it.
struct Callback {
    code: String,
    state: String,
    issuer: Option<String>,
    stream: TcpStream,
}

/// Serves the listener until `GET /callback` arrives with a code. Any other
/// path gets a 404 and waiting goes on. A callback with `error=` fails with
/// that code; none arriving within `timeout` fails too.
async fn wait_for_callback(listener: &TcpListener, timeout: Duration) -> Result<Callback> {
    let serve = async {
        loop {
            let (mut stream, _) = listener.accept().await.context("accepting the browser")?;
            let Some(line) = read_request_line(&mut stream).await else {
                continue;
            };
            let mut parts = line.split_whitespace();
            let (method, target) = (parts.next().unwrap_or(""), parts.next().unwrap_or(""));
            let (route, query) = target.split_once('?').unwrap_or((target, ""));
            if method != "GET" || route != "/callback" {
                respond(&mut stream, "404 Not Found", &page("Not found.")).await;
                continue;
            }
            let params = parse_query(query);
            let get = |key: &str| {
                params
                    .iter()
                    .find(|(k, _)| k == key)
                    .map(|(_, v)| v.clone())
            };
            if let Some(error) = get("error") {
                respond(
                    &mut stream,
                    "400 Bad Request",
                    &page("Sign-in failed; see the terminal."),
                )
                .await;
                bail!("the server refused the sign-in: {}", sanitize(&error));
            }
            let (Some(code), Some(state)) = (get("code"), get("state")) else {
                respond(
                    &mut stream,
                    "400 Bad Request",
                    &page("This address needs a code and a state."),
                )
                .await;
                continue;
            };
            return Ok(Callback {
                code,
                state,
                issuer: get("iss"),
                stream,
            });
        }
    };
    match tokio::time::timeout(timeout, serve).await {
        Ok(result) => result,
        Err(_) => bail!(
            "timed out waiting for the browser sign-in ({} seconds)",
            timeout.as_secs()
        ),
    }
}

/// The first line of the request, or `None` for a connection that sent
/// nothing useful within five seconds.
async fn read_request_line(stream: &mut TcpStream) -> Option<String> {
    let read = async {
        let mut buf = Vec::new();
        let mut chunk = [0u8; 1024];
        while buf.len() < 8192 && !buf.windows(2).any(|w| w == b"\r\n") {
            match stream.read(&mut chunk).await {
                Ok(0) | Err(_) => break,
                Ok(n) => buf.extend_from_slice(&chunk[..n]),
            }
        }
        let end = buf.windows(2).position(|w| w == b"\r\n")?;
        String::from_utf8(buf[..end].to_vec()).ok()
    };
    tokio::time::timeout(Duration::from_secs(5), read)
        .await
        .ok()
        .flatten()
}

async fn respond(stream: &mut TcpStream, status: &str, body: &str) {
    let reply = format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(reply.as_bytes()).await;
    let _ = stream.shutdown().await;
}

fn page(message: &str) -> String {
    let escaped = message
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;");
    format!("<!doctype html><meta charset=\"utf-8\"><title>ptc</title><p>{escaped}</p>")
}

/// Text from the other side is untrusted: keep `[A-Za-z0-9_.-]`, 100 at most.
fn sanitize(text: &str) -> String {
    text.chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'))
        .take(100)
        .collect()
}

/// `a=b&c=d` with percent-escapes (and `+` as a space) decoded.
fn parse_query(query: &str) -> Vec<(String, String)> {
    query
        .split('&')
        .filter(|pair| !pair.is_empty())
        .map(|pair| {
            let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
            (percent_decode(k), percent_decode(v))
        })
        .collect()
}

fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => out.push(b' '),
            b'%' if i + 3 <= bytes.len() => {
                let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).ok();
                match hex.and_then(|h| u8::from_str_radix(h, 16).ok()) {
                    Some(b) => {
                        out.push(b);
                        i += 2;
                    }
                    None => out.push(b'%'),
                }
            }
            b => out.push(b),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

// ---- status ----

/// One `url` server's state, from what is stored: no network.
struct Row {
    server: String,
    /// The URL's origin only: a path or query can hold an API key.
    origin: String,
    state: &'static str,
    expires_at: Option<u64>,
    renews: Option<bool>,
    problem: Option<String>,
}

/// Scheme, host and port of `url`, or `(not shown)` when it doesn't parse.
/// Some servers keep an API key in the path or query, and status output can
/// end up in an agent's transcript.
fn origin(url: &str) -> String {
    match reqwest::Url::parse(url) {
        Ok(parsed) if parsed.origin().is_tuple() => parsed.origin().ascii_serialization(),
        _ => "(not shown)".to_string(),
    }
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

fn rows(path: &Path) -> Result<Vec<Row>> {
    let loaded = config::load(path)?;
    let mut rows = Vec::new();
    for (name, server) in &loaded.servers {
        let Some(url) = &server.url else { continue };
        let store = Store::new(auth_dir(path), name, url);
        let mut row = Row {
            server: name.clone(),
            origin: origin(url),
            state: "needs_sign_in",
            expires_at: None,
            renews: None,
            problem: None,
        };
        match store.read() {
            Ok(Some(saved)) => {
                row.state = "signed_in";
                // Read the token's fields through JSON, so no token is ever
                // held in a variable here.
                let creds = serde_json::to_value(&saved.credentials).unwrap_or(Value::Null);
                let token = &creds["token_response"];
                let received = creds["token_received_at"].as_u64();
                row.expires_at = received
                    .zip(token["expires_in"].as_u64())
                    .map(|(r, e)| r + e);
                row.renews = Some(token["refresh_token"].is_string());
            }
            Ok(None) => {
                if !server.headers.is_empty() {
                    row.state = "uses_headers";
                }
            }
            Err(e) => row.problem = Some(format!("{e:#}")),
        }
        rows.push(row);
    }
    Ok(rows)
}

pub fn status(config_flag: Option<PathBuf>, json: bool) -> Result<()> {
    let path = config_path(config_flag)?;
    let rows = rows(&path)?;
    if json {
        let list: Vec<Value> = rows
            .iter()
            .map(|r| {
                let mut o = json!({ "server": r.server, "origin": r.origin, "state": r.state });
                if let Some(at) = r.expires_at {
                    o["expires_at"] = json!(iso(at));
                }
                if let Some(renews) = r.renews {
                    o["renews"] = json!(renews);
                }
                if let Some(problem) = &r.problem {
                    o["problem"] = json!(problem);
                }
                o
            })
            .collect();
        println!("{}", serde_json::to_string_pretty(&list)?);
        return Ok(());
    }
    if rows.is_empty() {
        println!("No `url` servers in {}.", path.display());
        return Ok(());
    }
    for (i, r) in rows.iter().enumerate() {
        if i > 0 {
            println!();
        }
        println!("{}", r.server);
        let state = match r.state {
            "signed_in" => "signed in".to_string(),
            "uses_headers" => "uses headers from the config".to_string(),
            _ => format!("needs a sign-in: run `ptc auth login {}`", r.server),
        };
        println!("  State    {state}");
        println!("  Origin   {}", r.origin);
        if let Some(problem) = &r.problem {
            println!("  Problem  {problem}");
        }
        if r.state == "signed_in" {
            let expires = match r.expires_at {
                Some(at) => format!("{} ({})", human(at), relative(at, now())),
                None => "not reported".to_string(),
            };
            println!("  Expires  {expires}");
            match r.renews {
                Some(true) => println!("  Renews   yes, on its own"),
                _ => println!("  Renews   no; sign in again when it expires"),
            }
        }
    }
    Ok(())
}

/// `2026-12-16 14:03:22 UTC`.
fn human(epoch: u64) -> String {
    let (y, mo, d, h, mi, s) = civil(epoch);
    format!("{y:04}-{mo:02}-{d:02} {h:02}:{mi:02}:{s:02} UTC")
}

/// `2026-12-16T14:03:22Z`.
fn iso(epoch: u64) -> String {
    let (y, mo, d, h, mi, s) = civil(epoch);
    format!("{y:04}-{mo:02}-{d:02}T{h:02}:{mi:02}:{s:02}Z")
}

/// Epoch seconds to UTC (year, month, day, hour, minute, second), by Howard
/// Hinnant's days-to-civil algorithm.
fn civil(epoch: u64) -> (i64, u32, u32, u32, u32, u32) {
    let days = (epoch / 86_400) as i64;
    let rem = (epoch % 86_400) as u32;
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let y = yoe + era * 400 + i64::from(m <= 2);
    (y, m, d, rem / 3600, rem % 3600 / 60, rem % 60)
}

fn relative(at: u64, now: u64) -> String {
    let (secs, past) = if at >= now {
        (at - now, false)
    } else {
        (now - at, true)
    };
    let span = match secs {
        0..=89 => format!("{secs} s"),
        90..=5399 => format!("{} min", (secs + 30) / 60),
        5400..=129_599 => format!("{} h", (secs + 1800) / 3600),
        _ => format!("{} days", (secs + 43_200) / 86_400),
    };
    if past {
        format!("{span} ago")
    } else {
        format!("in {span}")
    }
}

// ---- logout ----

pub fn logout(config_flag: Option<PathBuf>, name: &str) -> Result<()> {
    let path = config_path(config_flag)?;
    let (_, store) = url_server(&path, name)?;
    if store.delete()? {
        println!("Signed out of {name}.");
    } else {
        println!("Nothing stored for {name}; it was not signed in.");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn listener() -> (TcpListener, u16) {
        let l = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let port = l.local_addr().unwrap().port();
        (l, port)
    }

    /// Sends one request and returns the status line of the reply.
    async fn get(port: u16, target: &str) -> String {
        let mut s = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        s.write_all(format!("GET {target} HTTP/1.1\r\nHost: x\r\n\r\n").as_bytes())
            .await
            .unwrap();
        let mut reply = String::new();
        s.read_to_string(&mut reply).await.unwrap();
        reply.lines().next().unwrap_or("").to_string()
    }

    #[tokio::test]
    async fn other_paths_get_404_and_the_callback_is_returned() {
        let (l, port) = listener().await;
        let client = tokio::spawn(async move {
            let not_found = get(port, "/favicon.ico").await;
            let bad = get(port, "/callback").await;
            let ok = get(port, "/callback?code=a%20b&state=s1&iss=http%3A%2F%2Fx").await;
            (not_found, bad, ok)
        });
        let mut cb = wait_for_callback(&l, Duration::from_secs(10))
            .await
            .unwrap();
        assert_eq!((cb.code.as_str(), cb.state.as_str()), ("a b", "s1"));
        assert_eq!(cb.issuer.as_deref(), Some("http://x"));
        respond(&mut cb.stream, "200 OK", "done").await;
        let (not_found, bad, ok) = client.await.unwrap();
        assert!(not_found.contains("404"), "{not_found}");
        assert!(bad.contains("400"), "{bad}");
        assert!(ok.contains("200"), "{ok}");
    }

    #[tokio::test]
    async fn an_error_callback_fails_with_a_clean_code() {
        let (l, port) = listener().await;
        tokio::spawn(async move {
            get(
                port,
                "/callback?error=access_denied%3Cscript%3E&error_description=x",
            )
            .await
        });
        let err = wait_for_callback(&l, Duration::from_secs(10))
            .await
            .err()
            .unwrap()
            .to_string();
        assert!(err.ends_with("access_deniedscript"), "{err}");
    }

    #[tokio::test]
    async fn it_times_out_with_a_clear_message() {
        let (l, _) = listener().await;
        let err = wait_for_callback(&l, Duration::from_millis(100))
            .await
            .err()
            .unwrap()
            .to_string();
        assert!(err.contains("timed out"), "{err}");
    }

    #[test]
    fn sanitize_keeps_a_safe_alphabet_and_100_chars() {
        assert_eq!(sanitize("a b/c\u{1b}[31m_.-Z9"), "abc31m_.-Z9");
        assert_eq!(sanitize(&"x".repeat(500)).len(), 100);
    }

    #[test]
    fn dates_and_spans_read_well() {
        assert_eq!(iso(0), "1970-01-01T00:00:00Z");
        assert_eq!(human(1781617402), "2026-06-16 13:43:22 UTC");
        assert_eq!(relative(100, 40), "in 60 s");
        assert_eq!(relative(40, 100), "60 s ago");
        assert_eq!(relative(10_000, 0), "in 3 h");
    }

    #[test]
    fn status_shows_the_origin_and_never_a_path_or_query() {
        assert_eq!(
            origin("https://mcp.example.com:8443/SECRETKEY/v2/mcp?key=SECRETQ#frag"),
            "https://mcp.example.com:8443"
        );
        assert_eq!(origin("http://127.0.0.1:5/mcp"), "http://127.0.0.1:5");
        assert_eq!(
            origin("https://user:SECRETPW@example.com/x"),
            "https://example.com"
        );
        assert_eq!(origin("not a url SECRETKEY"), "(not shown)");
        assert_eq!(origin("file:///SECRETKEY"), "(not shown)");
    }

    #[test]
    fn only_web_addresses_are_opened() {
        assert!(is_web_url("https://example.com/a"));
        assert!(is_web_url("HTTP://example.com"));
        assert!(!is_web_url("file:///etc/passwd"));
        assert!(!is_web_url("slack://open"));
        assert!(!is_web_url("javascript:alert(1)"));
        assert!(!is_web_url("httpx://example.com"));
        assert!(!open_browser("file:///etc/passwd"));
    }

    #[test]
    fn http_is_opened_only_for_loopback_hosts() {
        assert!(may_open("https://example.com/auth"));
        assert!(may_open("http://127.0.0.1:5/auth"));
        assert!(may_open("http://localhost:5/auth"));
        assert!(!may_open("http://example.com/auth"));
        assert!(!may_open("http://localhost.evil.com/auth"));
        assert!(!may_open("file:///etc/passwd"));
        assert!(!open_browser("http://example.com/auth"));
    }

    #[test]
    fn percent_decoding_handles_bad_escapes() {
        assert_eq!(percent_decode("a%2Fb+c%zz%4"), "a/b c%zz%4");
    }
}
