//! A fake OAuth-protected MCP server for ptc's end-to-end tests of
//! `ptc auth` and of `ptc serve` with a stored sign-in. Never use it for
//! anything real: tokens are guessable and nothing is persisted.
//!
//! It listens on 127.0.0.1 with a random port and prints its base URL on the
//! first line of stdout. The MCP endpoint is `<base>/mcp`.
//!
//! Options: `--expires-in <secs>` (access token lifetime, default 3600) and
//! `--reject-refresh` (answer every refresh with `invalid_grant`),
//! `--require-header NAME=VALUE` (answer 400 to an authorized `/mcp` request
//! without it), and `--redirect-mcp-to URL` (answer an authorized `/mcp`
//! request with a 307 to URL).
//!
//! It serves protected-resource metadata, authorization-server metadata (S256,
//! no client secret, `iss` in the redirect), `/register`, `/authorize` (which
//! approves at once), `/token` (authorization_code with a PKCE check, and a
//! rotating refresh_token), and `/mcp` (401 with a `WWW-Authenticate` challenge
//! without a live bearer token; one tool, `whoami`).

use std::collections::{HashMap, HashSet};
use std::convert::Infallible;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use bytes::Bytes;
use http_body_util::combinators::BoxBody;
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::service::{Service, service_fn};
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use hyper_util::service::TowerToHyperService;
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, ErrorData,
    ListToolsResult, PaginatedRequestParams, ServerCapabilities, ServerConfig, Tool,
};
use rmcp::service::RequestContext;
use rmcp::transport::streamable_http_server::session::local::LocalSessionManager;
use rmcp::transport::{StreamableHttpServerConfig, StreamableHttpService};
use rmcp::{RoleServer, ServerHandler};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

type Body = BoxBody<Bytes, Infallible>;

struct Whoami;

impl ServerHandler for Whoami {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        let schema: Map<String, Value> = json!({"type": "object", "properties": {}})
            .as_object()
            .cloned()
            .unwrap_or_default();
        Ok(ListToolsResult::with_all_items(vec![Tool::new(
            "whoami",
            "Say who is signed in.",
            schema,
        )]))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        match &*request.name {
            "whoami" => Ok(CallToolResult::success(vec![ContentBlock::text("fake-user")]).into()),
            other => Err(ErrorData::invalid_params(
                format!("no tool named {other}"),
                None,
            )),
        }
    }
}

#[derive(Default)]
struct State {
    counter: u64,
    /// client_id -> registered redirect URIs.
    clients: HashMap<String, Vec<String>>,
    /// code -> (client_id, code_challenge, redirect_uri).
    codes: HashMap<String, (String, String, String)>,
    /// access token -> when it stops working.
    access: HashMap<String, Instant>,
    refresh: HashSet<String>,
}

struct Shared {
    base: String,
    expires_in: u64,
    reject_refresh: bool,
    require_header: Option<(String, String)>,
    redirect_mcp_to: Option<String>,
    state: Mutex<State>,
}

impl Shared {
    fn next(&self, kind: &str) -> String {
        let mut st = self.state.lock().unwrap();
        st.counter += 1;
        format!("fake-{kind}-{}", st.counter)
    }
}

fn reply(status: StatusCode, content_type: &str, body: String) -> Response<Body> {
    Response::builder()
        .status(status)
        .header("content-type", content_type)
        .header("cache-control", "no-store")
        .body(Full::new(Bytes::from(body)).map_err(|n| match n {}).boxed())
        .unwrap()
}

fn json_reply(status: StatusCode, value: Value) -> Response<Body> {
    reply(status, "application/json", value.to_string())
}

fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => out.push(b' '),
            b'%' if i + 3 <= bytes.len() => {
                let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or("");
                match u8::from_str_radix(hex, 16) {
                    Ok(b) => {
                        out.push(b);
                        i += 2;
                    }
                    Err(_) => out.push(b'%'),
                }
            }
            b => out.push(b),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn percent_encode(text: &str) -> String {
    let mut out = String::new();
    for b in text.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn parse_form(text: &str) -> HashMap<String, String> {
    text.split('&')
        .filter(|p| !p.is_empty())
        .map(|p| {
            let (k, v) = p.split_once('=').unwrap_or((p, ""));
            (percent_decode(k), percent_decode(v))
        })
        .collect()
}

fn challenge(shared: &Shared) -> Response<Body> {
    let mut response = json_reply(StatusCode::UNAUTHORIZED, json!({"error": "unauthorized"}));
    response.headers_mut().insert(
        "www-authenticate",
        format!(
            "Bearer resource_metadata=\"{}/.well-known/oauth-protected-resource/mcp\"",
            shared.base
        )
        .parse()
        .unwrap(),
    );
    response
}

fn authorize(shared: &Shared, query: &str) -> Response<Body> {
    let q = parse_form(query);
    let get = |k: &str| q.get(k).cloned().unwrap_or_default();
    let bad = |why: &str| json_reply(StatusCode::BAD_REQUEST, json!({"error": why}));
    let (client_id, redirect) = (get("client_id"), get("redirect_uri"));
    let mut st = shared.state.lock().unwrap();
    if !st
        .clients
        .get(&client_id)
        .is_some_and(|uris| uris.contains(&redirect))
    {
        return bad("unknown client or redirect_uri");
    }
    if get("response_type") != "code" || get("code_challenge_method") != "S256" {
        return bad("need response_type=code and S256");
    }
    st.counter += 1;
    let code = format!("fake-code-{}", st.counter);
    st.codes.insert(
        code.clone(),
        (client_id, get("code_challenge"), redirect.clone()),
    );
    let location = format!(
        "{redirect}?code={}&state={}&iss={}",
        percent_encode(&code),
        percent_encode(&get("state")),
        percent_encode(&shared.base)
    );
    Response::builder()
        .status(StatusCode::FOUND)
        .header("location", location)
        .body(Full::new(Bytes::new()).map_err(|n| match n {}).boxed())
        .unwrap()
}

fn token_response(shared: &Shared) -> Value {
    let access = shared.next("access");
    let refresh = shared.next("refresh");
    let mut st = shared.state.lock().unwrap();
    st.access.insert(
        access.clone(),
        Instant::now() + Duration::from_secs(shared.expires_in),
    );
    st.refresh.insert(refresh.clone());
    json!({
        "access_token": access,
        "token_type": "Bearer",
        "expires_in": shared.expires_in,
        "refresh_token": refresh,
        "scope": "mcp",
    })
}

fn token(shared: &Shared, form: &str) -> Response<Body> {
    let f = parse_form(form);
    let get = |k: &str| f.get(k).cloned().unwrap_or_default();
    let invalid = |why: &str| json_reply(StatusCode::BAD_REQUEST, json!({"error": why}));
    match get("grant_type").as_str() {
        "authorization_code" => {
            let entry = shared.state.lock().unwrap().codes.remove(&get("code"));
            let Some((client_id, challenge, redirect)) = entry else {
                return invalid("invalid_grant");
            };
            let verifier = URL_SAFE_NO_PAD.encode(Sha256::digest(get("code_verifier").as_bytes()));
            if client_id != get("client_id")
                || redirect != get("redirect_uri")
                || verifier != challenge
            {
                return invalid("invalid_grant");
            }
            json_reply(StatusCode::OK, token_response(shared))
        }
        "refresh_token" => {
            if shared.reject_refresh {
                return invalid("invalid_grant");
            }
            // Rotating: a refresh token works once.
            if !shared
                .state
                .lock()
                .unwrap()
                .refresh
                .remove(&get("refresh_token"))
            {
                return invalid("invalid_grant");
            }
            json_reply(StatusCode::OK, token_response(shared))
        }
        _ => invalid("unsupported_grant_type"),
    }
}

async fn route<S>(
    shared: Arc<Shared>,
    mcp: TowerToHyperService<S>,
    req: Request<Incoming>,
) -> Result<Response<Body>, Infallible>
where
    TowerToHyperService<S>:
        Service<Request<Incoming>, Response = Response<Body>, Error = Infallible>,
{
    let path = req.uri().path().to_string();
    let query = req.uri().query().unwrap_or("").to_string();
    let base = shared.base.clone();
    let response = match (req.method().clone(), path.as_str()) {
        (Method::GET, "/.well-known/oauth-protected-resource/mcp") => json_reply(
            StatusCode::OK,
            json!({
                "resource": format!("{base}/mcp"),
                "authorization_servers": [base],
                "scopes_supported": ["mcp"],
            }),
        ),
        (Method::GET, "/.well-known/oauth-authorization-server") => json_reply(
            StatusCode::OK,
            json!({
                "issuer": base,
                "authorization_endpoint": format!("{base}/authorize"),
                "token_endpoint": format!("{base}/token"),
                "registration_endpoint": format!("{base}/register"),
                "response_types_supported": ["code"],
                "grant_types_supported": ["authorization_code", "refresh_token"],
                "code_challenge_methods_supported": ["S256"],
                "token_endpoint_auth_methods_supported": ["none"],
                "scopes_supported": ["mcp"],
                "authorization_response_iss_parameter_supported": true,
            }),
        ),
        (Method::POST, "/register") => {
            let bytes = req
                .into_body()
                .collect()
                .await
                .map(|b| b.to_bytes())
                .unwrap_or_default();
            let body: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
            let uris: Vec<String> = body["redirect_uris"]
                .as_array()
                .map(|a| {
                    a.iter()
                        .filter_map(|u| u.as_str().map(String::from))
                        .collect()
                })
                .unwrap_or_default();
            if uris.is_empty() {
                json_reply(
                    StatusCode::BAD_REQUEST,
                    json!({"error": "invalid_redirect_uri"}),
                )
            } else {
                let client_id = shared.next("client");
                shared
                    .state
                    .lock()
                    .unwrap()
                    .clients
                    .insert(client_id.clone(), uris.clone());
                json_reply(
                    StatusCode::CREATED,
                    json!({
                        "client_id": client_id,
                        "redirect_uris": uris,
                        "token_endpoint_auth_method": "none",
                        "grant_types": ["authorization_code", "refresh_token"],
                        "response_types": ["code"],
                    }),
                )
            }
        }
        (Method::GET, "/authorize") => authorize(&shared, &query),
        (Method::POST, "/token") => {
            let bytes = req
                .into_body()
                .collect()
                .await
                .map(|b| b.to_bytes())
                .unwrap_or_default();
            token(&shared, &String::from_utf8_lossy(&bytes))
        }
        (_, "/mcp") => {
            let bearer = req
                .headers()
                .get("authorization")
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.strip_prefix("Bearer "))
                .map(str::to_string);
            let live = bearer.is_some_and(|t| {
                shared
                    .state
                    .lock()
                    .unwrap()
                    .access
                    .get(&t)
                    .is_some_and(|until| *until > Instant::now())
            });
            if live {
                // One token only: a second Authorization header is refused.
                if req.headers().get_all("authorization").iter().count() != 1 {
                    return Ok(json_reply(
                        StatusCode::BAD_REQUEST,
                        json!({"error": "more than one Authorization header"}),
                    ));
                }
                if let Some(to) = &shared.redirect_mcp_to {
                    return Ok(Response::builder()
                        .status(StatusCode::TEMPORARY_REDIRECT)
                        .header("location", to)
                        .body(Full::new(Bytes::new()).map_err(|n| match n {}).boxed())
                        .unwrap());
                }
                if let Some((name, value)) = &shared.require_header {
                    let seen = req
                        .headers()
                        .get(name.as_str())
                        .and_then(|v| v.to_str().ok());
                    if seen != Some(value.as_str()) {
                        return Ok(json_reply(
                            StatusCode::BAD_REQUEST,
                            json!({"error": "missing the required header"}),
                        ));
                    }
                }
                return mcp.call(req).await;
            }
            challenge(&shared)
        }
        _ => json_reply(StatusCode::NOT_FOUND, json!({"error": "not found"})),
    };
    Ok(response)
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let mut expires_in = 3600;
    let mut reject_refresh = false;
    let mut require_header = None;
    let mut redirect_mcp_to = None;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--expires-in" => {
                expires_in = args
                    .next()
                    .and_then(|v| v.parse().ok())
                    .ok_or_else(|| anyhow::anyhow!("--expires-in needs a number of seconds"))?;
            }
            "--reject-refresh" => reject_refresh = true,
            "--require-header" => {
                let pair = args.next().unwrap_or_default();
                let (name, value) = pair
                    .split_once('=')
                    .ok_or_else(|| anyhow::anyhow!("--require-header needs NAME=VALUE"))?;
                require_header = Some((name.to_ascii_lowercase(), value.to_string()));
            }
            "--redirect-mcp-to" => redirect_mcp_to = args.next(),
            other => anyhow::bail!("unknown option {other}"),
        }
    }
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await?;
    let base = format!("http://127.0.0.1:{}", listener.local_addr()?.port());
    println!("{base}");
    let shared = Arc::new(Shared {
        base,
        expires_in,
        reject_refresh,
        require_header,
        redirect_mcp_to,
        state: Mutex::new(State::default()),
    });
    let mcp = TowerToHyperService::new(StreamableHttpService::new(
        || Ok(Whoami),
        Arc::new(LocalSessionManager::default()),
        StreamableHttpServerConfig::default(),
    ));
    loop {
        let (stream, _) = listener.accept().await?;
        let (shared, mcp) = (shared.clone(), mcp.clone());
        tokio::spawn(async move {
            let service = service_fn(move |req| route(shared.clone(), mcp.clone(), req));
            let _ = hyper::server::conn::http1::Builder::new()
                .serve_connection(TokioIo::new(stream), service)
                .await;
        });
    }
}
