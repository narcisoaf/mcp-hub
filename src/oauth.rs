//! OAuth credentials for one upstream, persisted in the keyring.
//!
//! rmcp runs the OAuth flow (discovery, registration, PKCE, refresh); this only
//! stores its results, as JSON under `<server>:oauth`.

use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use rmcp::transport::auth::{
    AuthError, CredentialRefreshGuard, CredentialStore, StoredCredentials,
};
use tokio::sync::Mutex;

use crate::config::{Endpoint, ServerConfig};
use crate::secrets::SecretStore;

/// What a running hub keeps about one server's OAuth credentials, across its connections.
#[derive(Default)]
pub struct OAuthState {
    /// Taken for the whole of a refresh, so that two connections do not both spend the
    /// same refresh token (servers that rotate them would sign the hub out).
    refresh_lock: Arc<Mutex<()>>,
    /// Credentials a refresh got that could not be saved: kept here, used, and saved again
    /// at the next chance. Losing them would lose a rotated refresh token.
    unsaved: std::sync::Mutex<Option<StoredCredentials>>,
    /// When the credentials the server turned down (`invalid_grant`) were received: the
    /// login is over until new ones come.
    rejected: std::sync::Mutex<Option<Option<u64>>>,
}

impl OAuthState {
    /// Whether the stored credentials, received at `received_at`, are the ones the server
    /// turned down.
    pub fn rejected(&self, received_at: Option<u64>) -> bool {
        *self.rejected.lock().unwrap() == Some(received_at)
    }
}

pub struct KeyringCredentialStore {
    store: SecretStore,
    key: String,
    state: Arc<OAuthState>,
}

fn store_err(e: anyhow::Error) -> AuthError {
    AuthError::CredentialStoreError(format!("{e:#}"))
}

impl KeyringCredentialStore {
    pub fn new(store: SecretStore, server: &str) -> Self {
        Self::with_state(store, server, Arc::default())
    }

    /// One of the stores of a server's connections, which share `state`.
    pub fn with_state(store: SecretStore, server: &str, state: Arc<OAuthState>) -> Self {
        Self {
            store,
            key: format!("{server}:oauth"),
            state,
        }
    }
}

#[async_trait]
impl CredentialStore for KeyringCredentialStore {
    async fn load(&self) -> Result<Option<StoredCredentials>, AuthError> {
        let stored: Option<StoredCredentials> =
            self.store.get_json(&self.key).await.map_err(store_err)?;
        let unsaved = self.state.unsaved.lock().unwrap().clone();
        let Some(unsaved) = unsaved else {
            return Ok(stored);
        };
        // A login since (`mcp-hub login`, in another process) wins over what is kept here, and
        // so does a logout: nothing stored any more. Kept credentials only ever replace ones
        // that were stored when they came.
        let newer = stored.as_ref().is_none_or(|stored| {
            stored.token_received_at.unwrap_or(0) > unsaved.token_received_at.unwrap_or(0)
        });
        if newer {
            *self.state.unsaved.lock().unwrap() = None;
            return Ok(stored);
        }
        if self.store.set_json(&self.key, &unsaved).await.is_ok() {
            tracing::info!(
                "[{}] saved the credentials it could not save before",
                self.key
            );
            *self.state.unsaved.lock().unwrap() = None;
        }
        Ok(Some(unsaved))
    }

    async fn save(&self, credentials: StoredCredentials) -> Result<(), AuthError> {
        *self.state.rejected.lock().unwrap() = None;
        match self.store.set_json(&self.key, &credentials).await {
            Ok(()) => {
                *self.state.unsaved.lock().unwrap() = None;
                Ok(())
            }
            // New tokens are good whether or not they are saved: use them, save them later.
            Err(e) if credentials.token_response.is_some() => {
                tracing::warn!(
                    "[{}] could not save new credentials, keeping them in memory: {e:#}",
                    self.key
                );
                *self.state.unsaved.lock().unwrap() = Some(credentials);
                Ok(())
            }
            Err(e) => Err(store_err(e)),
        }
    }

    async fn clear(&self) -> Result<(), AuthError> {
        *self.state.unsaved.lock().unwrap() = None;
        self.store.delete(&self.key).await.map_err(store_err)
    }

    async fn acquire_refresh_guard(&self) -> Result<Option<CredentialRefreshGuard>, AuthError> {
        let guard = self.state.refresh_lock.clone().lock_owned().await;
        Ok(Some(CredentialRefreshGuard::new(guard)))
    }

    /// The server turned the refresh token down: only a new login helps. The credentials stay,
    /// as their client registration is still good for that login.
    async fn on_refresh_token_rejected(
        &self,
        credentials: &StoredCredentials,
    ) -> Result<(), AuthError> {
        tracing::warn!("[{}] the server turned down the refresh token", self.key);
        *self.state.unsaved.lock().unwrap() = None;
        *self.state.rejected.lock().unwrap() = Some(credentials.token_received_at);
        Ok(())
    }
}

/// Seconds since 1970, as rmcp keeps when credentials were received.
pub fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// How long to wait before refreshing `credentials` ahead of time: until 5 minutes before
/// they expire, or half their life for short-lived ones, and at least `min`. `None` for
/// credentials that cannot be refreshed or do not say when they expire.
pub fn refresh_in(credentials: &StoredCredentials, now: u64, min: Duration) -> Option<Duration> {
    // Read as JSON: the token type's own accessors take a crate of its own.
    let token = serde_json::to_value(credentials.token_response.as_ref()?).ok()?;
    token.get("refresh_token")?.as_str()?;
    let lifetime = token.get("expires_in")?.as_u64()?;
    let received = credentials.token_received_at?;
    let at = received + lifetime.saturating_sub(300).max(lifetime / 2);
    Some(Duration::from_secs(at.saturating_sub(now)).max(min))
}

/// Keyring entry holding the value of `var`, one of a command server's `secretEnv`.
pub fn secret_env_key(server: &str, var: &str) -> String {
    format!("{server}:env:{}", var.to_ascii_lowercase())
}

/// Every keyring entry that holds credentials for `server`.
pub fn credential_keys(server: &ServerConfig) -> Vec<String> {
    let name = &server.name;
    let mut keys = vec![format!("{name}:oauth"), format!("{name}:bearer")];
    if let Endpoint::Stdio(stdio) = &server.endpoint {
        keys.extend(stdio.secret_env.iter().map(|var| secret_env_key(name, var)));
    }
    keys
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[tokio::test]
    async fn round_trip() {
        let store = SecretStore::memory();
        let s = KeyringCredentialStore::new(store.clone(), "s");
        assert!(s.load().await.unwrap().is_none());
        s.save(StoredCredentials::new(
            "client".into(),
            None,
            vec!["a".into()],
            Some(1),
        ))
        .await
        .unwrap();
        assert!(store.get("s:oauth").await.unwrap().is_some());
        let creds = s.load().await.unwrap().unwrap();
        assert_eq!(
            (creds.client_id.as_str(), creds.granted_scopes.as_slice()),
            ("client", ["a".to_owned()].as_slice())
        );
        s.clear().await.unwrap();
        assert!(s.load().await.unwrap().is_none());
    }

    fn credentials(lifetime: Option<u64>, refresh: bool, received: u64) -> StoredCredentials {
        let mut token = json!({"access_token": "a", "token_type": "Bearer"});
        if let Some(secs) = lifetime {
            token["expires_in"] = json!(secs);
        }
        if refresh {
            token["refresh_token"] = json!("r");
        }
        StoredCredentials::new(
            "client".into(),
            Some(serde_json::from_value(token).unwrap()),
            Vec::new(),
            Some(received),
        )
    }

    #[test]
    fn refreshes_ahead_of_time() {
        let min = Duration::from_secs(60);
        let at = |c: &StoredCredentials, now| refresh_in(c, now, min).map(|d| d.as_secs());
        // An hour: 5 minutes before it ends.
        assert_eq!(at(&credentials(Some(3600), true, 1000), 1000), Some(3300));
        assert_eq!(at(&credentials(Some(3600), true, 1000), 4000), Some(300));
        // Overdue, or about to be: soon, but not in a loop.
        assert_eq!(at(&credentials(Some(3600), true, 1000), 9000), Some(60));
        // Short-lived: halfway.
        assert_eq!(at(&credentials(Some(400), true, 1000), 1000), Some(200));
        assert_eq!(at(&credentials(Some(3600), false, 1000), 1000), None);
        assert_eq!(at(&credentials(None, true, 1000), 1000), None);
    }

    #[tokio::test]
    async fn keeps_new_credentials_it_cannot_save() {
        let store = SecretStore::memory();
        let state = Arc::new(OAuthState::default());
        let s = KeyringCredentialStore::with_state(store.clone(), "s", state.clone());
        s.save(credentials(Some(3600), true, 10)).await.unwrap();
        store.fail_writes(true);
        // Saving fails, but the new credentials are used all the same.
        s.save(credentials(Some(3600), true, 20)).await.unwrap();
        assert_eq!(s.load().await.unwrap().unwrap().token_received_at, Some(20));
        let stored: StoredCredentials = store.get_json("s:oauth").await.unwrap().unwrap();
        assert_eq!(stored.token_received_at, Some(10));
        // Once the store works again, they are saved.
        store.fail_writes(false);
        assert_eq!(s.load().await.unwrap().unwrap().token_received_at, Some(20));
        let stored: StoredCredentials = store.get_json("s:oauth").await.unwrap().unwrap();
        assert_eq!(stored.token_received_at, Some(20));
        assert!(state.unsaved.lock().unwrap().is_none());

        // A login made since wins over what was kept.
        store.fail_writes(true);
        s.save(credentials(Some(3600), true, 30)).await.unwrap();
        store.fail_writes(false);
        store
            .set_json("s:oauth", &credentials(Some(3600), true, 40))
            .await
            .unwrap();
        assert_eq!(s.load().await.unwrap().unwrap().token_received_at, Some(40));

        // A logout made since (nothing stored) wins over what was kept too.
        store.fail_writes(true);
        s.save(credentials(Some(3600), true, 45)).await.unwrap();
        store.fail_writes(false);
        store.delete("s:oauth").await.unwrap();
        assert!(s.load().await.unwrap().is_none());
        assert!(state.unsaved.lock().unwrap().is_none());

        // Turned down: the login is over until new credentials come.
        let old = credentials(Some(3600), true, 40);
        s.on_refresh_token_rejected(&old).await.unwrap();
        assert!(state.rejected(Some(40)) && !state.rejected(Some(50)));
        s.save(credentials(Some(3600), true, 50)).await.unwrap();
        assert!(!state.rejected(Some(40)));
    }
}
