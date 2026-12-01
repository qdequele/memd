//! Portable scopes for Lab mode.
//!
//! A local scope is an absolute path, which means nothing to a teammate. In
//! Lab mode a project path becomes the normalized `origin` remote of its git
//! repository (`github.com/org/repo`), so everyone working on the same
//! repository shares one scope. `global` stays `global`. A path with no git
//! remote keeps its absolute path and is only ever saved as a personal memory.

use std::path::{Path, PathBuf};

/// The scope to send to the Lab for one local scope argument.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PortableScope {
    /// `global`, `host/org/repo`, or an absolute path (no remote).
    pub scope: String,
    /// True when the scope is a machine-local path: memories in it must be
    /// saved with `visibility: "personal"`.
    pub personal_only: bool,
}

impl PortableScope {
    fn global() -> Self {
        Self {
            scope: "global".to_string(),
            personal_only: false,
        }
    }

    /// The visibility to send: forced to `personal` for a local-path scope,
    /// otherwise what the caller asked for (the Lab decides when `None`).
    pub fn visibility(&self, requested: Option<String>) -> Option<String> {
        if self.personal_only {
            Some("personal".to_string())
        } else {
            requested
        }
    }
}

/// Map a scope argument (as agents, hooks and the CLI send it) to a portable
/// Lab scope. Accepts `global`, a path (absolute or `~/…`), or an already
/// portable scope (anything else, e.g. `github.com/org/repo`), which is kept.
pub fn portable_scope(raw: Option<&str>) -> PortableScope {
    let Some(raw) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return PortableScope::global();
    };
    if raw.eq_ignore_ascii_case("global") {
        return PortableScope::global();
    }
    if !(raw.starts_with('/') || raw.starts_with('~')) {
        return PortableScope {
            scope: raw.trim_end_matches('/').to_lowercase(),
            personal_only: false,
        };
    }
    let path = crate::config::expand_tilde(raw);
    if let Some(remote) = origin_remote(&path)
        .as_deref()
        .and_then(normalize_remote_url)
    {
        return PortableScope {
            scope: remote,
            personal_only: false,
        };
    }
    PortableScope {
        scope: crate::memory::service::normalize_scope(Some(raw)),
        personal_only: true,
    }
}

/// The `origin` remote URL of the git repository enclosing `path`, if any.
pub fn origin_remote(path: &Path) -> Option<String> {
    let config = git_config_path(path)?;
    let raw = std::fs::read_to_string(config).ok()?;
    origin_url_from_config(&raw)
}

/// The `config` file of the repository enclosing `path`: walks up to the
/// nearest `.git`. A linked worktree's `.git` is a file (`gitdir: …`) whose
/// git dir names the main repository's git dir in `commondir`.
fn git_config_path(path: &Path) -> Option<PathBuf> {
    let mut cur = Some(path);
    while let Some(dir) = cur {
        let dot_git = dir.join(".git");
        if dot_git.is_dir() {
            return Some(dot_git.join("config"));
        }
        if dot_git.is_file() {
            let gitdir = read_gitdir_file(&dot_git, dir)?;
            let common = match std::fs::read_to_string(gitdir.join("commondir")) {
                Ok(c) => {
                    let c = PathBuf::from(c.trim());
                    if c.is_absolute() { c } else { gitdir.join(c) }
                }
                Err(_) => gitdir,
            };
            return Some(common.join("config"));
        }
        cur = dir.parent();
    }
    None
}

/// Resolve the git dir a `.git` file points at (relative to the worktree).
fn read_gitdir_file(dot_git: &Path, worktree: &Path) -> Option<PathBuf> {
    let raw = std::fs::read_to_string(dot_git).ok()?;
    let target = raw
        .lines()
        .find_map(|l| l.trim().strip_prefix("gitdir:"))?
        .trim();
    let p = PathBuf::from(target);
    Some(if p.is_absolute() { p } else { worktree.join(p) })
}

/// The `url` of `[remote "origin"]` in a git config file.
fn origin_url_from_config(raw: &str) -> Option<String> {
    let mut in_origin = false;
    for line in raw.lines() {
        let t = line.trim();
        if t.starts_with('[') {
            let header: String = t.chars().filter(|c| !c.is_whitespace()).collect();
            in_origin = header.eq_ignore_ascii_case("[remote\"origin\"]");
            continue;
        }
        if !in_origin {
            continue;
        }
        if let Some((key, value)) = t.split_once('=')
            && key.trim().eq_ignore_ascii_case("url")
        {
            let v = value.trim().trim_matches('"').trim();
            if !v.is_empty() {
                return Some(v.to_string());
            }
        }
    }
    None
}

/// Normalize a git remote URL to `host/org/repo`, lower case, no `.git`
/// suffix, no credentials and no port. Handles `git@host:org/repo.git`,
/// `ssh://git@host[:port]/org/repo.git`, `https://[user@]host/org/repo(.git)`
/// and `git://`. Local remotes (`/srv/repo.git`, `file://…`) return `None`.
pub fn normalize_remote_url(url: &str) -> Option<String> {
    let url = url.trim();
    if url.is_empty() {
        return None;
    }
    let (host, path) = if let Some((scheme, rest)) = url.split_once("://") {
        if scheme.eq_ignore_ascii_case("file") {
            return None;
        }
        let (authority, path) = rest.split_once('/')?;
        let host = authority.rsplit('@').next()?;
        let host = strip_port(host);
        (host.to_string(), path.to_string())
    } else {
        // scp-like syntax: `[user@]host:path`. A colon after a slash is a
        // local path, not a host separator.
        let colon = url.find(':')?;
        if url[..colon].contains('/') || url.starts_with('/') || url.starts_with('.') {
            return None;
        }
        let host = url[..colon].rsplit('@').next()?;
        (host.to_string(), url[colon + 1..].to_string())
    };
    let host = host.trim().trim_matches(['[', ']']).to_lowercase();
    let mut path = path.trim().trim_matches('/').to_lowercase();
    while let Some(p) = path.strip_suffix(".git") {
        path = p.trim_end_matches('/').to_string();
    }
    let path = path.trim_start_matches('~').trim_matches('/').to_string();
    if host.is_empty() || path.is_empty() {
        return None;
    }
    Some(format!("{host}/{path}"))
}

/// `host:port` → `host` (IPv6 literals in brackets keep their colons).
fn strip_port(host: &str) -> &str {
    if host.starts_with('[') {
        return host
            .split(']')
            .next()
            .map(|h| &host[..=h.len()])
            .unwrap_or(host);
    }
    host.split(':').next().unwrap_or(host)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_every_remote_form() {
        let want = Some("github.com/org/repo".to_string());
        for url in [
            "git@github.com:org/repo.git",
            "git@github.com:org/repo",
            "git@GitHub.com:Org/Repo.git",
            "ssh://git@github.com/org/repo.git",
            "ssh://git@github.com:22/org/repo.git",
            "ssh://github.com/org/repo",
            "https://github.com/org/repo.git",
            "https://github.com/org/repo",
            "https://github.com/org/repo/",
            "https://user:token@github.com/org/repo.git",
            "http://github.com/Org/Repo.git",
            "git://github.com/org/repo.git",
            "  https://github.com/org/repo.git\n",
        ] {
            assert_eq!(normalize_remote_url(url), want, "{url}");
        }
        assert_eq!(
            normalize_remote_url("https://gitlab.example.com/group/sub/repo.git").as_deref(),
            Some("gitlab.example.com/group/sub/repo")
        );
        assert_eq!(
            normalize_remote_url("ssh://git@host.example:2222/org/repo.git").as_deref(),
            Some("host.example/org/repo")
        );
    }

    #[test]
    fn local_and_empty_remotes_are_not_portable() {
        for url in [
            "",
            "/srv/git/repo.git",
            "./repo",
            "../repo.git",
            "file:///srv/git/repo.git",
            "https://github.com",
            "git@github.com:",
        ] {
            assert_eq!(normalize_remote_url(url), None, "{url}");
        }
    }

    #[test]
    fn credentials_never_leak_into_the_scope() {
        let s = normalize_remote_url("https://x-access-token:ghp_SECRET@github.com/org/repo.git")
            .unwrap();
        assert!(
            !s.contains("ghp_SECRET") && !s.contains("x-access-token"),
            "{s}"
        );
    }

    #[test]
    fn reads_the_origin_url_from_a_git_config() {
        let cfg = "[core]\n\tbare = false\n[remote \"upstream\"]\n\turl = git@github.com:up/repo.git\n[remote \"origin\"]\n\turl = git@github.com:org/repo.git\n\tfetch = +refs/heads/*:refs/remotes/origin/*\n[branch \"main\"]\n\tremote = origin\n";
        assert_eq!(
            origin_url_from_config(cfg).as_deref(),
            Some("git@github.com:org/repo.git")
        );
        assert_eq!(origin_url_from_config("[core]\n\tbare = false\n"), None);
    }

    fn repo_with_origin(dir: &Path, url: &str) {
        std::fs::create_dir_all(dir.join(".git")).unwrap();
        std::fs::write(
            dir.join(".git/config"),
            format!("[remote \"origin\"]\n\turl = {url}\n"),
        )
        .unwrap();
    }

    #[test]
    fn maps_a_repository_path_and_its_subdirectories() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        repo_with_origin(&repo, "git@github.com:Org/Repo.git");
        std::fs::create_dir_all(repo.join("src/deep")).unwrap();
        for p in [
            repo.clone(),
            repo.join("src/deep"),
            repo.join("missing/file.rs"),
        ] {
            let s = portable_scope(Some(&p.to_string_lossy()));
            assert_eq!(s.scope, "github.com/org/repo", "{}", p.display());
            assert!(!s.personal_only);
        }
    }

    #[test]
    fn maps_a_linked_worktree_to_its_main_repository() {
        let tmp = tempfile::tempdir().unwrap();
        let main = tmp.path().join("main");
        repo_with_origin(&main, "https://github.com/org/repo.git");
        let gitdir = main.join(".git/worktrees/wt");
        std::fs::create_dir_all(&gitdir).unwrap();
        std::fs::write(gitdir.join("commondir"), "../..\n").unwrap();
        let wt = main.join(".claude/worktrees/wt");
        std::fs::create_dir_all(&wt).unwrap();
        std::fs::write(wt.join(".git"), format!("gitdir: {}\n", gitdir.display())).unwrap();
        let s = portable_scope(Some(&wt.to_string_lossy()));
        assert_eq!(s.scope, "github.com/org/repo");
        assert!(!s.personal_only);

        // A relative gitdir resolves against the worktree.
        let wt2 = tmp.path().join("wt2");
        std::fs::create_dir_all(&wt2).unwrap();
        std::fs::write(wt2.join(".git"), "gitdir: ../main/.git/worktrees/wt\n").unwrap();
        assert_eq!(
            portable_scope(Some(&wt2.to_string_lossy())).scope,
            "github.com/org/repo"
        );
    }

    #[test]
    fn a_path_without_a_remote_stays_local_and_personal() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("norepo");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        std::fs::write(repo.join(".git/config"), "[core]\n\tbare = false\n").unwrap();
        let raw = format!("{}/", repo.display());
        let s = portable_scope(Some(&raw));
        assert_eq!(s.scope, repo.to_string_lossy());
        assert!(s.personal_only);
        assert_eq!(
            s.visibility(Some("team".into())).as_deref(),
            Some("personal")
        );

        let plain = tmp.path().join("plain");
        std::fs::create_dir_all(&plain).unwrap();
        assert!(portable_scope(Some(&plain.to_string_lossy())).personal_only);
    }

    #[test]
    fn global_and_portable_scopes_pass_through() {
        for raw in [None, Some(""), Some("  "), Some("global"), Some("GLOBAL")] {
            assert_eq!(portable_scope(raw), PortableScope::global(), "{raw:?}");
        }
        let s = portable_scope(Some("github.com/Org/Repo"));
        assert_eq!(s.scope, "github.com/org/repo");
        assert!(!s.personal_only);
        assert_eq!(s.visibility(None), None);
        assert_eq!(s.visibility(Some("team".into())).as_deref(), Some("team"));
    }
}
