//! CLI commands in Lab mode: login/logout, add, search, forget, the session
//! hooks (`context`, `capture`), status and doctor, against the Lab API.

use super::client::{
    LabClient, ListQuery, MemoryRow, MemorySettings, NO_MEILISEARCH_HINT, NewMemory, SearchRequest,
};
use super::credentials::{AuthKind, Credentials, LabProject};
use super::scope::portable_scope;
use super::{crawl, oauth};
use crate::cli::{daemon_healthy, format_ts, parse_since, truncate};
use crate::config::Config;
use crate::memory::MemoryType;
use crate::paths;
use anyhow::{Context, Result, bail};
use std::path::PathBuf;

// --- login / logout ------------------------------------------------------------

/// `memd login [--url] [--device | --browser]`: the OAuth sign-in, in the
/// browser or with a code typed on any device (picked from the environment
/// unless forced). memd acts as the person who signed in, so personal
/// memories work; there is no API-key login. The connection acts in the one
/// Lab project picked on the consent page; signing in again (to switch
/// project) replaces the previous connection, whose tokens are revoked.
pub async fn login(url: Option<String>, flow: Option<oauth::Flow>) -> Result<()> {
    let mut cfg = Config::load_or_init()?;
    let url = url
        .unwrap_or_else(|| cfg.lab.url.clone())
        .trim()
        .trim_end_matches('/')
        .to_string();
    if !(url.starts_with("https://") || url.starts_with("http://")) {
        bail!("--url must be an http(s) URL, got `{url}`");
    }
    // Nothing is saved until the tokens are in hand; Ctrl-C before that
    // leaves everything as it was. Once tokio handles SIGINT it does so for
    // the rest of the process, so the saves below are not cut halfway.
    let env = oauth::BrowserEnv::from_process();
    let creds = tokio::select! {
        r = oauth::login(&url, flow, &env) => r?,
        _ = tokio::signal::ctrl_c() => bail!("sign-in cancelled; nothing was saved"),
    };

    let mut creds = creds;
    let client = LabClient::new(&url, Some(creds.clone()), None);
    let settings = client.settings().await;
    creds.project = settings.as_ref().ok().and_then(|s| s.project.clone());

    let path = paths::lab_credentials_file()?;
    // The previous connection (another project, or the same one again) ends.
    if let Ok(Some(previous)) = Credentials::load_from(&path) {
        revoke(&previous).await;
    }
    creds.save_to(&path)?;
    crawl::reset_state();
    cfg.lab.enabled = true;
    cfg.lab.url = url.clone();
    cfg.save()?;
    println!("✓ signed in to Meilisearch Lab ({url})");
    match &creds.project {
        Some(p) => println!(
            "✓ Lab mode on: memories are stored in the Memory of the Lab project {}, shared with the team members who use it",
            p.label()
        ),
        None => println!(
            "✓ Lab mode on: memories are stored in the Memory of the Lab project you picked"
        ),
    }
    if cfg.lab.crawl {
        println!(
            "✓ crawler on: the files it indexes are pushed as personal memories (`[lab] crawl = false` keeps them on this machine)"
        );
    } else {
        println!("  crawler off in Lab mode (`[lab] crawl = false`)");
    }
    match settings {
        Ok(s) => print_settings(&s),
        Err(e) => println!("⚠ could not read the Memory settings: {e:#}"),
    }
    crate::cli::restart_if_running(&cfg).await?;
    Ok(())
}

/// `memd logout`: back to local mode.
pub async fn logout() -> Result<()> {
    let mut cfg = Config::load_or_init()?;
    let path = paths::lab_credentials_file()?;
    if let Ok(Some(creds)) = Credentials::load_from(&path) {
        revoke(&creds).await;
    }
    let removed = Credentials::remove(&path)?;
    crawl::reset_state();
    let was_on = cfg.lab.enabled;
    cfg.lab.enabled = false;
    cfg.save()?;
    if removed || was_on {
        println!("✓ signed out of Meilisearch Lab; memd is back in local mode");
    } else {
        println!("memd was not signed in to Meilisearch Lab (local mode).");
    }
    if was_on {
        crate::cli::restart_if_running(&cfg).await?;
    }
    Ok(())
}

/// Best-effort RFC 7009 revocation of the OAuth tokens.
async fn revoke(creds: &Credentials) {
    if creds.kind() != AuthKind::OAuth {
        return;
    }
    let endpoint = format!("{}/oauth/revoke", creds.lab_url.trim_end_matches('/'));
    let http = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(10))
        .build()
        .unwrap_or_default();
    for token in [&creds.refresh_token, &creds.access_token]
        .into_iter()
        .flatten()
    {
        let _ = http
            .post(&endpoint)
            .form(&[("token", token.expose())])
            .send()
            .await;
    }
}

fn print_settings(s: &MemorySettings) {
    for line in settings_lines(s) {
        println!("{line}");
    }
}

/// What `print_settings` prints: the Memory of the connection's project.
pub fn settings_lines(s: &MemorySettings) -> Vec<String> {
    let mut out = Vec::new();
    if !s.enabled {
        if s.can_enable.unwrap_or(false) {
            out.push(
                "• Memory is not on yet in this project; it turns on with its defaults at the first save."
                    .to_string(),
            );
        } else {
            out.push(format!(
                "⚠ Memory is off and cannot turn on: this project has no usable Meilisearch ({NO_MEILISEARCH_HINT})."
            ));
        }
        return out;
    }
    let mut kinds = Vec::new();
    if s.allow_personal.unwrap_or(false) {
        kinds.push("personal");
    }
    if s.allow_team.unwrap_or(false) {
        kinds.push("team");
    }
    out.push(format!(
        "✓ Memory is on (index {}); accepts {} memories{}",
        s.index_uid.as_deref().unwrap_or("?"),
        if kinds.is_empty() {
            "no".to_string()
        } else {
            kinds.join(" and ")
        },
        if s.semantic.unwrap_or(false) {
            ", semantic search on"
        } else {
            ""
        }
    ));
    if let Some(e) = &s.semantic_error {
        out.push(format!("  semantic search unavailable: {e}"));
    }
    if let Some(f) = &s.last_failure {
        out.push(format!(
            "  last failure: {} {}",
            f.kind.as_deref().unwrap_or(""),
            f.code.as_deref().unwrap_or("")
        ));
    }
    out
}

/// The `Project:` line of `status` and `doctor`: the live answer, else the
/// project remembered at sign-in.
pub fn project_line(live: Option<&LabProject>, remembered: Option<&LabProject>) -> String {
    const SWITCH: &str = "one memd works in one project; `memd login` again to pick another";
    match (live, remembered) {
        (Some(p), _) => format!("{} — {SWITCH}", p.label()),
        (None, Some(p)) => format!(
            "{} (as named at sign-in; the Lab did not confirm it)",
            p.label()
        ),
        (None, None) => "unknown — run `memd login` and pick a project".to_string(),
    }
}

/// `memd setup` in Lab mode: a working login is required.
pub async fn require_login(cfg: &Config) -> Result<()> {
    let client = LabClient::from_config(cfg)?;
    if client.auth_kind().await == AuthKind::None {
        bail!("Lab mode is on but memd is not signed in: run `memd login` first");
    }
    let s = client
        .settings()
        .await
        .with_context(|| "the Meilisearch Lab login does not work; run `memd login`")?;
    println!("✓ signed in to Meilisearch Lab ({})", client.base_url());
    if let Some(p) = &s.project {
        println!("✓ Lab project: {}", p.label());
    }
    print_settings(&s);
    Ok(())
}

fn client(cfg: &Config) -> Result<LabClient> {
    LabClient::from_config(cfg)
}

fn parse_type(ty: Option<&str>) -> Result<Option<String>> {
    match ty {
        None => Ok(None),
        Some(s) => match MemoryType::parse(s) {
            Some(MemoryType::Entity) | None => bail!("unknown type: {s}"),
            Some(t) => Ok(Some(t.as_str().to_string())),
        },
    }
}

fn parse_visibility(v: Option<String>) -> Result<Option<String>> {
    match v.as_deref() {
        None => Ok(None),
        Some("personal") | Some("team") => Ok(v),
        Some(other) => bail!("--visibility must be personal or team, not `{other}`"),
    }
}

// --- add / search / forget ------------------------------------------------------

#[allow(clippy::too_many_arguments)]
pub async fn add(
    cfg: &Config,
    text: Option<String>,
    file: Option<String>,
    note: Option<String>,
    ty: Option<String>,
    tags: Option<String>,
    scope: Option<String>,
    title: Option<String>,
    visibility: Option<String>,
) -> Result<()> {
    let client = client(cfg)?;
    let mut r#type = parse_type(ty.as_deref())?;
    let tags: Vec<String> = tags
        .map(|t| {
            t.split(',')
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default();
    let scope = portable_scope(scope.as_deref());
    let (content, title, source_path) = if let Some(path) = file {
        let abs = crate::config::expand_tilde(&path)
            .to_string_lossy()
            .to_string();
        let note = note.unwrap_or_else(|| format!("Important file: {abs}"));
        r#type = r#type.or_else(|| Some("file_annotation".to_string()));
        (
            format!("{note}\n\nPath: {abs}"),
            title.or_else(|| Some(format!("Annotation: {abs}"))),
            Some(abs),
        )
    } else {
        let content =
            text.ok_or_else(|| anyhow::anyhow!("provide memory text or --file <path>"))?;
        (content, title, None)
    };
    let memory = NewMemory {
        content,
        title,
        r#type,
        tags: (!tags.is_empty()).then_some(tags),
        visibility: scope.visibility(parse_visibility(visibility)?),
        scope: Some(scope.scope),
        key: None,
        source: Some("cli".to_string()),
        source_client: Some("memd-cli".to_string()),
        source_path,
    };
    let saved = client.save(&memory).await?;
    let vis = saved.visibility.as_deref().unwrap_or("?");
    if saved.created {
        println!("Saved memory {} ({vis})", saved.id);
    } else {
        println!("Already saved as memory {} ({vis})", saved.id);
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub async fn search(
    cfg: &Config,
    query: String,
    ty: Option<String>,
    since: Option<String>,
    semantic_ratio: Option<f32>,
    limit: usize,
    entity: Option<String>,
    status: Option<String>,
    kind_of: Option<String>,
) -> Result<()> {
    if entity.is_some() || status.is_some() || kind_of.is_some() {
        bail!("--entity, --status and --kind-of are not available in Lab mode");
    }
    let client = client(cfg)?;
    let req = SearchRequest {
        q: query,
        r#type: parse_type(ty.as_deref())?,
        since: since.as_deref().map(parse_since).transpose()?,
        semantic_ratio: semantic_ratio.map(f64::from),
        limit: Some(limit.clamp(1, 100) as u64),
        ..Default::default()
    };
    let r = client.search(&req).await?;
    if r.memories.is_empty() {
        println!("No memories found.");
        return Ok(());
    }
    for (i, m) in r.memories.iter().enumerate() {
        println!(
            "\n{}. [{}] {}",
            i + 1,
            m.r#type.as_deref().unwrap_or(""),
            m.title
                .as_deref()
                .filter(|t| !t.is_empty())
                .unwrap_or("(untitled)")
        );
        println!(
            "   id: {}  scope: {}  {}{}  source: {}",
            m.id,
            m.scope.as_deref().unwrap_or(""),
            m.visibility.as_deref().unwrap_or(""),
            if m.mine { " (mine)" } else { "" },
            m.source.as_deref().unwrap_or("")
        );
        let snippet: String = strip_bold(m.text()).chars().take(200).collect();
        println!("   {}", snippet.replace('\n', " "));
    }
    if r.total as usize > r.memories.len() {
        println!("\n… {} total matches.", r.total);
    }
    Ok(())
}

fn strip_bold(s: &str) -> String {
    s.replace("**", "").replace("<em>", "").replace("</em>", "")
}

pub async fn forget(cfg: &Config, id: String) -> Result<()> {
    if client(cfg)?.delete(&id).await? {
        println!("Forgot memory {id}");
    } else {
        println!("No memory with id {id}");
    }
    Ok(())
}

// --- hooks ----------------------------------------------------------------------

/// Which rows a session should start with: everything agents and people
/// saved, plus crawled agent memory files from *outside* the project (never
/// files the agent reads from the project itself, nor its own memory dir).
pub fn context_rows(
    rows: Vec<MemoryRow>,
    project_dir: Option<&str>,
    own_roots: &[PathBuf],
    limit: usize,
) -> Vec<MemoryRow> {
    rows.into_iter()
        .filter(|r| {
            if r.source.as_deref() != Some("crawler") {
                return true;
            }
            if r.r#type.as_deref() != Some("fact") {
                return false;
            }
            let p = r.source_path.as_deref().unwrap_or("");
            let inside = |dir: &str| p.starts_with(&format!("{}/", dir.trim_end_matches('/')));
            !project_dir.map(inside).unwrap_or(false)
                && !own_roots.iter().any(|d| inside(&d.to_string_lossy()))
        })
        .take(limit)
        .collect()
}

/// `memd context` against the Lab. Silent on any failure: a session start
/// must never break.
pub async fn context(
    cfg: &Config,
    scope: Option<String>,
    agent: Option<String>,
    format: &str,
    query: Option<String>,
    limit: usize,
) -> Result<()> {
    let Ok(client) = client(cfg) else {
        return Ok(());
    };
    let payload = crate::cli::read_hook_payload();
    let raw = scope
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            payload
                .get("cwd")
                .and_then(|c| c.as_str())
                .map(String::from)
        })
        .or_else(|| {
            std::env::current_dir()
                .ok()
                .map(|p| p.to_string_lossy().to_string())
        });
    let local = crate::memory::service::normalize_scope(raw.as_deref());
    let portable = portable_scope(raw.as_deref());
    let fetch = (limit * 3).clamp(1, 100) as u64;
    let rows = match &query {
        Some(q) => client
            .search(&SearchRequest {
                q: q.clone(),
                scope: Some(portable.scope.clone()),
                limit: Some(fetch),
                crop_length: Some(40),
                ..Default::default()
            })
            .await
            .map(|r| r.memories),
        None => client
            .list(&ListQuery {
                scope: Some(portable.scope.clone()),
                limit: Some(fetch),
                include_content: Some(true),
                ..Default::default()
            })
            .await
            .map(|r| r.memories),
    };
    let rows = match rows {
        Ok(r) => r,
        Err(e) => {
            eprintln!("memd context: {e:#}");
            return Ok(());
        }
    };
    let own_roots = agent
        .as_deref()
        .map(crate::agents::knowledge_roots_of)
        .unwrap_or_default();
    let project_dir = (local != "global").then_some(local.as_str());
    let rows = context_rows(rows, project_dir, &own_roots, limit);
    if rows.is_empty() {
        return Ok(());
    }
    let project = Credentials::load_from(&paths::lab_credentials_file()?)
        .ok()
        .flatten()
        .and_then(|c| c.project);
    let out = render_context(&portable.scope, &rows, project.as_ref());
    match format {
        "json" => {
            let v = serde_json::json!({
                "hookSpecificOutput": { "hookEventName": "SessionStart", "additionalContext": out }
            });
            println!("{}", serde_json::to_string(&v)?);
        }
        _ => print!("{out}"),
    }
    Ok(())
}

fn render_context(scope: &str, rows: &[MemoryRow], project: Option<&LabProject>) -> String {
    let mut out = String::from("## Memory (memd, Meilisearch Lab)\n");
    let project = project
        .map(|p| format!("the Lab project {}", p.label()))
        .unwrap_or_else(|| "its Lab project".to_string());
    out.push_str(&format!(
        "Long-term memory of {project}, shared with the team members who use it (scope: `{scope}`). \
         Save durable facts with `save_memory` (team by default, `visibility: \"personal\"` for \
         private ones; never secrets); call `read_memory(<id>)` for the full text.\n\n"
    ));
    for r in rows {
        let title = r
            .title
            .as_deref()
            .filter(|t| !t.is_empty())
            .unwrap_or("(untitled)");
        let snippet: String = strip_bold(r.text())
            .replace('\n', " ")
            .chars()
            .take(160)
            .collect();
        let vis = match r.visibility.as_deref() {
            Some("personal") => " (personal)",
            _ => "",
        };
        let origin = if r.source.as_deref() == Some("crawler") {
            " (file)"
        } else {
            ""
        };
        let ty = r.r#type.as_deref().unwrap_or("fact");
        if snippet.is_empty() {
            out.push_str(&format!(
                "- **[{ty}]** {title}{origin}{vis} `id:{}`\n",
                r.id
            ));
        } else {
            out.push_str(&format!(
                "- **[{ty}]** {title}{origin}{vis} — {snippet} `id:{}`\n",
                r.id
            ));
        }
    }
    out
}

/// The memory `memd capture` saves for a captured turn. Always personal: a
/// turn is captured by a heuristic, without the user choosing to share it, so
/// it never reaches the team on its own (the user or the agent can make it a
/// team memory afterwards).
pub fn capture_memory(
    user: &str,
    assistant: Option<&str>,
    cwd: Option<&str>,
    client_name: &str,
) -> NewMemory {
    let mut content = format!("User: {}", truncate(user, 600));
    if let Some(a) = assistant {
        content.push_str(&format!("\n\nOutcome: {}", truncate(a, 1200)));
    }
    let scope = portable_scope(cwd);
    NewMemory {
        content,
        title: Some(truncate(user, 70)),
        r#type: None,
        tags: Some(vec!["auto-capture".to_string(), client_name.to_string()]),
        visibility: Some("personal".to_string()),
        scope: Some(scope.scope),
        key: None,
        source: Some("hook".to_string()),
        source_client: Some(client_name.to_string()),
        source_path: None,
    }
}

/// `memd capture` against the Lab (same high-signal gate as local mode).
pub async fn capture(cfg: &Config, agent: Option<String>) -> Result<()> {
    let payload = crate::cli::read_hook_payload();
    let Some(turn) = crate::cli::turn_from_payload(&payload) else {
        return Ok(());
    };
    if !crate::cli::is_capturable(&turn.user) {
        return Ok(());
    }
    let Ok(client) = client(cfg) else {
        return Ok(());
    };
    let cwd = payload.get("cwd").and_then(|v| v.as_str());
    let name = agent.unwrap_or_else(|| "unknown-agent".to_string());
    let memory = capture_memory(&turn.user, turn.assistant.as_deref(), cwd, &name);
    match client.save(&memory).await {
        Ok(s) => eprintln!("memd: captured turn -> {}", s.id),
        Err(e) => eprintln!("memd capture: {e:#}"),
    }
    Ok(())
}

// --- status / doctor / crawl -------------------------------------------------------

fn login_label(creds: Option<&Credentials>) -> String {
    match creds {
        None => "none — run `memd login`".to_string(),
        Some(c) => match c.kind() {
            AuthKind::OAuth => match c.expires_at {
                Some(exp) => format!(
                    "OAuth (access token until {}, refreshed automatically)",
                    format_ts(exp)
                ),
                None => "OAuth".to_string(),
            },
            AuthKind::None => "none — run `memd login`".to_string(),
        },
    }
}

pub async fn status(cfg: &Config) -> Result<()> {
    let path = paths::lab_credentials_file()?;
    let creds = Credentials::load_from(&path).ok().flatten();
    let client = client(cfg)?;
    println!("Mode:         Meilisearch Lab ({})", client.base_url());
    println!("Login:        {}", login_label(creds.as_ref()));
    let remembered = creds.as_ref().and_then(|c| c.project.clone());
    let settings = client.settings().await;
    println!(
        "Project:      {}",
        project_line(
            settings.as_ref().ok().and_then(|s| s.project.as_ref()),
            remembered.as_ref()
        )
    );
    match settings {
        Ok(s) => {
            println!("  valid:      yes");
            print!("Memory:       ");
            print_settings(&s);
            if s.enabled
                && let Ok(stats) = client.stats().await
            {
                let vis = stats
                    .by
                    .get("visibility")
                    .and_then(|v| v.as_object())
                    .map(|o| {
                        o.iter()
                            .map(|(k, v)| format!("{k} {v}"))
                            .collect::<Vec<_>>()
                            .join(", ")
                    })
                    .unwrap_or_default();
                println!("  memories:   {} ({vis})", stats.total);
            }
        }
        Err(e) => println!("  valid:      NO — {e:#}"),
    }
    crate::cli::print_daemon_status(cfg).await;
    if cfg.lab.crawl {
        match crate::crawler::last_summary() {
            Some(s) => println!(
                "Last crawl:   {} pushed, {} skipped, {} deleted, {} errors (at {})",
                s.indexed, s.skipped, s.deleted, s.errors, s.finished_at
            ),
            None => println!("Last crawl:   never"),
        }
    } else {
        println!("Crawler:      off in Lab mode ([lab] crawl = false)");
    }
    Ok(())
}

pub async fn doctor(cfg: &Config) -> Result<()> {
    println!("memd doctor (Lab mode)\n----------------------");
    println!("Config:        {}", paths::config_file()?.display());
    let path = paths::lab_credentials_file()?;
    let creds = Credentials::load_from(&path);
    match &creds {
        Ok(Some(_)) => {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let mode = std::fs::metadata(&path)?.permissions().mode() & 0o777;
                if mode == 0o600 {
                    println!("Credentials:   {} (0600)", path.display());
                } else {
                    println!(
                        "Credentials:   {} — mode {mode:o}, should be 600 (run `chmod 600` on it)",
                        path.display()
                    );
                }
            }
            #[cfg(not(unix))]
            println!("Credentials:   {}", path.display());
        }
        Ok(None) => println!("Credentials:   missing — run `memd login`"),
        Err(e) => println!("Credentials:   unreadable — {e:#} (run `memd login`)"),
    }
    let client = client(cfg)?;
    match oauth::discover(client.base_url()).await {
        Ok(_) => println!("Lab:           reachable ({})", client.base_url()),
        Err(e) => println!("Lab:           UNREACHABLE — {e:#}"),
    }
    let creds = creds.ok().flatten();
    println!("Login:         {}", login_label(creds.as_ref()));
    let remembered = creds.as_ref().and_then(|c| c.project.clone());
    let settings = client.settings().await;
    println!(
        "Project:       {}",
        project_line(
            settings.as_ref().ok().and_then(|s| s.project.as_ref()),
            remembered.as_ref()
        )
    );
    match settings {
        Ok(s) => {
            println!("  valid:       yes");
            print!("Memory:        ");
            print_settings(&s);
        }
        Err(e) => println!("  valid:       NO — {e:#}"),
    }
    println!(
        "Crawler:       {}",
        if cfg.lab.crawl {
            "on (crawled files are pushed as personal memories)"
        } else {
            "off ([lab] crawl = false)"
        }
    );
    println!(
        "MCP endpoint:  {}",
        if daemon_healthy(cfg).await {
            "up"
        } else {
            "down"
        }
    );
    println!(
        "Service:       {}",
        if crate::launchd::is_installed() {
            "installed"
        } else {
            "not installed"
        }
    );
    Ok(())
}

pub async fn crawl_run(cfg: &Config, reset: bool) -> Result<()> {
    if !cfg.lab.crawl {
        println!(
            "The crawler is turned off in Lab mode: `[lab] crawl = false` in {}. Set it to `true` to push crawled files as personal memories.",
            paths::config_file()?.display()
        );
        return Ok(());
    }
    let client = client(cfg)?;
    println!("Pushing crawled files to Meilisearch Lab (personal memories)…");
    let s = crawl::scan(cfg, &client, reset).await?;
    println!(
        "Done: {} scanned, {} pushed, {} skipped, {} deleted, {} errors.",
        s.scanned, s.indexed, s.skipped, s.deleted, s.errors
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(id: &str, source: &str, ty: &str, path: Option<&str>) -> MemoryRow {
        MemoryRow {
            id: id.into(),
            source: Some(source.into()),
            r#type: Some(ty.into()),
            source_path: path.map(String::from),
            ..Default::default()
        }
    }

    #[test]
    fn context_keeps_saved_memories_and_foreign_memory_files() {
        let rows = vec![
            row("a", "mcp", "decision", None),
            row(
                "b",
                "crawler",
                "project_overview",
                Some("/p/repo/README.md"),
            ),
            row("c", "crawler", "fact", Some("/p/repo/notes/x.md")),
            row(
                "d",
                "crawler",
                "fact",
                Some("/h/.claude/projects/x/memory/m.md"),
            ),
            row("e", "crawler", "fact", Some("/h/.codex/memories/m.md")),
            row("f", "hook", "fact", None),
        ];
        let own = [PathBuf::from("/h/.claude/projects")];
        let ids: Vec<String> = context_rows(rows.clone(), Some("/p/repo"), &own, 10)
            .into_iter()
            .map(|r| r.id)
            .collect();
        assert_eq!(ids, ["a", "e", "f"]);
        assert_eq!(context_rows(rows, None, &[], 2).len(), 2);
    }

    #[test]
    fn captured_turns_map_the_scope_and_use_the_hook_source() {
        let dir = tempfile::tempdir().unwrap();
        let m = capture_memory(
            "remember we deploy on Fridays",
            Some("noted"),
            Some(&dir.path().to_string_lossy()),
            "claude-code",
        );
        assert_eq!(m.source.as_deref(), Some("hook"));
        assert_eq!(m.source_client.as_deref(), Some("claude-code"));
        assert!(m.content.contains("Outcome: noted"));
        // A captured turn is never shared on its own.
        assert_eq!(m.visibility.as_deref(), Some("personal"));
        let g = capture_memory("remember x", None, None, "codex");
        assert_eq!(g.scope.as_deref(), Some("global"));
        assert_eq!(g.visibility.as_deref(), Some("personal"));
    }

    #[test]
    fn rendered_context_marks_personal_memories() {
        let mut r = row("a", "mcp", "decision", None);
        r.title = Some("Deploys".into());
        r.visibility = Some("personal".into());
        r.extra.insert(
            "snippet".into(),
            serde_json::json!("We **deploy** on Fridays"),
        );
        let out = render_context("github.com/org/repo", &[r.clone()], None);
        assert!(out.contains("github.com/org/repo"));
        assert!(out.contains("its Lab project"), "{out}");
        let p = LabProject {
            id: "i".into(),
            r#ref: "abcdefghijkl".into(),
            name: "Backend".into(),
        };
        let named = render_context("github.com/org/repo", &[r], Some(&p));
        assert!(
            named.contains(
                "the Lab project Backend (abcdefghijkl), shared with the team members who use it"
            ),
            "{named}"
        );
        assert!(
            out.contains("**[decision]** Deploys (personal) — We deploy on Fridays `id:a`"),
            "{out}"
        );
    }

    fn project(name: &str) -> LabProject {
        LabProject {
            id: "0b6c4f7e-0000-4000-8000-000000000001".into(),
            r#ref: "abcdefghijkl".into(),
            name: name.into(),
        }
    }

    #[test]
    fn settings_name_no_instance_and_say_how_to_attach_a_meilisearch() {
        let on: MemorySettings = serde_json::from_value(serde_json::json!({
            "enabled": true, "index_uid": "lab-memory", "allow_personal": true,
            "allow_team": true, "semantic": true, "project": {"id": "i", "ref": "r", "name": "n"}
        }))
        .unwrap();
        let lines = settings_lines(&on);
        assert_eq!(
            lines[0],
            "✓ Memory is on (index lab-memory); accepts personal and team memories, semantic search on"
        );
        let pending = MemorySettings {
            can_enable: Some(true),
            ..Default::default()
        };
        assert!(settings_lines(&pending)[0].contains("turns on with its defaults"));
        let no_meili = MemorySettings {
            can_enable: Some(false),
            ..Default::default()
        };
        let line = &settings_lines(&no_meili)[0];
        assert!(line.contains("no usable Meilisearch"), "{line}");
        assert!(line.contains("Lab console"), "{line}");
    }

    #[test]
    fn the_project_line_prefers_the_lab_and_says_how_to_switch() {
        let live = project("Backend");
        let old = project("Old name");
        let l = project_line(Some(&live), Some(&old));
        assert!(l.starts_with("Backend (abcdefghijkl)"), "{l}");
        assert!(l.contains("`memd login` again"), "{l}");
        let l = project_line(None, Some(&old));
        assert!(
            l.starts_with("Old name (abcdefghijkl)") && l.contains("did not confirm"),
            "{l}"
        );
        assert!(project_line(None, None).contains("pick a project"));
    }
}
