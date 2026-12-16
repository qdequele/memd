//! OAuth 2.1 client for the Meilisearch Lab: discovery (RFC 8414), dynamic
//! client registration (RFC 7591), authorization code + PKCE S256 (RFC 7636)
//! over a loopback redirect (RFC 8252), device authorization (RFC 8628) for a
//! machine with no browser, and refresh-token rotation.
//!
//! memd sends no project: the user picks the team and the Lab project on the
//! Lab's consent page (browser or device), and the tokens act in that project
//! only. One sign-in is one project.

use super::credentials::{Credentials, Secret};
use anyhow::{Context, Result, bail};
use base64::Engine;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

/// What memd asks for: the MCP base scope plus the Memory service.
pub const SCOPE: &str = "mcp memory";
const CLIENT_NAME: &str = "memd";
const HTTP_TIMEOUT: Duration = Duration::from_secs(30);

/// RFC 8414 authorization server metadata (the fields memd uses).
#[derive(Debug, Clone, Deserialize)]
pub struct ServerMetadata {
    pub authorization_endpoint: String,
    pub token_endpoint: String,
    pub registration_endpoint: String,
    /// RFC 8628; absent on a Lab older than the device sign-in.
    #[serde(default)]
    pub device_authorization_endpoint: Option<String>,
}

/// A token endpoint response.
#[derive(Debug, Clone, Deserialize)]
pub struct TokenResponse {
    pub access_token: Secret,
    #[serde(default)]
    pub refresh_token: Option<Secret>,
    #[serde(default)]
    pub expires_in: Option<i64>,
}

#[derive(Debug, Deserialize)]
struct OAuthErrorBody {
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    error_description: Option<String>,
}

fn http() -> reqwest::Client {
    reqwest::Client::builder()
        .timeout(HTTP_TIMEOUT)
        .build()
        .unwrap_or_default()
}

/// An error answered by an OAuth endpoint (RFC 6749 section 5.2).
#[derive(Debug, Clone)]
pub struct OAuthError {
    /// What memd was doing (`token refresh`, ...).
    pub what: String,
    /// The OAuth `error` code, e.g. `invalid_grant`.
    pub error: Option<String>,
    /// `error_description`, else the code, else the HTTP status.
    pub detail: String,
}

impl std::fmt::Display for OAuthError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} failed: {}", self.what, self.detail)
    }
}

impl std::error::Error for OAuthError {}

/// The OAuth error code of `e`, if it is an [`OAuthError`].
pub fn oauth_error_code(e: &anyhow::Error) -> Option<&str> {
    e.downcast_ref::<OAuthError>()
        .and_then(|o| o.error.as_deref())
}

/// Turn a non-success OAuth response into a readable error.
async fn oauth_error(what: &str, resp: reqwest::Response) -> anyhow::Error {
    let status = resp.status();
    let body: Option<OAuthErrorBody> = resp.json().await.ok();
    let (error, description) = body
        .map(|b| (b.error, b.error_description))
        .unwrap_or_default();
    let detail = description
        .or_else(|| error.clone())
        .unwrap_or_else(|| status.to_string());
    OAuthError {
        what: what.to_string(),
        error,
        detail,
    }
    .into()
}

/// `GET {lab_url}/.well-known/oauth-authorization-server`.
pub async fn discover(lab_url: &str) -> Result<ServerMetadata> {
    let url = format!(
        "{}/.well-known/oauth-authorization-server",
        lab_url.trim_end_matches('/')
    );
    let resp = http()
        .get(&url)
        .send()
        .await
        .with_context(|| format!("could not reach Meilisearch Lab at {lab_url}"))?;
    if !resp.status().is_success() {
        return Err(oauth_error("OAuth discovery", resp).await);
    }
    resp.json()
        .await
        .context("reading the Lab's OAuth server metadata")
}

#[derive(Serialize)]
struct Registration<'a> {
    client_name: &'a str,
    redirect_uris: [&'a str; 1],
    grant_types: [&'a str; 2],
    response_types: [&'a str; 1],
    token_endpoint_auth_method: &'a str,
}

#[derive(Deserialize)]
struct Registered {
    client_id: String,
}

/// Register a public client for `redirect_uri`; returns its `client_id`.
pub async fn register(meta: &ServerMetadata, redirect_uri: &str) -> Result<String> {
    let body = Registration {
        client_name: CLIENT_NAME,
        redirect_uris: [redirect_uri],
        grant_types: ["authorization_code", "refresh_token"],
        response_types: ["code"],
        token_endpoint_auth_method: "none",
    };
    let resp = http()
        .post(&meta.registration_endpoint)
        .json(&body)
        .send()
        .await
        .context("registering memd with the Lab")?;
    if !resp.status().is_success() {
        return Err(oauth_error("client registration", resp).await);
    }
    Ok(resp.json::<Registered>().await?.client_id)
}

/// A PKCE verifier and its S256 challenge.
pub struct Pkce {
    pub verifier: String,
    pub challenge: String,
}

/// 32 random bytes, base64url without padding (43 characters).
pub fn random_token() -> String {
    let mut bytes = [0u8; 32];
    bytes[..16].copy_from_slice(uuid::Uuid::new_v4().as_bytes());
    bytes[16..].copy_from_slice(uuid::Uuid::new_v4().as_bytes());
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

impl Pkce {
    pub fn new() -> Self {
        let verifier = random_token();
        let challenge = challenge_for(&verifier);
        Self {
            verifier,
            challenge,
        }
    }
}

/// `BASE64URL(SHA256(verifier))`, unpadded (RFC 7636 S256).
pub fn challenge_for(verifier: &str) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()))
}

/// The browser URL that starts the authorization.
pub fn authorize_url(
    meta: &ServerMetadata,
    client_id: &str,
    redirect_uri: &str,
    pkce: &Pkce,
    state: &str,
) -> Result<String> {
    let url = reqwest::Url::parse_with_params(
        &meta.authorization_endpoint,
        &[
            ("response_type", "code"),
            ("client_id", client_id),
            ("redirect_uri", redirect_uri),
            ("code_challenge", pkce.challenge.as_str()),
            ("code_challenge_method", "S256"),
            ("state", state),
            ("scope", SCOPE),
        ],
    )
    .context("building the authorize URL")?;
    Ok(url.to_string())
}

/// What the browser brought back to the loopback listener.
#[derive(Debug, PartialEq, Eq)]
pub enum Callback {
    Code(String),
    Denied(String),
}

/// Parse a callback request target (`/callback?code=…&state=…`), checking
/// `state`. `Ok(None)` for unrelated requests (favicon, …).
pub fn parse_callback(target: &str, expected_state: &str) -> Result<Option<Callback>> {
    let url = reqwest::Url::parse(&format!("http://127.0.0.1{target}"))
        .context("parsing the OAuth callback")?;
    if url.path() != "/callback" {
        return Ok(None);
    }
    let get = |k: &str| {
        url.query_pairs()
            .find(|(key, _)| key == k)
            .map(|(_, v)| v.into_owned())
    };
    if get("state").as_deref() != Some(expected_state) {
        bail!("the OAuth callback's state does not match (possible CSRF); run `memd login` again");
    }
    if let Some(err) = get("error") {
        let desc = get("error_description").unwrap_or_default();
        return Ok(Some(Callback::Denied(
            format!("{err} {desc}").trim().to_string(),
        )));
    }
    match get("code") {
        Some(code) if !code.is_empty() => Ok(Some(Callback::Code(code))),
        _ => bail!("the OAuth callback carried no code"),
    }
}

/// Serve the loopback redirect until the browser delivers the code (or a
/// denial). Answers each request with a tiny HTML page.
pub async fn await_callback(listener: TcpListener, expected_state: &str) -> Result<String> {
    loop {
        let (mut stream, _) = listener.accept().await?;
        let mut buf = vec![0u8; 8192];
        let mut len = 0;
        // Read until the end of the request line/headers (or the buffer).
        loop {
            let n = stream.read(&mut buf[len..]).await.unwrap_or(0);
            if n == 0 {
                break;
            }
            len += n;
            if buf[..len].windows(4).any(|w| w == b"\r\n\r\n") || len == buf.len() {
                break;
            }
        }
        let head = String::from_utf8_lossy(&buf[..len]).to_string();
        let target = head
            .lines()
            .next()
            .and_then(|l| l.split_whitespace().nth(1))
            .unwrap_or("/")
            .to_string();
        let outcome = parse_callback(&target, expected_state);
        let (status, page) = match &outcome {
            Ok(None) => ("404 Not Found", "Not found."),
            Ok(Some(Callback::Code(_))) => (
                "200 OK",
                "memd is signed in to Meilisearch Lab. You can close this tab.",
            ),
            Ok(Some(Callback::Denied(_))) => (
                "200 OK",
                "Access was denied; memd is not signed in. You can close this tab.",
            ),
            Err(_) => (
                "400 Bad Request",
                "memd could not complete the sign-in. Check the terminal.",
            ),
        };
        let html = format!(
            "<!doctype html><meta charset=utf-8><title>memd</title><body style=\"font-family:sans-serif;margin:3em\"><p>{page}</p></body>"
        );
        let resp = format!(
            "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{html}",
            html.len()
        );
        let _ = stream.write_all(resp.as_bytes()).await;
        let _ = stream.shutdown().await;
        match outcome? {
            None => continue,
            Some(Callback::Code(code)) => return Ok(code),
            Some(Callback::Denied(why)) => bail!("the Lab sign-in was denied: {why}"),
        }
    }
}

/// Exchange an authorization code for tokens.
pub async fn exchange_code(
    token_endpoint: &str,
    client_id: &str,
    code: &str,
    verifier: &str,
    redirect_uri: &str,
) -> Result<TokenResponse> {
    let resp = http()
        .post(token_endpoint)
        .form(&[
            ("grant_type", "authorization_code"),
            ("code", code),
            ("code_verifier", verifier),
            ("redirect_uri", redirect_uri),
            ("client_id", client_id),
        ])
        .send()
        .await
        .context("exchanging the authorization code")?;
    if !resp.status().is_success() {
        return Err(oauth_error("token exchange", resp).await);
    }
    resp.json().await.context("reading the token response")
}

/// Rotate a refresh token. The old one is consumed by the Lab.
pub async fn refresh(
    token_endpoint: &str,
    client_id: Option<&str>,
    refresh_token: &str,
) -> Result<TokenResponse> {
    let mut form = vec![
        ("grant_type", "refresh_token"),
        ("refresh_token", refresh_token),
    ];
    if let Some(id) = client_id {
        form.push(("client_id", id));
    }
    let resp = http()
        .post(token_endpoint)
        .form(&form)
        .send()
        .await
        .context("refreshing the Lab login")?;
    if !resp.status().is_success() {
        return Err(oauth_error("token refresh", resp).await);
    }
    resp.json().await.context("reading the token response")
}

/// Store a token response into `creds`.
pub fn apply_tokens(creds: &mut Credentials, tokens: TokenResponse, now: i64) {
    creds.access_token = Some(tokens.access_token);
    if let Some(r) = tokens.refresh_token {
        creds.refresh_token = Some(r);
    }
    creds.expires_at = tokens.expires_in.map(|s| now + s);
}

/// Open `url` in the default browser (best effort). Does not wait for the
/// opener: some (`xdg-open` with a terminal browser) block until the page is
/// loaded, which needs the callback listener to be serving already.
pub fn open_browser(url: &str) -> bool {
    let cmd = if cfg!(target_os = "macos") {
        "open"
    } else {
        "xdg-open"
    };
    match std::process::Command::new(cmd)
        .arg(url)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
    {
        Ok(mut child) => {
            // Reap it in the background so it never lingers as a zombie.
            std::thread::spawn(move || {
                let _ = child.wait();
            });
            true
        }
        Err(_) => false,
    }
}

/// The browser flow: register, authorize in the browser, receive the code on
/// a loopback port, exchange it. Returns credentials.
pub async fn browser_login(lab_url: &str, meta: ServerMetadata) -> Result<Credentials> {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .context("binding a loopback port for the OAuth redirect")?;
    let port = listener.local_addr()?.port();
    let redirect_uri = format!("http://127.0.0.1:{port}/callback");
    let client_id = register(&meta, &redirect_uri).await?;
    let pkce = Pkce::new();
    let state = random_token();
    let url = authorize_url(&meta, &client_id, &redirect_uri, &pkce, &state)?;

    // Serve the redirect before the browser can reach it.
    let expected = state.clone();
    let callback = tokio::spawn(async move {
        tokio::time::timeout(
            Duration::from_secs(600),
            await_callback(listener, &expected),
        )
        .await
    });
    println!("Opening your browser to sign in to Meilisearch Lab.");
    println!("{CONSENT_NOTE}");
    println!("If it does not open, visit this URL on this machine:\n\n  {url}\n");
    println!("(No browser on this machine? Run `memd login --device` instead.)");
    if !open_browser(&url) {
        println!("(could not open a browser automatically)");
    }
    println!("Waiting for the sign-in to complete…");

    let code = callback
        .await
        .context("the OAuth callback listener stopped")?
        .map_err(|_| anyhow::anyhow!("timed out waiting for the browser sign-in (10 minutes)"))??;
    let tokens = exchange_code(
        &meta.token_endpoint,
        &client_id,
        &code,
        &pkce.verifier,
        &redirect_uri,
    )
    .await?;
    Ok(credentials(lab_url, client_id, meta.token_endpoint, tokens))
}

fn credentials(
    lab_url: &str,
    client_id: String,
    token_endpoint: String,
    tokens: TokenResponse,
) -> Credentials {
    // The project is learnt after the sign-in, from `GET /memory`.
    let mut creds = Credentials {
        lab_url: lab_url.to_string(),
        client_id: Some(client_id),
        token_endpoint: Some(token_endpoint),
        ..Default::default()
    };
    apply_tokens(&mut creds, tokens, crate::memory::model::now_secs());
    creds
}

// --- device authorization (RFC 8628) ---------------------------------------------

/// The RFC 8628 grant type.
pub const DEVICE_GRANT: &str = "urn:ietf:params:oauth:grant-type:device_code";
/// RFC 8628 section 3.5: seconds added to the interval on `slow_down`.
const SLOW_DOWN_STEP: u64 = 5;
/// RFC 8628 section 3.2: the interval when the server names none.
fn default_interval() -> u64 {
    5
}

#[derive(Serialize)]
struct DeviceRegistration<'a> {
    client_name: &'a str,
    grant_types: [&'a str; 2],
    token_endpoint_auth_method: &'a str,
}

/// Register a public client that only uses the device grant (no redirect
/// URI); returns its `client_id`.
pub async fn register_device(meta: &ServerMetadata) -> Result<String> {
    let body = DeviceRegistration {
        client_name: CLIENT_NAME,
        grant_types: [DEVICE_GRANT, "refresh_token"],
        token_endpoint_auth_method: "none",
    };
    let resp = http()
        .post(&meta.registration_endpoint)
        .json(&body)
        .send()
        .await
        .context("registering memd with the Lab")?;
    if !resp.status().is_success() {
        return Err(oauth_error("client registration", resp).await);
    }
    Ok(resp.json::<Registered>().await?.client_id)
}

/// The device authorization response (RFC 8628 section 3.2).
#[derive(Debug, Clone, Deserialize)]
pub struct DeviceAuthorization {
    pub device_code: Secret,
    pub user_code: String,
    pub verification_uri: String,
    #[serde(default)]
    pub verification_uri_complete: Option<String>,
    pub expires_in: u64,
    #[serde(default = "default_interval")]
    pub interval: u64,
}

/// `POST {device_authorization_endpoint}`: the device and user codes.
pub async fn request_device_code(endpoint: &str, client_id: &str) -> Result<DeviceAuthorization> {
    let resp = http()
        .post(endpoint)
        .form(&[("client_id", client_id), ("scope", SCOPE)])
        .send()
        .await
        .context("asking the Lab for a sign-in code")?;
    if !resp.status().is_success() {
        return Err(oauth_error("device authorization", resp).await);
    }
    resp.json()
        .await
        .context("reading the device authorization response")
}

/// What one poll of the token endpoint said.
enum Poll {
    Tokens(TokenResponse),
    Pending,
    SlowDown,
    /// The Lab could not be reached or failed (5xx): try again next time.
    Retry,
}

async fn poll_once(token_endpoint: &str, client_id: &str, device_code: &str) -> Result<Poll> {
    let resp = match http()
        .post(token_endpoint)
        .form(&[
            ("grant_type", DEVICE_GRANT),
            ("device_code", device_code),
            ("client_id", client_id),
        ])
        .send()
        .await
    {
        Ok(r) => r,
        Err(_) => return Ok(Poll::Retry),
    };
    let status = resp.status();
    if status.is_success() {
        return Ok(Poll::Tokens(
            resp.json().await.context("reading the token response")?,
        ));
    }
    if status.is_server_error() {
        return Ok(Poll::Retry);
    }
    let body: Option<OAuthErrorBody> = resp.json().await.ok();
    let (error, desc) = body
        .map(|b| (b.error, b.error_description))
        .unwrap_or_default();
    match error.as_deref() {
        Some("authorization_pending") => Ok(Poll::Pending),
        Some("slow_down") => Ok(Poll::SlowDown),
        Some("access_denied") => {
            bail!("the sign-in was refused on the Lab's page; memd is not signed in")
        }
        Some("expired_token") => bail!(
            "the sign-in code expired before it was approved; run `memd login --device` again"
        ),
        Some("invalid_grant") => bail!(
            "the Lab no longer accepts this sign-in ({}); run `memd login --device` again",
            desc.as_deref().unwrap_or("invalid device code")
        ),
        other => bail!(
            "device sign-in failed: {}",
            desc.or(other.map(String::from))
                .unwrap_or_else(|| status.to_string())
        ),
    }
}

fn units(unit: Duration, n: u64) -> Duration {
    unit.saturating_mul(u32::try_from(n).unwrap_or(u32::MAX))
}

/// Poll the token endpoint every `interval` until the user answers, adding
/// 5 to the interval on `slow_down` and giving up after `expires_in`. `unit`
/// is the length of one of the Lab's seconds (one second, except in tests).
pub async fn poll_for_tokens(
    token_endpoint: &str,
    client_id: &str,
    auth: &DeviceAuthorization,
    unit: Duration,
) -> Result<TokenResponse> {
    let deadline = tokio::time::Instant::now() + units(unit, auth.expires_in);
    let mut interval = auth.interval.max(1);
    loop {
        let wait = units(unit, interval);
        if tokio::time::Instant::now() + wait > deadline {
            bail!(
                "the sign-in code expired before it was approved; run `memd login --device` again"
            );
        }
        tokio::time::sleep(wait).await;
        match poll_once(token_endpoint, client_id, auth.device_code.expose()).await? {
            Poll::Tokens(t) => return Ok(t),
            Poll::Pending | Poll::Retry => {}
            Poll::SlowDown => interval += SLOW_DOWN_STEP,
        }
    }
}

/// What the user picks on the Lab's consent page, printed by both flows.
pub const CONSENT_NOTE: &str = "On the Lab's page, pick the team and the project memd works in: \
every memory memd reads and saves belongs to that project, shared with the team members who use it.";

fn print_device_codes(auth: &DeviceAuthorization) {
    println!("To sign in to Meilisearch Lab, open this page on any device:\n");
    println!("  {}\n", auth.verification_uri);
    println!("and enter the code:\n");
    println!("  {}\n", auth.user_code);
    println!("{CONSENT_NOTE}\n");
    if let Some(complete) = &auth.verification_uri_complete {
        println!("Or open this link, which carries the code:\n");
        println!("  {complete}\n");
    }
    println!(
        "Waiting for the sign-in (the code expires in {} minutes; Ctrl-C to cancel)…",
        auth.expires_in.div_ceil(60)
    );
}

/// The device flow: register a device-only client, show the codes, poll
/// until the user approves. Returns credentials.
pub async fn device_login(
    lab_url: &str,
    meta: ServerMetadata,
    unit: Duration,
) -> Result<Credentials> {
    let endpoint = meta
        .device_authorization_endpoint
        .clone()
        .context("this Lab does not offer the device sign-in")?;
    let client_id = register_device(&meta).await?;
    let auth = request_device_code(&endpoint, &client_id).await?;
    print_device_codes(&auth);
    let tokens = poll_for_tokens(&meta.token_endpoint, &client_id, &auth, unit).await?;
    Ok(credentials(lab_url, client_id, meta.token_endpoint, tokens))
}

// --- which flow ----------------------------------------------------------------------

/// How `memd login` signs in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Flow {
    /// Authorization code + PKCE over a loopback redirect.
    Browser,
    /// RFC 8628: a code typed on any device.
    Device,
}

/// The environment values that tell whether a browser can open here.
#[derive(Debug, Clone, Default)]
pub struct BrowserEnv {
    pub ssh_connection: Option<String>,
    pub ssh_tty: Option<String>,
    pub display: Option<String>,
    pub wayland_display: Option<String>,
    pub linux: bool,
}

impl BrowserEnv {
    pub fn from_process() -> Self {
        let var = |k: &str| std::env::var(k).ok();
        Self {
            ssh_connection: var("SSH_CONNECTION"),
            ssh_tty: var("SSH_TTY"),
            display: var("DISPLAY"),
            wayland_display: var("WAYLAND_DISPLAY"),
            linux: cfg!(target_os = "linux"),
        }
    }
}

/// Why no browser can open here, when that is so: an SSH session, or Linux
/// with no graphical display.
pub fn no_browser_reason(env: &BrowserEnv) -> Option<&'static str> {
    let set = |v: &Option<String>| v.as_deref().is_some_and(|s| !s.trim().is_empty());
    if set(&env.ssh_connection) || set(&env.ssh_tty) {
        Some("this is an SSH session")
    } else if env.linux && !set(&env.display) && !set(&env.wayland_display) {
        Some("no graphical display")
    } else {
        None
    }
}

/// The flow to use and the one-line note to print about the choice: the
/// forced flow, else the device flow when no browser can open here; the
/// browser flow when the Lab has no device endpoint (an older Lab).
pub fn resolve_flow(
    forced: Option<Flow>,
    env: &BrowserEnv,
    meta: &ServerMetadata,
) -> (Flow, Option<String>) {
    let (flow, why) = match forced {
        Some(f) => (f, None),
        None => match no_browser_reason(env) {
            Some(r) => (Flow::Device, Some(r)),
            None => (Flow::Browser, None),
        },
    };
    if flow == Flow::Device && meta.device_authorization_endpoint.is_none() {
        return (
            Flow::Browser,
            Some(
                "This Lab does not offer the sign-in with a code yet: using the browser sign-in."
                    .into(),
            ),
        );
    }
    let note = why.map(|r| {
        format!("No browser here ({r}): signing in with a code instead (`memd login --browser` forces the browser).")
    });
    (flow, note)
}

/// `memd login`: discover the Lab, pick the flow, sign in. Returns
/// credentials; nothing is saved here.
pub async fn login(lab_url: &str, forced: Option<Flow>, env: &BrowserEnv) -> Result<Credentials> {
    let lab_url = lab_url.trim_end_matches('/').to_string();
    let meta = discover(&lab_url).await?;
    let (flow, note) = resolve_flow(forced, env, &meta);
    if let Some(note) = note {
        println!("{note}");
    }
    match flow {
        Flow::Browser => browser_login(&lab_url, meta).await,
        Flow::Device => device_login(&lab_url, meta, Duration::from_secs(1)).await,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pkce_matches_rfc7636_appendix_b() {
        assert_eq!(
            challenge_for("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"),
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        );
        let p = Pkce::new();
        assert_eq!(p.verifier.len(), 43);
        assert_eq!(p.challenge, challenge_for(&p.verifier));
        assert_ne!(random_token(), random_token());
    }

    #[test]
    fn authorize_url_carries_pkce_state_and_scope() {
        let meta = ServerMetadata {
            authorization_endpoint: "https://lab.example/oauth/authorize".into(),
            token_endpoint: "https://lab.example/oauth/token".into(),
            registration_endpoint: "https://lab.example/oauth/register".into(),
            device_authorization_endpoint: None,
        };
        let pkce = Pkce::new();
        let url = authorize_url(
            &meta,
            "sxc_1",
            "http://127.0.0.1:5555/callback",
            &pkce,
            "st",
        )
        .unwrap();
        let parsed = reqwest::Url::parse(&url).unwrap();
        let q: std::collections::HashMap<_, _> = parsed.query_pairs().into_owned().collect();
        assert_eq!(q["response_type"], "code");
        assert_eq!(q["client_id"], "sxc_1");
        assert_eq!(q["redirect_uri"], "http://127.0.0.1:5555/callback");
        assert_eq!(q["code_challenge"], pkce.challenge);
        assert_eq!(q["code_challenge_method"], "S256");
        assert_eq!(q["state"], "st");
        assert_eq!(q["scope"], "mcp memory");
    }

    #[test]
    fn callback_parsing_checks_state() {
        assert_eq!(
            parse_callback("/callback?code=abc&state=s1", "s1").unwrap(),
            Some(Callback::Code("abc".into()))
        );
        assert!(parse_callback("/callback?code=abc&state=evil", "s1").is_err());
        assert!(parse_callback("/callback?code=abc", "s1").is_err());
        assert_eq!(parse_callback("/favicon.ico", "s1").unwrap(), None);
        assert!(matches!(
            parse_callback("/callback?error=access_denied&state=s1", "s1").unwrap(),
            Some(Callback::Denied(_))
        ));
    }

    #[tokio::test]
    async fn loopback_listener_receives_the_code() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let task = tokio::spawn(async move { await_callback(listener, "s1").await });
        let base = format!("http://127.0.0.1:{port}");
        let r = reqwest::get(format!("{base}/favicon.ico")).await.unwrap();
        assert_eq!(r.status(), 404);
        let r = reqwest::get(format!("{base}/callback?code=the-code&state=s1"))
            .await
            .unwrap();
        assert_eq!(r.status(), 200);
        assert_eq!(task.await.unwrap().unwrap(), "the-code");
    }

    // --- device flow, against a mock Lab ---------------------------------------------

    use axum::extract::{Form, State};
    use axum::http::StatusCode;
    use axum::routing::{get, post};
    use axum::{Json, Router};
    use serde_json::{Value, json};
    use std::collections::{HashMap, VecDeque};
    use std::sync::{Arc, Mutex};

    /// A mock Lab: what it answers to the token polls, and what it saw.
    #[derive(Default)]
    struct DeviceMock {
        with_device_endpoint: bool,
        expires_in: u64,
        polls: Mutex<VecDeque<(StatusCode, Value)>>,
        registered: Mutex<Option<Value>>,
        authorized: Mutex<Option<HashMap<String, String>>>,
        polled: Mutex<Vec<(tokio::time::Instant, HashMap<String, String>)>>,
    }

    fn pending() -> (StatusCode, Value) {
        (
            StatusCode::BAD_REQUEST,
            json!({"error": "authorization_pending", "error_description": "The user has not answered yet"}),
        )
    }

    fn oauth_err(code: &str) -> (StatusCode, Value) {
        (
            StatusCode::BAD_REQUEST,
            json!({"error": code, "error_description": format!("mock {code}")}),
        )
    }

    fn tokens() -> (StatusCode, Value) {
        (
            StatusCode::OK,
            json!({"access_token": "sxat_1", "token_type": "Bearer", "expires_in": 3600,
                   "refresh_token": "sxrt_1", "scope": "mcp memory"}),
        )
    }

    async fn spawn_device_mock(m: DeviceMock) -> (String, Arc<DeviceMock>) {
        let m = Arc::new(m);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let b = base.clone();
        let app = Router::new()
            .route(
                "/.well-known/oauth-authorization-server",
                get(move |State(m): State<Arc<DeviceMock>>| {
                    let b = b.clone();
                    async move {
                        let mut doc = json!({
                            "issuer": b,
                            "authorization_endpoint": format!("{b}/oauth/authorize"),
                            "token_endpoint": format!("{b}/oauth/token"),
                            "registration_endpoint": format!("{b}/oauth/register"),
                        });
                        if m.with_device_endpoint {
                            doc["device_authorization_endpoint"] =
                                json!(format!("{b}/oauth/device_authorization"));
                        }
                        Json(doc)
                    }
                }),
            )
            .route(
                "/oauth/register",
                post(|State(m): State<Arc<DeviceMock>>, Json(body): Json<Value>| async move {
                    *m.registered.lock().unwrap() = Some(body);
                    Json(json!({"client_id": "sxc_dev", "client_name": "memd", "redirect_uris": []}))
                }),
            )
            .route(
                "/oauth/device_authorization",
                post(|State(m): State<Arc<DeviceMock>>, Form(f): Form<HashMap<String, String>>| async move {
                    *m.authorized.lock().unwrap() = Some(f);
                    Json(json!({
                        "device_code": "sxdc_secret", "user_code": "BCDF-GHJK",
                        "verification_uri": "https://console.example/oauth/device",
                        "verification_uri_complete": "https://console.example/oauth/device?user_code=BCDF-GHJK",
                        "expires_in": m.expires_in, "interval": 5
                    }))
                }),
            )
            .route(
                "/oauth/token",
                post(|State(m): State<Arc<DeviceMock>>, Form(f): Form<HashMap<String, String>>| async move {
                    m.polled.lock().unwrap().push((tokio::time::Instant::now(), f));
                    let (status, body) = m.polls.lock().unwrap().pop_front().unwrap_or_else(pending);
                    (status, Json(body))
                }),
            )
            .with_state(m.clone());
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        (base, m)
    }

    fn mock(polls: Vec<(StatusCode, Value)>) -> DeviceMock {
        DeviceMock {
            with_device_endpoint: true,
            expires_in: 600,
            polls: Mutex::new(polls.into()),
            ..Default::default()
        }
    }

    /// One Lab second in the tests.
    const UNIT: Duration = Duration::from_millis(2);

    async fn run_device(base: &str) -> Result<Credentials> {
        let meta = discover(base).await.unwrap();
        device_login(base, meta, UNIT).await
    }

    #[tokio::test]
    async fn device_flow_polls_through_pending_and_slow_down() {
        let (base, m) =
            spawn_device_mock(mock(vec![pending(), oauth_err("slow_down"), tokens()])).await;
        let creds = run_device(&base).await.unwrap();

        assert_eq!(creds.lab_url, base);
        assert_eq!(creds.client_id.as_deref(), Some("sxc_dev"));
        assert_eq!(creds.token_endpoint, Some(format!("{base}/oauth/token")));
        assert_eq!(creds.access_token.as_ref().unwrap().expose(), "sxat_1");
        assert_eq!(creds.refresh_token.as_ref().unwrap().expose(), "sxrt_1");
        assert!(creds.expires_at.is_some());

        // A device-only client: the device grant, no redirect URI.
        let reg = m.registered.lock().unwrap().clone().unwrap();
        assert_eq!(reg["client_name"], "memd");
        assert_eq!(reg["grant_types"], json!([DEVICE_GRANT, "refresh_token"]));
        assert!(reg.get("redirect_uris").is_none());
        let auth = m.authorized.lock().unwrap().clone().unwrap();
        assert_eq!(auth["client_id"], "sxc_dev");
        assert_eq!(auth["scope"], "mcp memory");

        let polled = m.polled.lock().unwrap();
        assert_eq!(polled.len(), 3);
        for (_, f) in polled.iter() {
            assert_eq!(f["grant_type"], DEVICE_GRANT);
            assert_eq!(f["device_code"], "sxdc_secret");
            assert_eq!(f["client_id"], "sxc_dev");
        }
        // After slow_down the interval grows from 5 to 10 Lab seconds.
        assert!(polled[2].0 - polled[1].0 >= UNIT * 10);
    }

    #[tokio::test]
    async fn device_flow_stops_when_the_user_refuses() {
        let (base, m) = spawn_device_mock(mock(vec![pending(), oauth_err("access_denied")])).await;
        let err = run_device(&base).await.unwrap_err().to_string();
        assert!(err.contains("refused"), "{err}");
        assert_eq!(m.polled.lock().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn device_flow_stops_when_the_code_expires() {
        let (base, _) = spawn_device_mock(mock(vec![oauth_err("expired_token")])).await;
        let err = run_device(&base).await.unwrap_err().to_string();
        assert!(err.contains("expired"), "{err}");

        let (base, _) = spawn_device_mock(mock(vec![oauth_err("invalid_grant")])).await;
        let err = run_device(&base).await.unwrap_err().to_string();
        assert!(err.contains("no longer accepts"), "{err}");

        // The Lab keeps answering pending: memd gives up at expires_in.
        let (base, m) = spawn_device_mock(DeviceMock {
            expires_in: 12,
            ..mock(vec![])
        })
        .await;
        let err = run_device(&base).await.unwrap_err().to_string();
        assert!(err.contains("expired"), "{err}");
        // At most two polls fit in 12 Lab seconds at an interval of 5.
        assert!((1..=2).contains(&m.polled.lock().unwrap().len()));
    }

    #[tokio::test]
    async fn a_refused_refresh_keeps_the_oauth_error_code() {
        let (base, _) = spawn_device_mock(mock(vec![(
            StatusCode::BAD_REQUEST,
            json!({"error": "invalid_grant",
                   "error_description": "The connection's user, team or project is no longer active"}),
        )]))
        .await;
        let e = refresh(&format!("{base}/oauth/token"), Some("sxc_dev"), "sxrt_1")
            .await
            .unwrap_err();
        assert_eq!(oauth_error_code(&e), Some("invalid_grant"));
        assert_eq!(
            e.to_string(),
            "token refresh failed: The connection's user, team or project is no longer active"
        );
        assert_eq!(oauth_error_code(&anyhow::anyhow!("other")), None);
    }

    #[tokio::test]
    async fn an_older_lab_without_the_device_endpoint_gets_the_browser_flow() {
        let (base, _) = spawn_device_mock(DeviceMock::default()).await;
        let meta = discover(&base).await.unwrap();
        assert!(meta.device_authorization_endpoint.is_none());
        let ssh = BrowserEnv {
            ssh_tty: Some("/dev/pts/0".into()),
            ..Default::default()
        };
        for (forced, env) in [(Some(Flow::Device), BrowserEnv::default()), (None, ssh)] {
            let (flow, note) = resolve_flow(forced, &env, &meta);
            assert_eq!(flow, Flow::Browser);
            assert!(note.unwrap().contains("browser sign-in"));
        }
        assert!(device_login(&base, meta, UNIT).await.is_err());

        let (base, _) = spawn_device_mock(mock(vec![])).await;
        let meta = discover(&base).await.unwrap();
        assert!(meta.device_authorization_endpoint.is_some());
    }

    #[test]
    fn the_flow_follows_the_environment() {
        let meta = ServerMetadata {
            authorization_endpoint: "a".into(),
            token_endpoint: "t".into(),
            registration_endpoint: "r".into(),
            device_authorization_endpoint: Some("d".into()),
        };
        let s = |v: &str| Some(v.to_string());
        let desktop_linux = BrowserEnv {
            display: s(":0"),
            linux: true,
            ..Default::default()
        };
        let wayland = BrowserEnv {
            wayland_display: s("wayland-0"),
            linux: true,
            ..Default::default()
        };
        let headless_linux = BrowserEnv {
            linux: true,
            ..Default::default()
        };
        let mac = BrowserEnv::default();
        let ssh_mac = BrowserEnv {
            ssh_connection: s("10.0.0.1 5555 10.0.0.2 22"),
            ..Default::default()
        };
        let ssh_x11 = BrowserEnv {
            ssh_tty: s("/dev/pts/1"),
            display: s("localhost:10.0"),
            linux: true,
            ..Default::default()
        };
        let blank_ssh = BrowserEnv {
            ssh_connection: s(""),
            ..Default::default()
        };

        let pick = |forced, env: &BrowserEnv| resolve_flow(forced, env, &meta);
        assert_eq!(pick(None, &mac), (Flow::Browser, None));
        assert_eq!(pick(None, &desktop_linux), (Flow::Browser, None));
        assert_eq!(pick(None, &wayland), (Flow::Browser, None));
        assert_eq!(pick(None, &blank_ssh), (Flow::Browser, None));
        for env in [&headless_linux, &ssh_mac, &ssh_x11] {
            let (flow, note) = pick(None, env);
            assert_eq!(flow, Flow::Device);
            assert!(note.unwrap().contains("--browser"));
        }
        assert!(
            pick(None, &ssh_mac)
                .1
                .unwrap()
                .contains("this is an SSH session")
        );
        // Forced flows win, silently.
        assert_eq!(pick(Some(Flow::Browser), &ssh_mac), (Flow::Browser, None));
        assert_eq!(pick(Some(Flow::Device), &mac), (Flow::Device, None));
    }
}
