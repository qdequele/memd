//! `LabClient`: typed access to the Meilisearch Lab Memory API.
//!
//! Authenticates with a Lab API key or an OAuth access token. An expired
//! access token is refreshed before the call; a 401 triggers one refresh and
//! one retry. Refreshes are serialized (in-process mutex + a lock file shared
//! with other memd processes) and re-read the credentials file first: the Lab
//! rotates refresh tokens and revokes the whole connection when a consumed one
//! is presented again.

use super::credentials::{AuthKind, Credentials};
use super::oauth;
use anyhow::{Context, Result};
use reqwest::{Method, StatusCode};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Mutex;

const TIMEOUT: Duration = Duration::from_secs(30);
/// Refresh this many seconds before the access token expires.
const EXPIRY_MARGIN: i64 = 60;
pub const RELOGIN_HINT: &str = "run `memd login` again";

/// An error answered by the Lab API (`{"error", "code"}`).
#[derive(Debug, Clone)]
pub struct LabError {
    pub status: u16,
    pub code: Option<String>,
    pub message: String,
}

impl std::fmt::Display for LabError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Meilisearch Lab: {}", self.message)?;
        if let Some(code) = &self.code {
            write!(f, " ({code})")?;
        }
        Ok(())
    }
}

impl std::error::Error for LabError {}

/// The HTTP status of a Lab API error, if `e` is one.
pub fn lab_status(e: &anyhow::Error) -> Option<u16> {
    e.downcast_ref::<LabError>().map(|l| l.status)
}

// --- wire types --------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LastFailure {
    #[serde(default)]
    pub at: Option<Value>,
    #[serde(default, rename = "type")]
    pub kind: Option<String>,
    #[serde(default)]
    pub code: Option<String>,
}

/// `GET /memory`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct MemorySettings {
    pub enabled: bool,
    pub can_enable: Option<bool>,
    pub instance_id: Option<Value>,
    pub instance_name: Option<String>,
    pub index_uid: Option<String>,
    pub allow_personal: Option<bool>,
    pub allow_team: Option<bool>,
    pub semantic: Option<bool>,
    pub semantic_error: Option<String>,
    pub last_failure: Option<LastFailure>,
}

/// A memory to save (`POST /memory/memories`, or one `upsert` of a batch).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct NewMemory {
    pub content: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(rename = "type", skip_serializing_if = "Option::is_none")]
    pub r#type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tags: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub visibility: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_client: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_path: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SaveResponse {
    pub id: String,
    #[serde(default)]
    pub visibility: Option<String>,
    #[serde(default)]
    pub created: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct BatchRequest {
    pub upsert: Vec<NewMemory>,
    pub delete_keys: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct BatchResponse {
    pub upserted: u64,
    pub unchanged: u64,
    pub deleted: u64,
}

/// `POST /memory/memories/search`.
#[derive(Debug, Clone, Default, Serialize)]
pub struct SearchRequest {
    pub q: String,
    #[serde(rename = "type", skip_serializing_if = "Option::is_none")]
    pub r#type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub visibility: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tags: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub since: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mine: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub limit: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub offset: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub crop_length: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub semantic_ratio: Option<f64>,
}

/// One memory as the Lab returns it. Unknown fields (`snippet`, `content`,
/// anything added later) are kept in `extra` and serialized back.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct MemoryRow {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, rename = "type", skip_serializing_if = "Option::is_none")]
    pub r#type: Option<String>,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub visibility: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_client: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content_hash: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_at: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<i64>,
    #[serde(default)]
    pub mine: bool,
    #[serde(flatten)]
    pub extra: serde_json::Map<String, Value>,
}

impl MemoryRow {
    /// `content`, else `snippet`, else empty.
    pub fn text(&self) -> &str {
        self.extra
            .get("content")
            .or_else(|| self.extra.get("snippet"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct SearchResponse {
    pub memories: Vec<MemoryRow>,
    pub total: u64,
    pub limit: u64,
    pub offset: u64,
    pub semantic: bool,
}

/// `GET /memory/memories` query.
#[derive(Debug, Clone, Default, Serialize)]
pub struct ListQuery {
    #[serde(rename = "type", skip_serializing_if = "Option::is_none")]
    pub r#type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub visibility: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mine: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub limit: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub offset: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub include_content: Option<bool>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ListResponse {
    pub memories: Vec<MemoryRow>,
    pub total: u64,
    pub limit: u64,
    pub offset: u64,
}

/// `PATCH /memory/memories/:id`.
#[derive(Debug, Clone, Default, Serialize)]
pub struct MemoryPatch {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(rename = "type", skip_serializing_if = "Option::is_none")]
    pub r#type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tags: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub visibility: Option<String>,
}

/// `GET /memory/stats`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Stats {
    pub total: u64,
    pub by: Value,
}

// --- client ------------------------------------------------------------------

#[derive(Debug)]
struct AuthState {
    creds: Option<Credentials>,
}

/// A Lab Memory API client. Cheap to clone (shares the token state).
#[derive(Clone)]
pub struct LabClient {
    http: reqwest::Client,
    base_url: String,
    auth: Arc<Mutex<AuthState>>,
    /// Where refreshed tokens are persisted (None: memory only, tests).
    creds_path: Option<PathBuf>,
}

impl std::fmt::Debug for LabClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LabClient")
            .field("base_url", &self.base_url)
            .finish_non_exhaustive()
    }
}

impl LabClient {
    /// A client for `base_url`. With `creds` None, every call fails with a
    /// "run `memd login`" error (the daemon still serves MCP).
    pub fn new(base_url: &str, creds: Option<Credentials>, creds_path: Option<PathBuf>) -> Self {
        Self {
            http: reqwest::Client::builder()
                .timeout(TIMEOUT)
                .build()
                .unwrap_or_default(),
            base_url: base_url.trim_end_matches('/').to_string(),
            auth: Arc::new(Mutex::new(AuthState { creds })),
            creds_path,
        }
    }

    /// The client for this machine's login: credentials from
    /// `lab-credentials.json` (their URL wins over the config's).
    pub fn from_config(cfg: &crate::config::Config) -> Result<Self> {
        let path = crate::paths::lab_credentials_file()?;
        let creds = Credentials::load_from(&path)?;
        let url = creds
            .as_ref()
            .map(|c| c.lab_url.clone())
            .filter(|u| !u.is_empty())
            .unwrap_or_else(|| cfg.lab.url.clone());
        Ok(Self::new(&url, creds, Some(path)))
    }

    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    /// How this client authenticates.
    pub async fn auth_kind(&self) -> AuthKind {
        self.auth
            .lock()
            .await
            .creds
            .as_ref()
            .map(|c| c.kind())
            .unwrap_or(AuthKind::None)
    }

    /// The bearer to send, refreshing an expired access token first.
    async fn bearer(&self) -> Result<String> {
        let mut st = self.auth.lock().await;
        let Some(creds) = st.creds.as_ref() else {
            anyhow::bail!("not signed in to Meilisearch Lab — run `memd login`");
        };
        if let Some(key) = &creds.api_key {
            return Ok(key.expose().to_string());
        }
        let now = crate::memory::model::now_secs();
        if let Some(t) = creds.fresh_access_token(now, EXPIRY_MARGIN) {
            return Ok(t.to_string());
        }
        self.refresh_locked(&mut st, None).await
    }

    /// Refresh the tokens (lock held). `stale` is the access token a request
    /// was refused with: if the stored token already differs, another task
    /// or process refreshed it, and that one is used instead.
    async fn refresh_locked(&self, st: &mut AuthState, stale: Option<&str>) -> Result<String> {
        let _file_lock = match &self.creds_path {
            Some(p) => Some(RefreshLock::acquire(p).await),
            None => None,
        };
        // Another memd process may have rotated the tokens meanwhile.
        if let Some(path) = &self.creds_path
            && let Ok(Some(disk)) = Credentials::load_from(path)
        {
            st.creds = Some(disk);
        }
        let now = crate::memory::model::now_secs();
        let creds = st.creds.as_mut().ok_or_else(|| {
            anyhow::anyhow!("not signed in to Meilisearch Lab — run `memd login`")
        })?;
        if let Some(key) = &creds.api_key {
            return Ok(key.expose().to_string());
        }
        if let Some(t) = creds.fresh_access_token(now, EXPIRY_MARGIN)
            && Some(t) != stale
        {
            return Ok(t.to_string());
        }
        let refresh = creds.refresh_token.clone().ok_or_else(|| {
            anyhow::anyhow!("your Meilisearch Lab login has expired — {RELOGIN_HINT}")
        })?;
        let endpoint = match &creds.token_endpoint {
            Some(e) => e.clone(),
            None => oauth::discover(&creds.lab_url).await?.token_endpoint,
        };
        let tokens = oauth::refresh(&endpoint, creds.client_id.as_deref(), refresh.expose())
            .await
            .map_err(|e| {
                anyhow::anyhow!(
                    "your Meilisearch Lab login could not be refreshed ({e:#}) — {RELOGIN_HINT}"
                )
            })?;
        oauth::apply_tokens(creds, tokens, now);
        creds.token_endpoint = Some(endpoint);
        if let Some(path) = &self.creds_path {
            creds.save_to(path)?;
        }
        tracing::info!("refreshed the Meilisearch Lab access token");
        Ok(creds
            .access_token
            .as_ref()
            .map(|t| t.expose().to_string())
            .unwrap_or_default())
    }

    /// Send one request; on 401 with OAuth credentials, refresh once and retry.
    async fn send(
        &self,
        method: Method,
        path: &str,
        query: Option<&(dyn erased::Query + Sync)>,
        body: Option<&Value>,
    ) -> Result<(StatusCode, String)> {
        let url = format!("{}{path}", self.base_url);
        let mut token = self.bearer().await?;
        for attempt in 0..2 {
            let mut req = self
                .http
                .request(method.clone(), &url)
                .bearer_auth(&token)
                .header("Accept", "application/json");
            if let Some(q) = query {
                req = q.apply(req);
            }
            if let Some(b) = body {
                req = req.json(b);
            }
            let resp = req
                .send()
                .await
                .with_context(|| format!("could not reach Meilisearch Lab at {}", self.base_url))?;
            let status = resp.status();
            let text = resp.text().await.unwrap_or_default();
            if status == StatusCode::UNAUTHORIZED && attempt == 0 {
                let mut st = self.auth.lock().await;
                if st.creds.as_ref().map(|c| c.kind()) == Some(AuthKind::OAuth) {
                    token = self.refresh_locked(&mut st, Some(&token)).await?;
                    continue;
                }
            }
            return Ok((status, text));
        }
        unreachable!("the loop returns on its second attempt")
    }

    async fn call<T: DeserializeOwned>(
        &self,
        method: Method,
        path: &str,
        query: Option<&(dyn erased::Query + Sync)>,
        body: Option<&Value>,
    ) -> Result<T> {
        let (status, text) = self.send(method, path, query, body).await?;
        if !status.is_success() {
            return Err(api_error(status, &text, self.auth_hint().await).into());
        }
        let raw = if text.trim().is_empty() {
            "null"
        } else {
            &text
        };
        serde_json::from_str(raw).with_context(|| format!("unexpected Lab response for {path}"))
    }

    async fn auth_hint(&self) -> AuthKind {
        self.auth_kind().await
    }

    pub async fn settings(&self) -> Result<MemorySettings> {
        self.call(Method::GET, "/memory", None, None).await
    }

    pub async fn save(&self, memory: &NewMemory) -> Result<SaveResponse> {
        let body = serde_json::to_value(memory)?;
        self.call(Method::POST, "/memory/memories", None, Some(&body))
            .await
    }

    pub async fn batch(&self, batch: &BatchRequest) -> Result<BatchResponse> {
        let body = serde_json::to_value(batch)?;
        self.call(Method::POST, "/memory/memories/batch", None, Some(&body))
            .await
    }

    pub async fn search(&self, req: &SearchRequest) -> Result<SearchResponse> {
        let body = serde_json::to_value(req)?;
        self.call(Method::POST, "/memory/memories/search", None, Some(&body))
            .await
    }

    pub async fn list(&self, q: &ListQuery) -> Result<ListResponse> {
        self.call(Method::GET, "/memory/memories", Some(q), None)
            .await
    }

    /// One memory with its content; `None` when it does not exist.
    pub async fn get(&self, id: &str) -> Result<Option<MemoryRow>> {
        let path = format!("/memory/memories/{}", encode_segment(id));
        none_on_404(self.call(Method::GET, &path, None, None).await)
    }

    /// Change a memory; `None` when it does not exist.
    pub async fn update(&self, id: &str, patch: &MemoryPatch) -> Result<Option<MemoryRow>> {
        let path = format!("/memory/memories/{}", encode_segment(id));
        let body = serde_json::to_value(patch)?;
        none_on_404(self.call(Method::PATCH, &path, None, Some(&body)).await)
    }

    /// Forget a memory; `false` when it did not exist.
    pub async fn delete(&self, id: &str) -> Result<bool> {
        let path = format!("/memory/memories/{}", encode_segment(id));
        let r: Result<Value> = self.call(Method::DELETE, &path, None, None).await;
        Ok(none_on_404(r)?.is_some())
    }

    pub async fn stats(&self) -> Result<Stats> {
        self.call(Method::GET, "/memory/stats", None, None).await
    }
}

fn none_on_404<T>(r: Result<T>) -> Result<Option<T>> {
    match r {
        Ok(v) => Ok(Some(v)),
        Err(e) if lab_status(&e) == Some(404) => Ok(None),
        Err(e) => Err(e),
    }
}

/// Percent-encode one path segment (ids are UUIDs, but never trust input).
fn encode_segment(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}

#[derive(Deserialize)]
struct ErrorBody {
    #[serde(default)]
    error: Option<Value>,
    #[serde(default)]
    code: Option<String>,
    #[serde(default)]
    error_description: Option<String>,
}

/// Build a [`LabError`] from a failed response.
fn api_error(status: StatusCode, body: &str, auth: AuthKind) -> LabError {
    let parsed: Option<ErrorBody> = serde_json::from_str(body).ok();
    let (msg, code) = match parsed {
        Some(b) => {
            let msg = b.error_description.or_else(|| match b.error {
                Some(Value::String(s)) => Some(s),
                Some(Value::Object(o)) => {
                    o.get("message").and_then(|m| m.as_str()).map(String::from)
                }
                _ => None,
            });
            (msg, b.code)
        }
        None => (None, None),
    };
    let mut message = msg.unwrap_or_else(|| {
        status
            .canonical_reason()
            .unwrap_or("request failed")
            .to_string()
    });
    match status.as_u16() {
        401 => {
            message = match auth {
                AuthKind::ApiKey => format!(
                    "the API key was rejected ({message}) — run `memd login --api-key <key>` with a valid key"
                ),
                _ => format!("the login was rejected ({message}) — {RELOGIN_HINT}"),
            }
        }
        502 => message = format!("the team's Meilisearch instance failed: {message}"),
        _ => {}
    }
    LabError {
        status: status.as_u16(),
        code,
        message,
    }
}

/// Object-safe "apply this as a query string" for `call`.
mod erased {
    pub trait Query {
        fn apply(&self, req: reqwest::RequestBuilder) -> reqwest::RequestBuilder;
    }
    impl<T: serde::Serialize> Query for T {
        fn apply(&self, req: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
            req.query(self)
        }
    }
}

/// A lock file next to the credentials, held while refreshing so two memd
/// processes never present the same refresh token. Stale after 60 s.
struct RefreshLock {
    path: Option<PathBuf>,
}

impl RefreshLock {
    async fn acquire(creds_path: &Path) -> RefreshLock {
        let path = creds_path.with_extension("lock");
        for _ in 0..100 {
            match std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&path)
            {
                Ok(_) => return RefreshLock { path: Some(path) },
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                    let stale = std::fs::metadata(&path)
                        .and_then(|m| m.modified())
                        .map(|t| t.elapsed().map(|d| d.as_secs() > 60).unwrap_or(true))
                        .unwrap_or(true);
                    if stale {
                        let _ = std::fs::remove_file(&path);
                        continue;
                    }
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
                // Unwritable directory: proceed unlocked rather than fail.
                Err(_) => return RefreshLock { path: None },
            }
        }
        RefreshLock { path: None }
    }
}

impl Drop for RefreshLock {
    fn drop(&mut self) {
        if let Some(p) = &self.path {
            let _ = std::fs::remove_file(p);
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::lab::credentials::Secret;
    use axum::extract::{Path as AxPath, Query, State};
    use axum::http::HeaderMap;
    use axum::routing::{get, post};
    use axum::{Json, Router};
    use serde_json::json;
    use std::collections::HashMap;
    use std::sync::Mutex as StdMutex;

    /// What the mock Lab saw, and which access token it accepts.
    #[derive(Default)]
    pub struct Mock {
        pub valid_token: StdMutex<String>,
        pub requests: StdMutex<Vec<(String, Value)>>,
        pub refreshes: StdMutex<u32>,
    }

    pub type Shared = Arc<Mock>;

    fn authorized(m: &Mock, h: &HeaderMap) -> bool {
        let want = format!("Bearer {}", m.valid_token.lock().unwrap());
        h.get("authorization").and_then(|v| v.to_str().ok()) == Some(want.as_str())
    }

    fn unauthorized() -> (StatusCode, Json<Value>) {
        (
            StatusCode::UNAUTHORIZED,
            Json(json!({"error": "Invalid token", "code": "unauthorized"})),
        )
    }

    fn record(m: &Mock, what: &str, v: Value) {
        m.requests.lock().unwrap().push((what.to_string(), v));
    }

    /// A mock of the Lab: memory endpoints + token refresh.
    pub fn mock_router(m: Shared) -> Router {
        Router::new()
            .route(
                "/memory",
                get(|State(m): State<Shared>, h: HeaderMap| async move {
                    if !authorized(&m, &h) {
                        return unauthorized();
                    }
                    (StatusCode::OK, Json(json!({
                        "enabled": true, "instance_id": 7, "instance_name": "prod",
                        "index_uid": "memories", "allow_personal": true, "allow_team": true,
                        "semantic": true, "semantic_error": null, "last_failure": null
                    })))
                }),
            )
            .route(
                "/memory/memories",
                post(|State(m): State<Shared>, h: HeaderMap, Json(b): Json<Value>| async move {
                    if !authorized(&m, &h) {
                        return unauthorized();
                    }
                    if b.get("content").and_then(|c| c.as_str()).unwrap_or("").is_empty() {
                        return (StatusCode::BAD_REQUEST, Json(json!({"error": "content is required", "code": "validation_error"})));
                    }
                    let vis = b.get("visibility").cloned().unwrap_or(json!("team"));
                    record(&m, "save", b);
                    (StatusCode::CREATED, Json(json!({"id": "m1", "visibility": vis, "created": true})))
                })
                .get(|State(m): State<Shared>, h: HeaderMap, Query(q): Query<HashMap<String, String>>| async move {
                    if !authorized(&m, &h) {
                        return unauthorized();
                    }
                    record(&m, "list", json!(q));
                    (StatusCode::OK, Json(json!({
                        "memories": [{"id": "m1", "title": "T", "type": "fact", "tags": [], "scope": "github.com/org/repo",
                                      "visibility": "team", "source": "mcp", "mine": true, "created_at": 1, "updated_at": 2}],
                        "total": 1, "limit": 20, "offset": 0
                    })))
                }),
            )
            .route(
                "/memory/memories/search",
                post(|State(m): State<Shared>, h: HeaderMap, Json(b): Json<Value>| async move {
                    if !authorized(&m, &h) {
                        return unauthorized();
                    }
                    record(&m, "search", b);
                    (StatusCode::OK, Json(json!({
                        "memories": [{"id": "m1", "title": "T", "type": "decision", "tags": ["a"], "scope": "global",
                                      "visibility": "personal", "source": "cli", "mine": true, "snippet": "the **snippet**"}],
                        "total": 3, "limit": 10, "offset": 0, "semantic": true
                    })))
                }),
            )
            .route(
                "/memory/memories/batch",
                post(|State(m): State<Shared>, h: HeaderMap, Json(b): Json<Value>| async move {
                    if !authorized(&m, &h) {
                        return unauthorized();
                    }
                    let up = b["upsert"].as_array().map(|a| a.len()).unwrap_or(0);
                    let del = b["delete_keys"].as_array().map(|a| a.len()).unwrap_or(0);
                    record(&m, "batch", b);
                    (StatusCode::OK, Json(json!({"upserted": up, "unchanged": 0, "deleted": del})))
                }),
            )
            .route(
                "/memory/memories/:id",
                get(|State(m): State<Shared>, h: HeaderMap, AxPath(id): AxPath<String>| async move {
                    if !authorized(&m, &h) {
                        return unauthorized();
                    }
                    if id != "m1" {
                        return (StatusCode::NOT_FOUND, Json(json!({"error": "Memory not found", "code": "not_found"})));
                    }
                    (StatusCode::OK, Json(json!({"id": "m1", "content": "full text", "visibility": "team", "mine": false})))
                })
                .patch(|State(m): State<Shared>, h: HeaderMap, AxPath(id): AxPath<String>, Json(b): Json<Value>| async move {
                    if !authorized(&m, &h) {
                        return unauthorized();
                    }
                    record(&m, "patch", b.clone());
                    if id != "m1" {
                        return (StatusCode::NOT_FOUND, Json(json!({"error": "Memory not found", "code": "not_found"})));
                    }
                    (StatusCode::OK, Json(json!({"id": "m1", "title": b.get("title"), "visibility": "team", "mine": true})))
                })
                .delete(|State(m): State<Shared>, h: HeaderMap, AxPath(id): AxPath<String>| async move {
                    if !authorized(&m, &h) {
                        return unauthorized().boxed_resp();
                    }
                    if id != "m1" {
                        return (StatusCode::NOT_FOUND, Json(json!({"error": "Memory not found", "code": "not_found"}))).boxed_resp();
                    }
                    (StatusCode::NO_CONTENT, Json(Value::Null)).boxed_resp()
                }),
            )
            .route(
                "/memory/stats",
                get(|State(m): State<Shared>, h: HeaderMap| async move {
                    if !authorized(&m, &h) {
                        return unauthorized();
                    }
                    (StatusCode::OK, Json(json!({"total": 4, "by": {"type": {"fact": 4}}})))
                }),
            )
            .route(
                "/oauth/token",
                post(|State(m): State<Shared>, body: String| async move {
                    let form: HashMap<String, String> = reqwest::Url::parse(&format!("http://x/?{body}"))
                        .unwrap()
                        .query_pairs()
                        .into_owned()
                        .collect();
                    if form.get("grant_type").map(String::as_str) != Some("refresh_token")
                        || form.get("refresh_token").map(String::as_str) != Some("sxrt_old")
                    {
                        return (StatusCode::BAD_REQUEST, Json(json!({"error": "invalid_grant", "error_description": "Refresh token has been revoked"})));
                    }
                    *m.refreshes.lock().unwrap() += 1;
                    *m.valid_token.lock().unwrap() = "sxat_new".into();
                    (StatusCode::OK, Json(json!({"access_token": "sxat_new", "token_type": "Bearer", "expires_in": 3600, "refresh_token": "sxrt_new", "scope": "mcp memory"})))
                }),
            )
            .with_state(m)
    }

    trait IntoParts {
        fn boxed_resp(self) -> axum::response::Response;
    }
    impl<T: axum::response::IntoResponse> IntoParts for T {
        fn boxed_resp(self) -> axum::response::Response {
            self.into_response()
        }
    }

    /// Serve the mock on 127.0.0.1:0; returns its base URL and state.
    pub async fn spawn_mock(valid_token: &str) -> (String, Shared) {
        let m: Shared = Arc::new(Mock::default());
        *m.valid_token.lock().unwrap() = valid_token.to_string();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = mock_router(m.clone());
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        (format!("http://{addr}"), m)
    }

    pub fn api_key_client(base: &str, key: &str) -> LabClient {
        LabClient::new(
            base,
            Some(Credentials {
                lab_url: base.into(),
                api_key: Some(Secret::new(key)),
                ..Default::default()
            }),
            None,
        )
    }

    fn oauth_creds(base: &str, expires_at: i64) -> Credentials {
        Credentials {
            lab_url: base.into(),
            client_id: Some("sxc_test".into()),
            token_endpoint: Some(format!("{base}/oauth/token")),
            access_token: Some(Secret::new("sxat_old")),
            refresh_token: Some(Secret::new("sxrt_old")),
            expires_at: Some(expires_at),
            api_key: None,
        }
    }

    #[tokio::test]
    async fn covers_the_memory_endpoints() {
        let (base, mock) = spawn_mock("sk_live_test").await;
        let c = api_key_client(&base, "sk_live_test");

        let s = c.settings().await.unwrap();
        assert!(s.enabled);
        assert_eq!(s.allow_team, Some(true));

        let saved = c
            .save(&NewMemory {
                content: "hello".into(),
                visibility: Some("personal".into()),
                source: Some("cli".into()),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(saved.id, "m1");
        assert_eq!(saved.visibility.as_deref(), Some("personal"));
        assert!(saved.created);

        let r = c
            .search(&SearchRequest {
                q: "snippet".into(),
                limit: Some(5),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(r.total, 3);
        assert_eq!(r.memories[0].text(), "the **snippet**");
        assert!(r.memories[0].mine);

        let l = c
            .list(&ListQuery {
                scope: Some("github.com/org/repo".into()),
                limit: Some(20),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(l.memories.len(), 1);

        assert_eq!(c.get("m1").await.unwrap().unwrap().text(), "full text");
        assert!(c.get("nope").await.unwrap().is_none());
        let patched = c
            .update(
                "m1",
                &MemoryPatch {
                    title: Some("New".into()),
                    ..Default::default()
                },
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(patched.title.as_deref(), Some("New"));
        assert!(
            c.update("nope", &MemoryPatch::default())
                .await
                .unwrap()
                .is_none()
        );
        assert!(c.delete("m1").await.unwrap());
        assert!(!c.delete("nope").await.unwrap());

        let b = c
            .batch(&BatchRequest {
                upsert: vec![NewMemory {
                    content: "x".into(),
                    key: Some("/a".into()),
                    ..Default::default()
                }],
                delete_keys: vec!["/b".into()],
            })
            .await
            .unwrap();
        assert_eq!((b.upserted, b.deleted), (1, 1));
        assert_eq!(c.stats().await.unwrap().total, 4);

        let reqs = mock.requests.lock().unwrap();
        let list_q = &reqs.iter().find(|(k, _)| k == "list").unwrap().1;
        assert_eq!(list_q["scope"], "github.com/org/repo");
        assert_eq!(list_q["limit"], "20");
        let search = &reqs.iter().find(|(k, _)| k == "search").unwrap().1;
        assert_eq!(search, &json!({"q": "snippet", "limit": 5}));
    }

    #[tokio::test]
    async fn errors_carry_the_api_message_and_code() {
        let (base, _) = spawn_mock("sk_live_test").await;
        let c = api_key_client(&base, "sk_live_test");
        let e = c.save(&NewMemory::default()).await.unwrap_err();
        assert_eq!(lab_status(&e), Some(400));
        assert_eq!(
            e.to_string(),
            "Meilisearch Lab: content is required (validation_error)"
        );

        let bad = api_key_client(&base, "sk_live_wrong");
        let e = bad.settings().await.unwrap_err().to_string();
        assert!(e.contains("API key was rejected"), "{e}");

        let none = LabClient::new(&base, None, None);
        let e = none.settings().await.unwrap_err().to_string();
        assert!(e.contains("memd login"), "{e}");
    }

    #[tokio::test]
    async fn a_401_refreshes_once_and_persists_the_new_tokens() {
        let (base, mock) = spawn_mock("sxat_current_on_server").await;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("lab-credentials.json");
        // Not expired locally, but the server no longer accepts it.
        let far = crate::memory::model::now_secs() + 3000;
        oauth_creds(&base, far).save_to(&path).unwrap();
        let c = LabClient::new(&base, Some(oauth_creds(&base, far)), Some(path.clone()));
        assert!(c.settings().await.unwrap().enabled);
        assert_eq!(*mock.refreshes.lock().unwrap(), 1);
        let saved = Credentials::load_from(&path).unwrap().unwrap();
        assert_eq!(saved.access_token.unwrap().expose(), "sxat_new");
        assert_eq!(saved.refresh_token.unwrap().expose(), "sxrt_new");
        assert!(saved.expires_at.unwrap() > far - 3000);
        // The next call uses the new token without refreshing again.
        assert!(c.stats().await.is_ok());
        assert_eq!(*mock.refreshes.lock().unwrap(), 1);
        assert!(!path.with_extension("lock").exists());
    }

    #[tokio::test]
    async fn an_expired_token_is_refreshed_before_the_call() {
        let (base, mock) = spawn_mock("sxat_new").await;
        let c = LabClient::new(&base, Some(oauth_creds(&base, 0)), None);
        assert!(c.settings().await.is_ok());
        assert_eq!(*mock.refreshes.lock().unwrap(), 1);
    }

    #[tokio::test]
    async fn a_failed_refresh_says_to_log_in_again() {
        let (base, _) = spawn_mock("sxat_other").await;
        let mut creds = oauth_creds(&base, 0);
        creds.refresh_token = Some(Secret::new("sxrt_revoked"));
        let c = LabClient::new(&base, Some(creds), None);
        let e = c.settings().await.unwrap_err().to_string();
        assert!(e.contains("memd login"), "{e}");
    }
}
