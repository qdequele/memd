//! OAuth 2.1 client for the Meilisearch Lab: discovery (RFC 8414), dynamic
//! client registration (RFC 7591), authorization code + PKCE S256 (RFC 7636)
//! over a loopback redirect (RFC 8252), and refresh-token rotation.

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

/// Turn a non-success OAuth response into a readable error.
async fn oauth_error(what: &str, resp: reqwest::Response) -> anyhow::Error {
    let status = resp.status();
    let body: Option<OAuthErrorBody> = resp.json().await.ok();
    let detail = body
        .and_then(|b| b.error_description.or(b.error))
        .unwrap_or_else(|| status.to_string());
    anyhow::anyhow!("{what} failed: {detail}")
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
    creds.api_key = None;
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

/// The full interactive flow: discover, register, authorize in the browser,
/// receive the code on a loopback port, exchange it. Returns credentials.
pub async fn login(lab_url: &str) -> Result<Credentials> {
    let lab_url = lab_url.trim_end_matches('/').to_string();
    let meta = discover(&lab_url).await?;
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
    println!("If it does not open, visit this URL on this machine:\n\n  {url}\n");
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
    let mut creds = Credentials {
        lab_url,
        client_id: Some(client_id),
        token_endpoint: Some(meta.token_endpoint),
        ..Default::default()
    };
    apply_tokens(&mut creds, tokens, crate::memory::model::now_secs());
    Ok(creds)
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
}
