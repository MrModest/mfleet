//! OAuth for MCP connectors, built on rmcp's client: login with PKCE, and a
//! token store that rmcp reads and refreshes through.
//!
//! Tokens live in one sops-encrypted file in the state directory, keyed by
//! connector name, together with the authorization server metadata found at
//! login, so a call needs no discovery requests.

use std::{
    error::Error,
    fmt,
    fs::File,
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, anyhow, bail};
use http::{HeaderValue, header::AUTHORIZATION};
use mfleet_secrets::EncryptedFile;
use rmcp::transport::auth::{
    AuthError, AuthorizationCallback, AuthorizationManager, AuthorizationMetadata,
    AuthorizationRequest, AuthorizationSession, CredentialRefreshGuard, CredentialStore,
    OAuthClientConfig, StoredCredentials,
};
use serde_json::{Map, Value, json};
use url::Url;

use crate::{Endpoint, mcp::Redactor};

/// The token file in the state directory.
pub const TOKENS_FILE: &str = "tokens.sops.yml";

/// The connector has no usable tokens: none were stored, or the authorization
/// server rejected the refresh token. The user has to log in again.
#[derive(Debug)]
pub struct LoginRequired;

impl fmt::Display for LoginRequired {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("authorization required")
    }
}

impl Error for LoginRequired {}

#[derive(Debug, PartialEq)]
pub enum LoginState {
    LoggedIn,
    /// The access token expired, but a refresh token can renew it.
    Refreshable,
    LoginRequired,
}

/// One connector's entry in the shared token file. Cloning shares the state,
/// which rmcp needs because it takes the store by value.
#[derive(Clone)]
pub struct TokenStore {
    inner: Arc<Inner>,
}

struct Inner {
    file: EncryptedFile,
    name: String,
    recipients: Vec<String>,
    /// The decrypted file as last read or written by this process.
    cache: Mutex<Option<Value>>,
    /// Metadata found by a login, saved with the credentials it produces.
    metadata: Mutex<Option<Value>>,
    /// Whether rmcp holds the refresh lock, so saving must not take it again.
    locked: AtomicBool,
    /// Every token loaded or saved, so callers can redact them.
    tokens: Mutex<Vec<String>>,
}

impl TokenStore {
    /// `recipients` are the age recipients new versions of the file are
    /// encrypted for.
    pub fn new(state_dir: &Path, name: &str, recipients: Vec<String>) -> Self {
        Self {
            inner: Arc::new(Inner {
                file: EncryptedFile::new(state_dir.join(TOKENS_FILE)),
                name: name.to_owned(),
                recipients,
                cache: Mutex::new(None),
                metadata: Mutex::new(None),
                locked: AtomicBool::new(false),
                tokens: Mutex::new(Vec::new()),
            }),
        }
    }

    pub fn state(&self) -> Result<LoginState> {
        Ok(match self.entry()? {
            Some(entry) => state_of(&entry["credentials"], now()),
            None => LoginState::LoginRequired,
        })
    }

    /// Deletes this connector's tokens; returns whether there were any.
    pub fn logout(&self) -> Result<bool> {
        let mut removed = false;
        self.update(|connectors| removed = connectors.remove(&self.inner.name).is_some())?;
        Ok(removed)
    }

    fn tokens(&self) -> Vec<String> {
        self.inner.tokens.lock().unwrap().clone()
    }

    fn read(&self) -> Result<Value> {
        let mut cache = self.inner.cache.lock().unwrap();
        if let Some(value) = cache.as_ref() {
            return Ok(value.clone());
        }
        let value = self.inner.file.read()?.unwrap_or_else(|| json!({}));
        *cache = Some(value.clone());
        Ok(value)
    }

    fn entry(&self) -> Result<Option<Value>> {
        let file = self.read()?;
        Ok(file
            .get("connectors")
            .and_then(|connectors| connectors.get(&self.inner.name))
            .cloned())
    }

    /// Changes the `connectors` map under the file lock, so a process
    /// writing another connector's tokens at the same time loses nothing.
    fn update(&self, change: impl FnOnce(&mut Map<String, Value>)) -> Result<()> {
        let _lock = self.lock_unless_held()?;
        let mut file = self.read()?;
        let file_map = file
            .as_object_mut()
            .with_context(|| format!("{} is not a map", self.inner.file.path().display()))?;
        let connectors = file_map
            .entry("connectors")
            .or_insert_with(|| json!({}))
            .as_object_mut()
            .with_context(|| {
                format!(
                    "connectors in {} is not a map",
                    self.inner.file.path().display()
                )
            })?;
        change(connectors);
        self.inner.file.write(&file, &self.inner.recipients)?;
        *self.inner.cache.lock().unwrap() = Some(file);
        Ok(())
    }

    /// Takes the file lock and drops the cache, so the next read sees what
    /// other processes wrote. Returns None while rmcp already holds the lock.
    fn lock_unless_held(&self) -> Result<Option<File>> {
        if self.inner.locked.load(Ordering::SeqCst) {
            return Ok(None);
        }
        let lock = self.inner.file.lock()?;
        *self.inner.cache.lock().unwrap() = None;
        Ok(Some(lock))
    }

    fn remember_tokens(&self, credentials: &Value) {
        let response = &credentials["token_response"];
        let mut tokens = self.inner.tokens.lock().unwrap();
        for key in ["access_token", "refresh_token"] {
            if let Some(token) = response[key].as_str()
                && !tokens.iter().any(|known| known == token)
            {
                tokens.push(token.to_owned());
            }
        }
    }
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs())
}

/// Reads the state from stored credentials as rmcp serializes them.
fn state_of(credentials: &Value, now: u64) -> LoginState {
    let response = &credentials["token_response"];
    if response["access_token"].as_str().is_none() {
        return LoginState::LoginRequired;
    }
    let expires_at = response["expires_in"]
        .as_u64()
        .zip(credentials["token_received_at"].as_u64())
        .map(|(expires_in, received_at)| received_at.saturating_add(expires_in));
    match expires_at {
        Some(expires_at) if now >= expires_at => {
            if response["refresh_token"].as_str().is_some() {
                LoginState::Refreshable
            } else {
                LoginState::LoginRequired
            }
        }
        // Without an expiry the token counts as valid until the server says otherwise.
        _ => LoginState::LoggedIn,
    }
}

fn store_error(error: anyhow::Error) -> AuthError {
    AuthError::CredentialStoreError(format!("{error:#}"))
}

/// Clears the lock flag when rmcp releases the refresh lock.
struct HeldLock {
    _lock: File,
    store: TokenStore,
}

impl Drop for HeldLock {
    fn drop(&mut self) {
        self.store.inner.locked.store(false, Ordering::SeqCst);
    }
}

#[async_trait::async_trait]
impl CredentialStore for TokenStore {
    async fn load(&self) -> Result<Option<StoredCredentials>, AuthError> {
        let Some(entry) = self.entry().map_err(store_error)? else {
            return Ok(None);
        };
        let credentials = &entry["credentials"];
        self.remember_tokens(credentials);
        serde_json::from_value(credentials.clone())
            .map(Some)
            .map_err(|error| store_error(anyhow!("stored OAuth credentials are invalid: {error}")))
    }

    async fn save(&self, credentials: StoredCredentials) -> Result<(), AuthError> {
        let credentials = serde_json::to_value(&credentials)
            .map_err(|error| store_error(anyhow!("could not store credentials: {error}")))?;
        self.remember_tokens(&credentials);
        let metadata = self.inner.metadata.lock().unwrap().clone();
        self.update(|connectors| {
            let metadata = metadata
                .or_else(|| {
                    connectors
                        .get(&self.inner.name)
                        .map(|entry| entry["metadata"].clone())
                })
                .unwrap_or(Value::Null);
            connectors.insert(
                self.inner.name.clone(),
                json!({"metadata": metadata, "credentials": credentials}),
            );
        })
        .map_err(store_error)
    }

    async fn clear(&self) -> Result<(), AuthError> {
        self.logout().map(drop).map_err(store_error)
    }

    /// A rejected refresh token is useless, so `show` should say login required.
    async fn on_refresh_token_rejected(&self, _: &StoredCredentials) -> Result<(), AuthError> {
        self.clear().await
    }

    async fn acquire_refresh_guard(&self) -> Result<Option<CredentialRefreshGuard>, AuthError> {
        let lock = self.lock_unless_held().map_err(store_error)?;
        let Some(lock) = lock else {
            return Ok(None);
        };
        self.inner.locked.store(true, Ordering::SeqCst);
        Ok(Some(CredentialRefreshGuard::new(HeldLock {
            _lock: lock,
            store: self.clone(),
        })))
    }
}

/// Adds a current access token to the endpoint's headers, refreshing it when
/// it has expired, and adds the tokens to the values that get redacted.
/// Fails with [`LoginRequired`] when there is no usable token.
pub async fn authorize(endpoint: &mut Endpoint, store: &TokenStore) -> Result<()> {
    let result = access_token(endpoint, store).await;
    endpoint.secrets.extend(store.tokens());
    let token = result.map_err(|error| Redactor::new(&endpoint.secrets).error(error))?;
    let mut value = HeaderValue::try_from(format!("Bearer {token}"))
        .map_err(|_| anyhow!("the OAuth access token is not a valid header value"))?;
    value.set_sensitive(true);
    endpoint.headers.insert(AUTHORIZATION, value);
    Ok(())
}

async fn access_token(endpoint: &Endpoint, store: &TokenStore) -> Result<String> {
    let Some(entry) = store.entry()? else {
        return Err(LoginRequired.into());
    };
    let metadata: AuthorizationMetadata = serde_json::from_value(entry["metadata"].clone())
        .context("stored OAuth metadata is invalid")?;
    let mut manager = AuthorizationManager::new(endpoint.url.as_str()).await?;
    manager.set_metadata(metadata);
    manager.set_credential_store(store.clone());
    if !manager.initialize_from_store().await? {
        return Err(LoginRequired.into());
    }
    // The store keeps the client ID only, so a client secret comes from the file.
    if let Some(client) = &endpoint.oauth
        && let (Some(client_id), Some(secret)) = (&client.client_id, &client.client_secret)
    {
        manager.configure_client(
            OAuthClientConfig::new(client_id, endpoint.url.as_str()).with_client_secret(secret),
        )?;
    }
    match manager.get_access_token().await {
        Ok(token) => Ok(token),
        Err(AuthError::AuthorizationRequired) => Err(LoginRequired.into()),
        Err(error) => Err(anyhow!(error).context("could not refresh the OAuth access token")),
    }
}

/// A login in progress: the user visits [`Login::url`], and the authorization
/// server redirects back with a code that [`Login::finish`] exchanges for tokens.
pub struct Login {
    session: AuthorizationSession,
    redactor: Redactor,
}

impl Login {
    /// Discovers the authorization server, registers mfleet as a client unless
    /// the connector names one, and builds the authorization URL with PKCE.
    pub async fn start(
        endpoint: &Endpoint,
        store: &TokenStore,
        redirect_uri: &str,
    ) -> Result<Self> {
        let redactor = Redactor::new(&endpoint.secrets);
        match Self::start_session(endpoint, store, redirect_uri).await {
            Ok(session) => Ok(Self { session, redactor }),
            Err(error) => Err(redactor.error(error)),
        }
    }

    async fn start_session(
        endpoint: &Endpoint,
        store: &TokenStore,
        redirect_uri: &str,
    ) -> Result<AuthorizationSession> {
        let mut manager = AuthorizationManager::new(endpoint.url.as_str()).await?;
        let metadata = manager
            .resolve_metadata()
            .await
            .context("could not discover the authorization server")?
            .metadata;
        *store.inner.metadata.lock().unwrap() = Some(serde_json::to_value(&metadata)?);
        manager.set_metadata(metadata);
        manager.set_credential_store(store.clone());
        let mut request = AuthorizationRequest::new(redirect_uri).with_client_name("mfleet");
        if let Some(client) = &endpoint.oauth
            && let Some(client_id) = &client.client_id
        {
            request = request.with_preregistered_client(client_id);
            if let Some(secret) = &client.client_secret {
                request = request.with_client_secret(secret);
            }
        }
        AuthorizationSession::new(manager, request)
            .await
            .map_err(|(_, error)| anyhow!(error))
    }

    pub fn url(&self) -> &str {
        self.session.get_authorization_url()
    }

    /// Exchanges the code in the redirect URL for tokens and stores them.
    pub async fn finish(self, redirect_url: &str) -> Result<()> {
        let result = async {
            let callback = parse_redirect(redirect_url)?;
            self.session
                .handle_callback_with_issuer(
                    &callback.code,
                    &callback.csrf_token,
                    callback.issuer.as_deref(),
                )
                .await
                .context("could not exchange the authorization code for tokens")?;
            Ok(())
        }
        .await;
        result.map_err(|error| self.redactor.error(error))
    }
}

/// Parses the URL the authorization server redirected to, reporting an
/// `error` it sent instead of a code.
pub fn parse_redirect(redirect_url: &str) -> Result<AuthorizationCallback> {
    let url = Url::parse(redirect_url.trim()).context("not a URL")?;
    if let Some((_, error)) = url.query_pairs().find(|(key, _)| key == "error") {
        let description = url
            .query_pairs()
            .find(|(key, _)| key == "error_description")
            .map(|(_, text)| format!(": {text}"))
            .unwrap_or_default();
        bail!("the authorization server refused the login ({error}{description})");
    }
    Ok(AuthorizationCallback::from_redirect_url(url.as_str())?)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn credentials(response: Value, received_at: u64) -> Value {
        json!({"client_id": "c", "token_response": response, "token_received_at": received_at})
    }

    #[test]
    fn state_follows_expiry_and_refresh_token() {
        let valid = json!({"access_token": "a", "token_type": "bearer", "expires_in": 60});
        assert_eq!(
            state_of(&credentials(valid.clone(), 1000), 1059),
            LoginState::LoggedIn
        );
        assert_eq!(
            state_of(&credentials(valid, 1000), 1060),
            LoginState::LoginRequired
        );
        let refreshable = json!({"access_token": "a", "token_type": "bearer", "expires_in": 60, "refresh_token": "r"});
        assert_eq!(
            state_of(&credentials(refreshable, 1000), 1060),
            LoginState::Refreshable
        );
        let no_expiry = json!({"access_token": "a", "token_type": "bearer"});
        assert_eq!(
            state_of(&credentials(no_expiry, 1000), u64::MAX),
            LoginState::LoggedIn
        );
        assert_eq!(
            state_of(&credentials(Value::Null, 0), 0),
            LoginState::LoginRequired
        );
    }

    #[test]
    fn redirect_errors_are_reported() {
        let error = parse_redirect(
            "http://127.0.0.1:1/callback?error=access_denied&error_description=No+thanks",
        )
        .unwrap_err();
        assert_eq!(
            error.to_string(),
            "the authorization server refused the login (access_denied: No thanks)"
        );
        let callback = parse_redirect(" http://127.0.0.1:1/callback?code=c&state=s\n").unwrap();
        assert_eq!(
            (callback.code.as_str(), callback.csrf_token.as_str()),
            ("c", "s")
        );
        assert!(parse_redirect("http://127.0.0.1:1/callback?state=s").is_err());
        assert!(parse_redirect("code=c").is_err());
    }

    #[test]
    fn remembers_each_token_once() {
        let store = TokenStore::new(Path::new("/nonexistent"), "x", Vec::new());
        let credentials = credentials(
            json!({"access_token": "a", "refresh_token": "r", "token_type": "bearer"}),
            0,
        );
        store.remember_tokens(&credentials);
        store.remember_tokens(&credentials);
        assert_eq!(store.tokens(), ["a", "r"]);
    }
}
