//! Lab credentials: `lab-credentials.json` next to the config, mode 0600.
//!
//! Holds either an OAuth token pair (from `memd login`) or a Lab API key
//! (`memd login --api-key`). The secrets never reach the config file, the logs
//! or any `Debug` output.

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::fmt;
use std::path::Path;

/// A secret string: serialized as-is, shown as `<redacted>` in `Debug`.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Secret(String);

impl Secret {
    pub fn new(s: impl Into<String>) -> Self {
        Self(s.into())
    }

    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("<redacted>")
    }
}

/// What `lab-credentials.json` holds.
#[derive(Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Credentials {
    /// The Lab API base URL these credentials belong to.
    pub lab_url: String,
    /// The OAuth client registered by `memd login`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub client_id: Option<String>,
    /// The token endpoint the tokens refresh against.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub token_endpoint: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub access_token: Option<Secret>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub refresh_token: Option<Secret>,
    /// Access token expiry, unix seconds.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<i64>,
    /// A Lab API key (`sk_live_...`), instead of OAuth tokens.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub api_key: Option<Secret>,
}

impl fmt::Debug for Credentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let redact = |s: &Option<Secret>| s.as_ref().map(|_| "<redacted>");
        f.debug_struct("Credentials")
            .field("lab_url", &self.lab_url)
            .field("client_id", &self.client_id.as_ref().map(|_| "<redacted>"))
            .field("token_endpoint", &self.token_endpoint)
            .field("access_token", &redact(&self.access_token))
            .field("refresh_token", &redact(&self.refresh_token))
            .field("expires_at", &self.expires_at)
            .field("api_key", &redact(&self.api_key))
            .finish()
    }
}

/// How the credentials authenticate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthKind {
    ApiKey,
    OAuth,
    None,
}

impl Credentials {
    pub fn kind(&self) -> AuthKind {
        if self.api_key.is_some() {
            AuthKind::ApiKey
        } else if self.access_token.is_some() || self.refresh_token.is_some() {
            AuthKind::OAuth
        } else {
            AuthKind::None
        }
    }

    /// The access token, when it is still valid for at least `margin` seconds.
    pub fn fresh_access_token(&self, now: i64, margin: i64) -> Option<&str> {
        let token = self.access_token.as_ref()?;
        match self.expires_at {
            Some(exp) if exp - margin <= now => None,
            _ => Some(token.expose()),
        }
    }

    /// Read credentials from `path`; `Ok(None)` when the file does not exist.
    pub fn load_from(path: &Path) -> Result<Option<Credentials>> {
        match std::fs::read_to_string(path) {
            Ok(raw) => {
                let creds = serde_json::from_str(&raw)
                    .with_context(|| format!("parsing {}", path.display()))?;
                Ok(Some(creds))
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
        }
    }

    /// Write credentials to `path` with mode 0600, atomically (temp file in
    /// the same directory, then rename).
    pub fn save_to(&self, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("creating {}", parent.display()))?;
        }
        let raw = serde_json::to_string_pretty(self)?;
        let tmp = path.with_extension("json.tmp");
        let _ = std::fs::remove_file(&tmp);
        {
            use std::io::Write;
            let mut opts = std::fs::OpenOptions::new();
            opts.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.mode(0o600);
            }
            let mut f = opts
                .open(&tmp)
                .with_context(|| format!("creating {}", tmp.display()))?;
            f.write_all(raw.as_bytes())?;
            f.sync_all()?;
        }
        std::fs::rename(&tmp, path).with_context(|| format!("writing {}", path.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
        }
        Ok(())
    }

    /// Remove the credentials file. Returns whether one existed.
    pub fn remove(path: &Path) -> Result<bool> {
        match std::fs::remove_file(path) {
            Ok(()) => Ok(true),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e).with_context(|| format!("removing {}", path.display())),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn oauth() -> Credentials {
        Credentials {
            lab_url: "https://lab.example".into(),
            client_id: Some("sxc_client".into()),
            token_endpoint: Some("https://lab.example/oauth/token".into()),
            access_token: Some(Secret::new("sxat_ACCESS")),
            refresh_token: Some(Secret::new("sxrt_REFRESH")),
            expires_at: Some(1_000),
            api_key: None,
        }
    }

    #[test]
    fn round_trips_with_mode_0600() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("lab-credentials.json");
        let creds = oauth();
        creds.save_to(&path).unwrap();
        assert_eq!(Credentials::load_from(&path).unwrap(), Some(creds.clone()));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        // Overwriting keeps 0600 and replaces the content.
        let key = Credentials {
            lab_url: "https://lab.example".into(),
            api_key: Some(Secret::new("sk_live_KEY")),
            ..Default::default()
        };
        key.save_to(&path).unwrap();
        let loaded = Credentials::load_from(&path).unwrap().unwrap();
        assert_eq!(loaded.kind(), AuthKind::ApiKey);
        assert!(loaded.access_token.is_none());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        assert!(Credentials::remove(&path).unwrap());
        assert!(!Credentials::remove(&path).unwrap());
        assert_eq!(Credentials::load_from(&path).unwrap(), None);
    }

    #[test]
    fn debug_redacts_every_secret() {
        let mut creds = oauth();
        creds.api_key = Some(Secret::new("sk_live_KEY"));
        let dbg = format!("{creds:?}");
        for secret in ["sxat_ACCESS", "sxrt_REFRESH", "sk_live_KEY", "sxc_client"] {
            assert!(!dbg.contains(secret), "{dbg}");
        }
        assert!(dbg.contains("<redacted>"));
        assert!(dbg.contains("https://lab.example"));
        assert_eq!(format!("{:?}", Secret::new("x")), "<redacted>");
    }

    #[test]
    fn access_token_freshness_honours_the_margin() {
        let creds = oauth();
        assert_eq!(creds.fresh_access_token(900, 60), Some("sxat_ACCESS"));
        assert_eq!(creds.fresh_access_token(950, 60), None);
        assert_eq!(creds.fresh_access_token(2_000, 60), None);
        assert_eq!(creds.kind(), AuthKind::OAuth);
        assert_eq!(Credentials::default().kind(), AuthKind::None);
    }
}
