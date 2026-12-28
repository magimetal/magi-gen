use crate::{auth::codex, config::AppPaths, providers::CODEX_PROVIDER};
use anyhow::Context;
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, fmt, fs, io::Write, path::Path};

#[derive(Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct Auth {
    #[serde(default)]
    pub providers: BTreeMap<String, AuthProviderRecord>,
}

impl fmt::Debug for Auth {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Auth")
            .field("providers", &self.providers)
            .finish()
    }
}

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "type")]
pub enum AuthProviderRecord {
    #[serde(rename = "oauth")]
    OAuth {
        access: String,
        #[serde(default)]
        refresh: Option<String>,
        #[serde(default)]
        expires: Option<i64>,
        #[serde(default, alias = "accountId")]
        account_id: Option<String>,
    },
}

impl fmt::Debug for AuthProviderRecord {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::OAuth { expires, .. } => f
                .debug_struct("OAuth")
                .field("access", &"<redacted>")
                .field("refresh", &"<redacted>")
                .field("expires", expires)
                .field("account_id", &"<redacted>")
                .finish(),
        }
    }
}

pub struct CodexCredential {
    pub access: String,
    pub account_id: String,
}

pub enum CodexAuth<'a> {
    Missing,
    Ready(CodexCredential),
    Refreshable(&'a str),
    NeedsLogin,
}

impl Auth {
    pub fn codex_auth(&self) -> CodexAuth<'_> {
        let Some(AuthProviderRecord::OAuth {
            access,
            refresh,
            expires,
            account_id,
        }) = self.providers.get(CODEX_PROVIDER)
        else {
            return CodexAuth::Missing;
        };
        if !access.is_empty()
            && !token_needs_refresh(*expires)
            && let Some(id) = account_id.as_ref().filter(|id| !id.is_empty())
        {
            return CodexAuth::Ready(CodexCredential {
                access: access.clone(),
                account_id: id.clone(),
            });
        }
        match refresh.as_deref().filter(|value| !value.is_empty()) {
            Some(refresh) => CodexAuth::Refreshable(refresh),
            None => CodexAuth::NeedsLogin,
        }
    }
}

impl From<codex::NormalizedToken> for AuthProviderRecord {
    fn from(token: codex::NormalizedToken) -> Self {
        Self::OAuth {
            access: token.access,
            refresh: token.refresh,
            expires: token.expires,
            account_id: Some(token.account_id),
        }
    }
}

pub fn read_auth(paths: &AppPaths) -> anyhow::Result<Auth> {
    validate_auth_file_before_read(&paths.auth_file)?;
    if !paths.auth_file.exists() {
        return Ok(Auth::default());
    }
    let text = fs::read_to_string(&paths.auth_file)
        .with_context(|| format!("could not read {}", paths.auth_file.display()))?;
    serde_json::from_str(&text)
        .with_context(|| format!("could not parse {}", paths.auth_file.display()))
}

pub fn write_auth(paths: &AppPaths, auth: &Auth) -> anyhow::Result<()> {
    paths.ensure_dirs()?;
    atomic_write_json(&paths.auth_file, auth, Some(0o600))
}

// Lock a stable sibling, not auth.json itself: writes replace that inode.
fn lock_auth(paths: &AppPaths) -> anyhow::Result<fs::File> {
    paths.ensure_dirs()?;
    let mut options = fs::OpenOptions::new();
    options.create(true).truncate(false).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let lock = options
        .open(paths.root.join("auth.lock"))
        .context("could not open auth lock")?;
    fs2::FileExt::lock_exclusive(&lock).context("could not lock auth store")?;
    Ok(lock)
}

pub fn update_auth<T>(paths: &AppPaths, mutate: impl FnOnce(&mut Auth) -> T) -> anyhow::Result<T> {
    let _lock = lock_auth(paths)?;
    let mut auth = read_auth(paths)?;
    let result = mutate(&mut auth);
    write_auth(paths, &auth)?;
    Ok(result)
}

pub fn logout_provider(paths: &AppPaths, provider: &str) -> anyhow::Result<bool> {
    let _lock = lock_auth(paths)?;
    let mut auth = read_auth(paths)?;
    let removed = auth.providers.remove(provider).is_some();
    if removed {
        write_auth(paths, &auth)?;
    }
    Ok(removed)
}

pub fn codex_credential(paths: &AppPaths) -> anyhow::Result<CodexCredential> {
    codex_credential_with_refresh(paths, codex::refresh_token)
}

pub(crate) fn codex_credential_with_refresh(
    paths: &AppPaths,
    refresh_exchange: impl FnOnce(&str) -> anyhow::Result<codex::NormalizedToken>,
) -> anyhow::Result<CodexCredential> {
    if let CodexAuth::Ready(credential) = read_auth(paths)?.codex_auth() {
        return Ok(credential);
    }
    // Re-read under the lock so two commands never spend the same rotating
    // token or write a stale credential over a new login or logout.
    let _lock = lock_auth(paths)?;
    let mut auth = read_auth(paths)?;
    let refresh = match auth.codex_auth() {
        CodexAuth::Ready(credential) => return Ok(credential),
        CodexAuth::Missing => anyhow::bail!("Not logged in. Run: magi-gen login codex"),
        CodexAuth::NeedsLogin => {
            anyhow::bail!("Codex OAuth expired or incomplete. Run: magi-gen login codex")
        }
        CodexAuth::Refreshable(refresh) => refresh,
    };
    let mut token = refresh_exchange(refresh)
        .context("Could not refresh Codex OAuth. Retry or run: magi-gen login codex")?;
    // Only a refresh exchange can inherit an old refresh token, not a new login.
    token.refresh.get_or_insert_with(|| refresh.to_owned());
    let credential = CodexCredential {
        access: token.access.clone(),
        account_id: token.account_id.clone(),
    };
    auth.providers
        .insert(CODEX_PROVIDER.to_string(), token.into());
    write_auth(paths, &auth)?;
    Ok(credential)
}

pub(crate) fn token_needs_refresh(expires: Option<i64>) -> bool {
    expires.is_none_or(|value| value <= chrono::Utc::now().timestamp() + codex::REFRESH_SKEW_SECS)
}

pub fn validate_auth_file_before_read(path: &Path) -> anyhow::Result<()> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    if metadata.file_type().is_symlink() {
        anyhow::bail!(
            "auth.json must be a regular private file; symlinked auth files are not allowed"
        );
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if metadata.permissions().mode() & 0o077 != 0 {
            anyhow::bail!("auth.json permissions must be private/owner-only (0600 or stricter)");
        }
    }
    Ok(())
}

pub fn atomic_write_json<T: Serialize>(
    path: &Path,
    value: &T,
    mode: Option<u32>,
) -> anyhow::Result<()> {
    let bytes = serde_json::to_vec_pretty(value)?;
    atomic_write_bytes(path, &bytes, mode)
}

pub fn atomic_write_bytes(path: &Path, bytes: &[u8], mode: Option<u32>) -> anyhow::Result<()> {
    let parent = path.parent().context("path has no parent")?;
    fs::create_dir_all(parent)?;
    let tmp = parent.join(format!(
        ".{}.{}.tmp",
        path.file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("file"),
        uuid::Uuid::new_v4()
    ));
    let mut options = fs::OpenOptions::new();
    options.create_new(true).write(true);
    #[cfg(unix)]
    if let Some(mode) = mode {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(mode);
    }
    options.open(&tmp)?.write_all(bytes)?;
    fs::rename(&tmp, path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[cfg(unix)]
    fn auth_rejects_world_readable_file() {
        use std::os::unix::fs::PermissionsExt;
        let temp = tempfile::TempDir::new().unwrap();
        let path = temp.path().join("auth.json");
        fs::write(&path, "{}").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();

        let error = validate_auth_file_before_read(&path)
            .unwrap_err()
            .to_string();

        assert!(error.contains("permissions"), "{error}");
    }

    #[test]
    #[cfg(unix)]
    fn auth_rejects_symlink() {
        use std::os::unix::fs::symlink;
        let temp = tempfile::TempDir::new().unwrap();
        let target = temp.path().join("target.json");
        let link = temp.path().join("auth.json");
        fs::write(&target, "{}").unwrap();
        symlink(&target, &link).unwrap();

        let error = validate_auth_file_before_read(&link)
            .unwrap_err()
            .to_string();

        assert!(error.contains("symlink"), "{error}");
    }

    #[test]
    #[cfg(unix)]
    fn auth_write_uses_0600_permissions() {
        use std::os::unix::fs::PermissionsExt;
        let temp = tempfile::TempDir::new().unwrap();
        let paths = AppPaths::from_root(temp.path().join("app"));
        write_auth(&paths, &Auth::default()).unwrap();

        let mode = fs::metadata(&paths.auth_file).unwrap().permissions().mode() & 0o777;

        assert_eq!(mode, 0o600);
    }

    #[test]
    fn refresh_skew_detects_expiring_token() {
        let now = chrono::Utc::now().timestamp();
        assert!(token_needs_refresh(Some(
            now + codex::REFRESH_SKEW_SECS - 1
        )));
        assert!(!token_needs_refresh(Some(
            now + codex::REFRESH_SKEW_SECS + 60
        )));
    }

    #[test]
    fn codex_credential_refreshes_and_persists_near_expiry_token() {
        let temp = tempfile::TempDir::new().unwrap();
        let paths = AppPaths::from_root(temp.path().join("app"));
        let mut auth = Auth::default();
        auth.providers.insert(
            crate::providers::CODEX_PROVIDER.to_string(),
            AuthProviderRecord::OAuth {
                access: "old-access".to_string(),
                refresh: Some("old-refresh".to_string()),
                expires: Some(chrono::Utc::now().timestamp()),
                account_id: Some("old-acct".to_string()),
            },
        );
        write_auth(&paths, &auth).unwrap();

        let credential = codex_credential_with_refresh(&paths, |refresh| {
            assert_eq!(refresh, "old-refresh");
            Ok(codex::NormalizedToken {
                access: "new-access".to_string(),
                refresh: None,
                expires: Some(chrono::Utc::now().timestamp() + 3600),
                account_id: "new-acct".to_string(),
            })
        })
        .unwrap();

        assert_eq!(credential.access, "new-access");
        assert_eq!(credential.account_id, "new-acct");
        let auth = read_auth(&paths).unwrap();
        let Some(AuthProviderRecord::OAuth {
            access,
            refresh,
            account_id,
            ..
        }) = auth.providers.get(crate::providers::CODEX_PROVIDER)
        else {
            panic!("missing codex record")
        };
        assert_eq!(access, "new-access");
        assert_eq!(refresh.as_deref(), Some("old-refresh"));
        assert_eq!(account_id.as_deref(), Some("new-acct"));
    }

    #[test]
    fn new_login_does_not_reuse_a_previous_sessions_refresh_token() {
        let temp = tempfile::TempDir::new().unwrap();
        let paths = AppPaths::from_root(temp.path().join("app"));
        for refresh in [Some("old-refresh".to_string()), None] {
            codex::persist_token(
                &paths,
                codex::NormalizedToken {
                    access: "access".into(),
                    refresh,
                    expires: Some(1),
                    account_id: "acct".into(),
                },
            )
            .unwrap();
        }
        assert!(matches!(
            read_auth(&paths).unwrap().codex_auth(),
            CodexAuth::NeedsLogin
        ));
    }

    #[test]
    fn concurrent_callers_refresh_an_incomplete_record_only_once() {
        let temp = tempfile::TempDir::new().unwrap();
        let paths = AppPaths::from_root(temp.path().join("app"));
        update_auth(&paths, |auth| {
            auth.providers.insert(
                CODEX_PROVIDER.to_string(),
                AuthProviderRecord::OAuth {
                    access: String::new(),
                    refresh: Some("old".into()),
                    expires: None,
                    account_id: None,
                },
            );
        })
        .unwrap();
        let calls = std::sync::atomic::AtomicUsize::new(0);
        std::thread::scope(|scope| {
            for _ in 0..2 {
                scope.spawn(|| {
                    let cred = codex_credential_with_refresh(&paths, |refresh| {
                        calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        assert_eq!(refresh, "old");
                        Ok(codex::NormalizedToken {
                            access: "new".into(),
                            refresh: Some("rotated".into()),
                            expires: Some(chrono::Utc::now().timestamp() + 3600),
                            account_id: "acct".into(),
                        })
                    })
                    .unwrap();
                    assert_eq!(cred.access, "new");
                });
            }
        });
        assert_eq!(calls.into_inner(), 1);
        let auth = read_auth(&paths).unwrap();
        let AuthProviderRecord::OAuth { refresh, .. } = &auth.providers[CODEX_PROVIDER];
        assert_eq!(refresh.as_deref(), Some("rotated"));
    }

    #[test]
    fn logout_removes_provider_record() {
        let temp = tempfile::TempDir::new().unwrap();
        let paths = AppPaths::from_root(temp.path().join("app"));
        let mut auth = Auth::default();
        auth.providers.insert(
            crate::providers::CODEX_PROVIDER.to_string(),
            AuthProviderRecord::OAuth {
                access: "access".to_string(),
                refresh: Some("refresh".to_string()),
                expires: Some(1),
                account_id: Some("acct".to_string()),
            },
        );
        write_auth(&paths, &auth).unwrap();

        assert!(logout_provider(&paths, crate::providers::CODEX_PROVIDER).unwrap());
        assert!(
            !read_auth(&paths)
                .unwrap()
                .providers
                .contains_key(crate::providers::CODEX_PROVIDER)
        );
    }
}
