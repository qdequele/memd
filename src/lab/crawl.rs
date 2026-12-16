//! Lab-mode crawler (on by default; `[lab] crawl = false` turns it off).
//!
//! Walks the same roots with the same deny globs, exclusions and size limit as
//! the local crawler, and pushes qualifying files to the Lab as personal
//! memories with `POST /memory/memories/batch`: `key` = the file's absolute
//! path, `source` = `crawler`. Files that disappeared are deleted by key. A
//! small local state file (path -> content hash) keeps unchanged files from
//! being resent on every reconcile.

use super::client::{BatchRequest, LabClient, NewMemory, is_no_meilisearch};
use super::scope::portable_scope;
use crate::config::Config;
use crate::crawler::{CrawlSummary, Crawler, ScopeCache, claude_slug};
use crate::memory::{MemoryType, classify};
use crate::paths;
use anyhow::Result;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::Duration;
use walkdir::WalkDir;

/// The Lab's per-request limit for upserts and for deletions.
pub const MAX_BATCH: usize = 100;
/// Keep one request's content under this many bytes.
const MAX_BATCH_BYTES: usize = 4_000_000;

/// What was last pushed, per file, and to which Lab.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct LabCrawlState {
    pub lab_url: String,
    /// Absolute path -> sha256 hex of the content pushed.
    pub files: HashMap<String, String>,
}

impl LabCrawlState {
    /// Load the state for `lab_url`; another Lab's state is discarded.
    pub fn load(path: &Path, lab_url: &str) -> Self {
        let state: LabCrawlState = std::fs::read_to_string(path)
            .ok()
            .and_then(|raw| serde_json::from_str(&raw).ok())
            .unwrap_or_default();
        if state.lab_url == lab_url {
            state
        } else {
            LabCrawlState {
                lab_url: lab_url.to_string(),
                files: HashMap::new(),
            }
        }
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        std::fs::write(path, serde_json::to_string(self)?)?;
        Ok(())
    }
}

/// Forget what was pushed (e.g. after signing in to another Lab project).
pub fn reset_state() {
    if let Ok(p) = paths::lab_crawl_state_file() {
        let _ = std::fs::remove_file(p);
    }
}

fn sha256_hex(s: &str) -> String {
    let d = Sha256::digest(s.as_bytes());
    d.iter().map(|b| format!("{b:02x}")).collect()
}

/// The memory for one crawled file. Always personal: files on one machine are
/// one person's view, and the crawler can pick up anything under the roots.
pub fn crawl_memory(path: &str, content: String, ty: MemoryType, local_scope: &str) -> NewMemory {
    let title = crate::memory::service::frontmatter_title(&content)
        .unwrap_or_else(|| crate::memory::service::file_title(path));
    NewMemory {
        content,
        title: Some(title),
        r#type: Some(ty.as_str().to_string()),
        tags: None,
        scope: Some(portable_scope(Some(local_scope)).scope),
        visibility: Some("personal".to_string()),
        key: Some(path.to_string()),
        source: Some("crawler".to_string()),
        source_client: Some("memd".to_string()),
        source_path: Some(path.to_string()),
    }
}

/// Split upserts and deletions into requests of at most [`MAX_BATCH`] of
/// each (and about [`MAX_BATCH_BYTES`] of content).
pub fn plan_batches(upserts: Vec<NewMemory>, deletes: Vec<String>) -> Vec<BatchRequest> {
    let mut out = Vec::new();
    let mut ups = upserts.into_iter().peekable();
    let mut dels = deletes.into_iter().peekable();
    while ups.peek().is_some() || dels.peek().is_some() {
        let mut batch = BatchRequest::default();
        let mut bytes = 0;
        while let Some(next) = ups.peek() {
            let len = next.content.len();
            if batch.upsert.len() >= MAX_BATCH
                || (!batch.upsert.is_empty() && bytes + len > MAX_BATCH_BYTES)
            {
                break;
            }
            bytes += len;
            batch.upsert.extend(ups.next());
        }
        while batch.delete_keys.len() < MAX_BATCH {
            match dels.next() {
                Some(k) => batch.delete_keys.push(k),
                None => break,
            }
        }
        out.push(batch);
    }
    out
}

/// One qualifying file found by the walk.
struct Candidate {
    path: PathBuf,
    ty: MemoryType,
    scope: String,
}

/// Every qualifying file under the project and agent knowledge roots, with
/// its local scope (the same walk as the local crawler).
fn walk(crawler: &Crawler, summary: &mut CrawlSummary) -> Vec<Candidate> {
    let mut out = Vec::new();
    let mut git_roots = Vec::new();
    let mut cache = ScopeCache::new();
    let consider = |path: &Path, summary: &mut CrawlSummary| -> Option<MemoryType> {
        summary.scanned += 1;
        let ty = classify::classify_path(&path.to_string_lossy())?;
        if crawler.deny.is_match(path) || crate::crawler::file_too_big(path, crawler.max_file_bytes)
        {
            summary.skipped += 1;
            return None;
        }
        Some(ty)
    };
    for root in &crawler.roots {
        let walker = WalkDir::new(root).follow_links(false).into_iter();
        for entry in walker
            .filter_entry(|e| !e.file_type().is_dir() || !crawler.dir_excluded(e.path()))
            .flatten()
        {
            let path = entry.path();
            if entry.file_type().is_dir() {
                if path.join(".git").is_dir() {
                    git_roots.push(path.to_path_buf());
                }
                continue;
            }
            if !entry.file_type().is_file() {
                continue;
            }
            if let Some(ty) = consider(path, summary) {
                let scope = crawler.project_scope(root, path, &mut cache);
                out.push(Candidate {
                    path: path.to_path_buf(),
                    ty,
                    scope,
                });
            }
        }
    }
    let slugs: HashMap<String, PathBuf> = git_roots
        .iter()
        .map(|d| (claude_slug(&d.to_string_lossy()), d.clone()))
        .collect();
    for root in &crawler.knowledge_roots {
        let walker = WalkDir::new(root).follow_links(false).into_iter();
        for entry in walker
            .filter_entry(|e| !e.file_type().is_dir() || !crawler.dir_excluded(e.path()))
            .flatten()
        {
            if !entry.file_type().is_file() {
                continue;
            }
            let path = entry.path();
            if let Some(ty) = consider(path, summary) {
                out.push(Candidate {
                    path: path.to_path_buf(),
                    ty,
                    scope: crawler.knowledge_scope(path, &slugs),
                });
            }
        }
    }
    out
}

/// Read a file's text; `None` when empty, binary or unreadable.
fn read_text(path: &Path) -> Option<String> {
    std::fs::read_to_string(path)
        .ok()
        .filter(|t| !t.trim().is_empty())
}

/// Send planned batches, updating `state` for each one that succeeded. A
/// project with no usable Meilisearch refuses every batch: the first refusal
/// stops the pass (the rest count as errors) and says what to do.
async fn push(
    client: &LabClient,
    batches: Vec<BatchRequest>,
    state: &mut LabCrawlState,
    summary: &mut CrawlSummary,
) {
    let mut batches = batches.into_iter();
    while let Some(batch) = batches.next() {
        match client.batch(&batch).await {
            Ok(r) => {
                for m in &batch.upsert {
                    if let Some(k) = &m.key {
                        state.files.insert(k.clone(), sha256_hex(&m.content));
                    }
                }
                for k in &batch.delete_keys {
                    state.files.remove(k);
                }
                summary.indexed += r.upserted as usize;
                summary.skipped += r.unchanged as usize;
                summary.deleted += batch.delete_keys.len();
            }
            Err(e) if is_no_meilisearch(&e) => {
                tracing::warn!("Lab crawl stopped: {e:#}");
                for b in std::iter::once(batch).chain(batches.by_ref()) {
                    summary.errors += b.upsert.len() + b.delete_keys.len();
                }
            }
            Err(e) => {
                tracing::warn!(
                    "Lab crawl batch ({} upserts, {} deletions) failed: {e:#}",
                    batch.upsert.len(),
                    batch.delete_keys.len()
                );
                summary.errors += batch.upsert.len() + batch.delete_keys.len();
            }
        }
    }
}

/// One full pass: push changed files, delete vanished ones. With `reset`,
/// every file is resent.
pub async fn scan(cfg: &Config, client: &LabClient, reset: bool) -> Result<CrawlSummary> {
    let crawler = Crawler::new(cfg)?;
    let state_path = paths::lab_crawl_state_file()?;
    let mut state = LabCrawlState::load(&state_path, client.base_url());
    if reset {
        state.files.clear();
    }
    let summary = scan_with(&crawler, client, &mut state).await;
    state.save(&state_path)?;
    let mut s = summary;
    s.finished_at = crate::memory::model::now_secs();
    crate::crawler::save_summary(&s)?;
    tracing::info!(
        "lab crawl: {} scanned, {} pushed, {} skipped, {} deleted, {} errors",
        s.scanned,
        s.indexed,
        s.skipped,
        s.deleted,
        s.errors
    );
    Ok(s)
}

async fn scan_with(
    crawler: &Crawler,
    client: &LabClient,
    state: &mut LabCrawlState,
) -> CrawlSummary {
    let mut summary = CrawlSummary::default();
    let candidates = walk(crawler, &mut summary);
    let mut seen = HashSet::new();
    let mut upserts = Vec::new();
    for c in candidates {
        let path = c.path.to_string_lossy().to_string();
        let Some(content) = read_text(&c.path) else {
            summary.skipped += 1;
            continue;
        };
        seen.insert(path.clone());
        if state.files.get(&path) == Some(&sha256_hex(&content)) {
            summary.skipped += 1;
            continue;
        }
        upserts.push(crawl_memory(&path, content, c.ty, &c.scope));
    }
    let mut deletes: Vec<String> = state
        .files
        .keys()
        .filter(|k| !seen.contains(*k))
        .cloned()
        .collect();
    deletes.sort();
    push(client, plan_batches(upserts, deletes), state, &mut summary).await;
    summary
}

/// Initial scan, then filesystem events plus a periodic reconcile. Runs until
/// cancelled.
pub async fn watch(cfg: Config, client: LabClient) -> Result<()> {
    use notify::{EventKind, RecursiveMode, Watcher};

    let crawler = Crawler::new(&cfg)?;
    let state_path = paths::lab_crawl_state_file()?;
    let mut state = LabCrawlState::load(&state_path, client.base_url());
    let finish = |s: &mut CrawlSummary| {
        s.finished_at = crate::memory::model::now_secs();
        let _ = crate::crawler::save_summary(s);
    };
    let mut s = scan_with(&crawler, &client, &mut state).await;
    finish(&mut s);
    let _ = state.save(&state_path);

    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<notify::Event>();
    let mut watcher = notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
        if let Ok(event) = res {
            let _ = tx.send(event);
        }
    })?;
    for root in crawler.watch_roots() {
        if let Err(e) = watcher.watch(&root, RecursiveMode::Recursive) {
            tracing::warn!("watching {} failed: {e}", root.display());
        }
    }
    let mut reconcile =
        tokio::time::interval(Duration::from_secs(cfg.crawler.reconcile_secs.max(60)));
    reconcile.tick().await;

    loop {
        tokio::select! {
            Some(event) = rx.recv() => {
                if !matches!(event.kind, EventKind::Create(_) | EventKind::Modify(_) | EventKind::Remove(_)) {
                    continue;
                }
                let mut upserts = Vec::new();
                let mut deletes = Vec::new();
                for path in event.paths {
                    let key = path.to_string_lossy().to_string();
                    if path.is_file() {
                        let Some(ty) = crawler.qualifies(&path) else { continue };
                        let Some(content) = read_text(&path) else { continue };
                        if state.files.get(&key) == Some(&sha256_hex(&content)) {
                            continue;
                        }
                        let scope = crawler.scope_for(&path);
                        upserts.push(crawl_memory(&key, content, ty, &scope));
                    } else if !path.exists() && state.files.contains_key(&key) {
                        deletes.push(key);
                    }
                }
                if upserts.is_empty() && deletes.is_empty() {
                    continue;
                }
                let mut s = CrawlSummary::default();
                push(&client, plan_batches(upserts, deletes), &mut state, &mut s).await;
                let _ = state.save(&state_path);
            }
            _ = reconcile.tick() => {
                tracing::info!("periodic lab crawl reconcile");
                let mut s = scan_with(&crawler, &client, &mut state).await;
                finish(&mut s);
                let _ = state.save(&state_path);
            }
            else => break,
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lab::client::tests::{spawn_mock, token_client};
    use std::sync::atomic::Ordering;

    fn mem(n: usize, bytes: usize) -> NewMemory {
        NewMemory {
            content: "x".repeat(bytes),
            key: Some(format!("/f{n}")),
            ..Default::default()
        }
    }

    #[test]
    fn batches_hold_at_most_100_upserts_and_100_deletions() {
        let ups: Vec<_> = (0..250).map(|i| mem(i, 10)).collect();
        let dels: Vec<_> = (0..120).map(|i| format!("/gone{i}")).collect();
        let b = plan_batches(ups, dels);
        assert_eq!(b.len(), 3);
        assert_eq!(
            b.iter()
                .map(|x| (x.upsert.len(), x.delete_keys.len()))
                .collect::<Vec<_>>(),
            vec![(100, 100), (100, 20), (50, 0)]
        );
        assert!(plan_batches(vec![], vec![]).is_empty());
        // Large files split by size, but a single big file still goes alone.
        let big: Vec<_> = (0..3).map(|i| mem(i, 3_000_000)).collect();
        assert_eq!(plan_batches(big, vec![]).len(), 3);
    }

    #[test]
    fn crawled_files_are_personal_and_keyed_by_path() {
        let m = crawl_memory(
            "/p/repo/README.md",
            "# Repo\n\nHello".into(),
            MemoryType::ProjectOverview,
            "/p/no-remote-here",
        );
        assert_eq!(m.key.as_deref(), Some("/p/repo/README.md"));
        assert_eq!(m.source_path.as_deref(), Some("/p/repo/README.md"));
        assert_eq!(m.source.as_deref(), Some("crawler"));
        assert_eq!(m.visibility.as_deref(), Some("personal"));
        assert_eq!(m.r#type.as_deref(), Some("project_overview"));
        assert_eq!(m.scope.as_deref(), Some("/p/no-remote-here"));
    }

    #[test]
    fn state_is_discarded_for_another_lab() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("s.json");
        let mut s = LabCrawlState::load(&p, "https://a");
        s.files.insert("/x".into(), "h".into());
        s.save(&p).unwrap();
        assert_eq!(LabCrawlState::load(&p, "https://a").files.len(), 1);
        assert!(LabCrawlState::load(&p, "https://b").files.is_empty());
    }

    #[tokio::test]
    async fn scan_pushes_changes_only_and_deletes_vanished_files() {
        let (base, mock) = spawn_mock("sxat_t").await;
        let client = token_client(&base, "sxat_t");
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        std::fs::write(repo.join("README.md"), "# Repo\n\nHello").unwrap();
        std::fs::write(repo.join("CLAUDE.md"), "Use tabs.").unwrap();
        std::fs::write(repo.join(".env"), "SECRET=1").unwrap();
        let mut cfg = Config::default();
        cfg.crawler.roots = vec![dir.path().to_string_lossy().to_string()];
        let mut crawler = Crawler::new(&cfg).unwrap();
        crawler.knowledge_roots.clear();

        let mut state = LabCrawlState::default();
        let s = scan_with(&crawler, &client, &mut state).await;
        assert_eq!(s.indexed, 2, "{s:?}");
        assert_eq!(state.files.len(), 2);

        // Unchanged: nothing is sent.
        let s = scan_with(&crawler, &client, &mut state).await;
        assert_eq!(s.indexed, 0);
        assert_eq!(mock.requests.lock().unwrap().len(), 1);

        // A vanished file is deleted by key.
        std::fs::remove_file(repo.join("CLAUDE.md")).unwrap();
        let s = scan_with(&crawler, &client, &mut state).await;
        assert_eq!(s.deleted, 1);
        let reqs = mock.requests.lock().unwrap();
        let first = &reqs[0].1;
        assert_eq!(first["upsert"].as_array().unwrap().len(), 2);
        assert!(
            first["upsert"]
                .as_array()
                .unwrap()
                .iter()
                .all(|m| m["visibility"] == "personal" && m["source"] == "crawler")
        );
        assert!(!first.to_string().contains("SECRET"));
        let last = &reqs[1].1;
        assert_eq!(
            last["delete_keys"][0],
            repo.join("CLAUDE.md").to_string_lossy().as_ref()
        );
    }

    #[tokio::test]
    async fn a_project_without_meilisearch_stops_the_pass_at_the_first_refusal() {
        let (base, mock) = spawn_mock("sxat_t").await;
        *mock.no_meilisearch.lock().unwrap() = true;
        let client = token_client(&base, "sxat_t");
        let ups: Vec<_> = (0..250).map(|i| mem(i, 10)).collect();
        let batches = plan_batches(ups, vec!["/gone".into()]);
        assert_eq!(batches.len(), 3);
        let mut state = LabCrawlState::default();
        let mut summary = CrawlSummary::default();
        push(&client, batches, &mut state, &mut summary).await;
        assert_eq!(mock.batch_calls.load(Ordering::SeqCst), 1);
        assert_eq!(summary.errors, 251);
        assert_eq!(summary.indexed, 0);
        assert!(state.files.is_empty());
    }
}
