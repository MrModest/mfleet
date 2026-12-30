//! OAuth for MCP connectors, built on rmcp's client: login with PKCE, and a
//! token store that rmcp reads and refreshes through.
//!
//! Tokens live in one sops-encrypted file in the state directory, keyed by
//! connector name. Each entry records the resource URL it was granted for and
//! the authorization server metadata found at login, so a call needs no
//! discovery requests, and a token is never sent to a URL it was not issued for.

use std::{
    error::Error,
    fmt,
    fs::File,
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, anyhow, bail, ensure};
use http::{HeaderValue, header::AUTHORIZATION};
use mfleet_secrets::EncryptedFile;
use rmcp::transport::auth::{
    AuthError, AuthorizationCallback, AuthorizationManager, AuthorizationMetadata,
    AuthorizationRequest, AuthorizationSession, CredentialRefreshGuard, CredentialStore,
    InMemoryStateStore, OAuthClientConfig, StateStore, StoredCredentials,
};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use tokio::time::{sleep, timeout};
use url::{Host, Url, form_urlencoded};

use crate::{HttpEndpoint, mcp::Redactor};

/// The token file in the state directory.
pub const TOKENS_FILE: &str = "tokens.sops.yml";

/// Limits a token refresh, which holds the token file's lock and so keeps
/// every other OAuth connector waiting.
const REFRESH_TIMEOUT: Duration = Duration::from_secs(15);
const LOCK_POLL_INTERVAL: Duration = Duration::from_millis(20);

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
    /// The access token expired or expires soon, and a refresh token can renew it.
    Refreshable,
    LoginRequired,
}

/// Whether OAuth may use this URL: HTTPS, or plain HTTP to this host only.
pub(crate) fn is_secure(url: &Url) -> bool {
    match (url.scheme(), url.host()) {
        ("https", _) => true,
        ("http", Some(Host::Ipv4(ip))) => ip.is_loopback(),
        ("http", Some(Host::Ipv6(ip))) => ip.is_loopback(),
        ("http", Some(Host::Domain(domain))) => domain == "localhost",
        _ => false,
    }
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
    /// The resource URL tokens must have been granted for.
    resource: String,
    recipients: Vec<String>,
    /// The decrypted file as last read or written by this process.
    cache: Mutex<Option<Value>>,
    /// Metadata found by a login, saved with the credentials it produces.
    metadata: Mutex<Option<Value>>,
    /// Whether a refresh holds the file lock, so saving must not take it again.
    locked: AtomicBool,
    /// Every token loaded or saved, so callers can redact them.
    tokens: Mutex<Vec<String>>,
}

impl TokenStore {
    /// `resource` is the connector's resolved URL; a stored login for any
    /// other URL counts as no login. `recipients` are the age recipients new
    /// versions of the file are encrypted for.
    pub fn new(state_dir: &Path, name: &str, resource: &Url, recipients: Vec<String>) -> Self {
        Self {
            inner: Arc::new(Inner {
                file: EncryptedFile::new(state_dir.join(TOKENS_FILE)),
                name: name.to_owned(),
                resource: resource.to_string(),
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
            Some(entry) => state_of(&entry.credentials()?, now()),
            None => LoginState::LoginRequired,
        })
    }

    /// Deletes this connector's tokens; returns whether there were any.
    /// Waits for the file lock by blocking the thread, so not for async code.
    pub fn logout(&self) -> Result<bool> {
        let _lock = self.inner.file.lock()?;
        self.drop_cache();
        self.remove()
    }

    /// Like `update`, for a caller that holds the file lock.
    fn remove(&self) -> Result<bool> {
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

    /// This connector's entry, if it was granted for the same resource.
    fn entry(&self) -> Result<Option<Entry>> {
        let file = self.read()?;
        let entry = file
            .get("connectors")
            .and_then(|connectors| connectors.get(&self.inner.name))
            .filter(|entry| entry["resource"].as_str() == Some(self.inner.resource.as_str()));
        Ok(entry.map(|entry| Entry(entry.clone())))
    }

    /// Changes the `connectors` map. The caller holds the file lock, so a
    /// process writing another connector's tokens at the same time loses nothing.
    fn update(&self, change: impl FnOnce(&mut Map<String, Value>)) -> Result<()> {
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
    /// other processes wrote. Returns None while a refresh already holds the
    /// lock. Waiting yields to other tasks, one of which may be the holder.
    async fn lock_unless_held(&self) -> Result<Option<File>> {
        if self.inner.locked.load(Ordering::SeqCst) {
            return Ok(None);
        }
        let lock = loop {
            if let Some(lock) = self.inner.file.try_lock()? {
                break lock;
            }
            sleep(LOCK_POLL_INTERVAL).await;
        };
        self.drop_cache();
        Ok(Some(lock))
    }

    fn drop_cache(&self) {
        *self.inner.cache.lock().unwrap() = None;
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

/// A stored entry: `resource`, `metadata`, and rmcp's `credentials`.
struct Entry(Value);

impl Entry {
    fn credentials(&self) -> Result<Credentials> {
        serde_json::from_value(self.0["credentials"].clone())
            .map_err(|error| anyhow!("stored OAuth credentials are invalid: {error}"))
    }
}

/// The fields of rmcp's `StoredCredentials` that decide the login state.
#[derive(Deserialize)]
struct Credentials {
    token_response: Option<Tokens>,
    token_received_at: Option<u64>,
}

#[derive(Deserialize)]
struct Tokens {
    access_token: String,
    refresh_token: Option<String>,
    expires_in: Option<u64>,
}

/// Refresh this many seconds before expiry, or after half the lifetime of a
/// shorter-lived token: the same window rmcp uses.
const REFRESH_WINDOW_SECS: u64 = 30;

/// The one policy for both `show` and calls. A token in its refresh window
/// is refreshed when possible and otherwise used until it expires.
fn state_of(credentials: &Credentials, now: u64) -> LoginState {
    let Some(tokens) = &credentials.token_response else {
        return LoginState::LoginRequired;
    };
    // Without an expiry the token counts as valid until the server says otherwise.
    let (Some(expires_in), Some(received_at)) = (tokens.expires_in, credentials.token_received_at)
    else {
        return LoginState::LoggedIn;
    };
    let remaining = expires_in.saturating_sub(now.saturating_sub(received_at));
    let window = REFRESH_WINDOW_SECS.min(expires_in / 2).max(1);
    if remaining >= window {
        LoginState::LoggedIn
    } else if tokens.refresh_token.is_some() {
        LoginState::Refreshable
    } else if remaining > 0 {
        LoginState::LoggedIn
    } else {
        LoginState::LoginRequired
    }
}

fn store_error(error: anyhow::Error) -> AuthError {
    AuthError::CredentialStoreError(format!("{error:#}"))
}

/// Clears the lock flag when the refresh lock is released.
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
        let credentials = &entry.0["credentials"];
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
        let _lock = self.lock_unless_held().await.map_err(store_error)?;
        self.update(|connectors| {
            let metadata = metadata
                .or_else(|| {
                    connectors
                        .get(&self.inner.name)
                        .filter(|entry| {
                            entry["resource"].as_str() == Some(self.inner.resource.as_str())
                        })
                        .map(|entry| entry["metadata"].clone())
                })
                .unwrap_or(Value::Null);
            connectors.insert(
                self.inner.name.clone(),
                json!({
                    "resource": self.inner.resource,
                    "metadata": metadata,
                    "credentials": credentials,
                }),
            );
        })
        .map_err(store_error)
    }

    async fn clear(&self) -> Result<(), AuthError> {
        let _lock = self.lock_unless_held().await.map_err(store_error)?;
        self.remove().map(drop).map_err(store_error)
    }

    /// A rejected refresh token is useless, so `show` should say login required.
    async fn on_refresh_token_rejected(&self, _: &StoredCredentials) -> Result<(), AuthError> {
        self.clear().await
    }

    async fn acquire_refresh_guard(&self) -> Result<Option<CredentialRefreshGuard>, AuthError> {
        let lock = self.lock_unless_held().await.map_err(store_error)?;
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
pub async fn authorize(endpoint: &mut HttpEndpoint, store: &TokenStore) -> Result<()> {
    let result = access_token(endpoint, store).await;
    endpoint.secrets.extend(store.tokens());
    let token = result.map_err(|error| Redactor::new(&endpoint.secrets).error(error))?;
    let mut value = HeaderValue::try_from(format!("Bearer {token}"))
        .map_err(|_| anyhow!("the OAuth access token is not a valid header value"))?;
    value.set_sensitive(true);
    endpoint.headers.insert(AUTHORIZATION, value);
    Ok(())
}

async fn access_token(endpoint: &HttpEndpoint, store: &TokenStore) -> Result<String> {
    let Some(entry) = store.entry()? else {
        return Err(LoginRequired.into());
    };
    store.remember_tokens(&entry.0["credentials"]);
    let credentials = entry.credentials()?;
    match (state_of(&credentials, now()), credentials.token_response) {
        (LoginState::LoggedIn, Some(tokens)) => return Ok(tokens.access_token),
        (LoginState::Refreshable, _) => {}
        _ => return Err(LoginRequired.into()),
    }
    // Taken here rather than by rmcp, which then skips it, so that the time
    // limit does not count the wait for another connector's refresh.
    let _guard = store
        .acquire_refresh_guard()
        .await
        .context("could not refresh the OAuth access token")?;
    // A login or another refresh may have replaced the entry during the wait.
    // A login may also have registered a new client, whose refresh token does
    // not work with the old client ID.
    let Some(entry) = store.entry()? else {
        return Err(LoginRequired.into());
    };
    store.remember_tokens(&entry.0["credentials"]);
    let credentials = entry.credentials()?;
    match (state_of(&credentials, now()), credentials.token_response) {
        (LoginState::LoggedIn, Some(tokens)) => Ok(tokens.access_token),
        (LoginState::Refreshable, _) => refresh(endpoint, store, entry).await,
        _ => Err(LoginRequired.into()),
    }
}

/// The caller holds the refresh guard.
async fn refresh(endpoint: &HttpEndpoint, store: &TokenStore, entry: Entry) -> Result<String> {
    let metadata: AuthorizationMetadata = serde_json::from_value(entry.0["metadata"].clone())
        .context("stored OAuth metadata is invalid")?;
    check_metadata(&metadata)?;
    // The manager's base URL is the `resource` it sends, so it must be the
    // resource the grant was for; the entry is only used when they match.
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
    if let Some(scopes) = &endpoint
        .config
        .auth
        .as_ref()
        .and_then(|auth| auth.scopes.as_ref())
    {
        manager.set_refresh_scopes(scopes.iter().cloned());
    }
    match timeout(REFRESH_TIMEOUT, manager.refresh_token()).await {
        Ok(Ok(_)) => {}
        Ok(Err(AuthError::AuthorizationRequired | AuthError::TokenRefreshRejected(_))) => {
            return Err(LoginRequired.into());
        }
        Ok(Err(error)) => {
            return Err(anyhow!(error).context("could not refresh the OAuth access token"));
        }
        Err(_) => bail!(
            "could not refresh the OAuth access token: the authorization server did not answer within {} seconds",
            REFRESH_TIMEOUT.as_secs()
        ),
    }
    // The refresh saved the new tokens, which the store has cached.
    let tokens = store
        .entry()?
        .context("the refreshed OAuth tokens were not stored")?
        .credentials()?
        .token_response
        .context("the refreshed OAuth tokens were not stored")?;
    Ok(tokens.access_token)
}

/// Refuses an authorization server that does not advertise PKCE with S256,
/// or whose endpoints would carry codes, tokens or secrets in cleartext.
fn check_metadata(metadata: &AuthorizationMetadata) -> Result<()> {
    let s256 = metadata
        .code_challenge_methods_supported
        .as_ref()
        .is_some_and(|methods| methods.iter().any(|method| method == "S256"));
    ensure!(
        s256,
        "the authorization server does not advertise PKCE with S256, which mfleet requires"
    );
    let endpoints = [
        Some(&metadata.authorization_endpoint),
        Some(&metadata.token_endpoint),
        metadata.registration_endpoint.as_ref(),
    ];
    for endpoint in endpoints.into_iter().flatten() {
        let url = Url::parse(endpoint)
            .with_context(|| format!("invalid authorization server endpoint {endpoint}"))?;
        ensure!(
            is_secure(&url),
            "the authorization server endpoint {endpoint} does not use HTTPS"
        );
    }
    Ok(())
}

/// A login in progress: the user visits [`Login::url`], and the authorization
/// server redirects back to the redirect URI. [`Login::accept`] checks a
/// candidate redirect, and [`Login::finish`] exchanges its code for tokens.
pub struct Login {
    session: AuthorizationSession,
    /// What errors must not show: the connector's secrets and the PKCE verifier.
    secrets: Vec<String>,
    expected: ExpectedRedirect,
}

/// What a redirect must match to belong to a login. It holds no credential,
/// so a gateway's client can check redirects before it sends one.
pub struct ExpectedRedirect {
    uri: Url,
    state: String,
    issuer: Option<String>,
}

impl ExpectedRedirect {
    /// For the login at `authorization_url`, which redirects to `port` on the
    /// loopback address of the browser's host.
    pub fn new(authorization_url: &Url, port: u16, issuer: Option<String>) -> Result<Self> {
        Ok(Self {
            uri: redirect_uri(port)?,
            state: query(authorization_url, "state")
                .context("the authorization URL has no state")?,
            issuer,
        })
    }

    /// Accepts `candidate` only when it is a redirect for this login: the
    /// redirect URI with this login's `state`, and the expected `iss` if it
    /// has one. A refusal is accepted only under the same checks.
    pub fn accept(&self, candidate: &str) -> Result<Redirect> {
        check_redirect(candidate, &self.uri, &self.state, self.issuer.as_deref())
    }
}

fn redirect_uri(port: u16) -> Result<Url> {
    Ok(Url::parse(&format!("http://127.0.0.1:{port}/callback"))?)
}

/// A redirect that [`Login::accept`] verified belongs to this login.
pub enum Redirect {
    Code(AuthorizationCallback),
    /// The authorization server refused, with this message.
    Refused(String),
}

impl Login {
    /// Discovers the authorization server, checks it, registers mfleet as a
    /// client unless the connector names one, and builds the authorization
    /// URL with PKCE. The browser is redirected to the loopback `port`.
    ///
    /// The login keeps an HTTP client, so [`Login::finish`] must run on the
    /// same runtime, or at least while that runtime is still being driven.
    pub async fn start(endpoint: &HttpEndpoint, store: &TokenStore, port: u16) -> Result<Self> {
        Self::start_session(endpoint, store, port)
            .await
            .map_err(|error| Redactor::new(&endpoint.secrets).error(error))
    }

    async fn start_session(endpoint: &HttpEndpoint, store: &TokenStore, port: u16) -> Result<Self> {
        ensure!(
            is_secure(&endpoint.url),
            "OAuth needs an HTTPS URL, not {}",
            endpoint.url
        );
        let mut manager = AuthorizationManager::new(endpoint.url.as_str()).await?;
        let metadata = manager
            .resolve_metadata()
            .await
            .context("could not discover the authorization server")?
            .metadata;
        check_metadata(&metadata)?;
        let issuer = metadata.issuer.clone();
        *store.inner.metadata.lock().unwrap() = Some(serde_json::to_value(&metadata)?);
        manager.set_metadata(metadata);

        // rmcp keeps the discovered resource to itself but puts it in every
        // authorization URL, so a throwaway URL shows it before registering.
        manager.configure_client_id("mfleet-resource-check")?;
        let probe = Url::parse(&manager.get_authorization_url(&[]).await?)?;
        check_resource(&probe, &endpoint.url)?;

        manager.set_credential_store(store.clone());
        // Shares its content with the clone, which shows the PKCE verifier.
        let states = InMemoryStateStore::new();
        manager.set_state_store(states.clone());
        let mut request = AuthorizationRequest::new(redirect_uri(port)?.as_str())
            .with_client_name("mfleet")
            .with_initial_scope_selection();
        if let Some(scopes) = endpoint
            .config
            .auth
            .as_ref()
            .and_then(|auth| auth.scopes.as_ref())
        {
            request = request.with_scopes(scopes.iter().cloned());
        }
        if let Some(client) = &endpoint.oauth
            && let Some(client_id) = &client.client_id
        {
            request = request.with_preregistered_client(client_id);
            if let Some(secret) = &client.client_secret {
                request = request.with_client_secret(secret);
            }
        }
        let session = AuthorizationSession::new(manager, request)
            .await
            .map_err(|(_, error)| anyhow!(error))?;
        let url = Url::parse(session.get_authorization_url())?;
        let expected = ExpectedRedirect::new(&url, port, issuer)?;
        let mut secrets = endpoint.secrets.clone();
        secrets.extend(
            states
                .load(&expected.state)
                .await?
                .map(|state| state.pkce_verifier),
        );
        Ok(Self {
            session,
            secrets,
            expected,
        })
    }

    pub fn url(&self) -> &str {
        self.session.get_authorization_url()
    }

    /// The authorization server a redirect may name.
    pub fn issuer(&self) -> Option<&str> {
        self.expected.issuer.as_deref()
    }

    /// See [`ExpectedRedirect::accept`].
    pub fn accept(&self, candidate: &str) -> Result<Redirect> {
        self.expected.accept(candidate)
    }

    /// Exchanges the code for tokens and stores them. The authorization
    /// server's answer may quote the request, so errors are redacted.
    pub async fn finish(mut self, redirect: Redirect) -> Result<()> {
        self.secrets.push(self.expected.state);
        let callback = match redirect {
            Redirect::Code(callback) => callback,
            Redirect::Refused(message) => {
                bail!(Redactor::new(&self.secrets).redact(message))
            }
        };
        self.secrets.extend([
            callback.code.clone(),
            form_urlencoded::byte_serialize(callback.code.as_bytes()).collect(),
        ]);
        self.session
            .handle_callback_with_issuer(
                &callback.code,
                &callback.csrf_token,
                callback.issuer.as_deref(),
            )
            .await
            .context("could not exchange the authorization code for tokens")
            .map(drop)
            .map_err(|error| Redactor::new(&self.secrets).error(error))
    }
}

fn check_redirect(
    candidate: &str,
    redirect_uri: &Url,
    state: &str,
    issuer: Option<&str>,
) -> Result<Redirect> {
    let url = Url::parse(candidate.trim()).context("not a URL")?;
    let base_matches = url.scheme() == redirect_uri.scheme()
        && url.host() == redirect_uri.host()
        && url.port_or_known_default() == redirect_uri.port_or_known_default()
        && url.path() == redirect_uri.path();
    ensure!(base_matches, "not the redirect address {redirect_uri}");
    ensure!(
        query(&url, "state").as_deref() == Some(state),
        "the redirect is for another login (its state does not match)"
    );
    if let (Some(received), Some(expected)) = (query(&url, "iss"), issuer) {
        ensure!(
            received == expected,
            "the redirect names another authorization server ({received})"
        );
    }
    if let Some(error) = query(&url, "error") {
        let description = query(&url, "error_description")
            .map(|text| format!(": {text}"))
            .unwrap_or_default();
        return Ok(Redirect::Refused(format!(
            "the authorization server refused the login ({error}{description})"
        )));
    }
    Ok(Redirect::Code(AuthorizationCallback::from_redirect_url(
        url.as_str(),
    )?))
}

fn query(url: &Url, key: &str) -> Option<String> {
    url.query_pairs()
        .find(|(name, _)| name == key)
        .map(|(_, value)| value.into_owned())
}

/// RFC 9728: the resource in the server's metadata, which rmcp sends as
/// `resource`, must be exactly the URL mfleet connects to.
fn check_resource(authorization_url: &Url, endpoint: &Url) -> Result<()> {
    let resource = query(authorization_url, "resource");
    ensure!(
        resource.as_deref() == Some(endpoint.as_str()),
        "the server's protected resource metadata names the resource {}, not {endpoint}",
        resource.as_deref().unwrap_or("(none)")
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state(tokens: Value, received_at: Option<u64>, now: u64) -> LoginState {
        let credentials: Credentials = serde_json::from_value(
            json!({"client_id": "c", "token_response": tokens, "token_received_at": received_at}),
        )
        .unwrap();
        state_of(&credentials, now)
    }

    #[test]
    fn refreshes_within_rmcps_window_and_keeps_valid_tokens() {
        let token = |refresh: Option<&str>, expires_in: u64| json!({"access_token": "a", "token_type": "bearer", "expires_in": expires_in, "refresh_token": refresh});
        let with_refresh = token(Some("r"), 3600);
        let without_refresh = token(None, 3600);
        use LoginState::*;
        for (tokens, now, expected) in [
            // Under 30 s before expiry the token is due for a refresh.
            (&with_refresh, 1000 + 3570, LoggedIn),
            (&with_refresh, 1000 + 3571, Refreshable),
            (&with_refresh, 1000 + 9999, Refreshable),
            // Without a refresh token it is used until it expires.
            (&without_refresh, 1000 + 3599, LoggedIn),
            (&without_refresh, 1000 + 3600, LoginRequired),
        ] {
            assert_eq!(state(tokens.clone(), Some(1000), now), expected, "{now}");
        }
        // Short-lived tokens refresh after half their lifetime.
        assert_eq!(state(token(Some("r"), 20), Some(0), 9), LoggedIn);
        assert_eq!(state(token(Some("r"), 20), Some(0), 11), Refreshable);
        assert_eq!(state(token(Some("r"), 0), Some(0), 0), Refreshable);
        // A token without an expiry stays valid; no token means no login.
        let no_expiry = json!({"access_token": "a", "token_type": "bearer"});
        assert_eq!(state(no_expiry, Some(0), u64::MAX), LoggedIn);
        assert_eq!(state(Value::Null, None, 0), LoginRequired);
    }

    #[test]
    fn only_https_or_loopback_http_is_secure() {
        for (url, secure) in [
            ("https://mcp.example.com/mcp", true),
            ("http://127.0.0.1:8080/mcp", true),
            ("http://[::1]/mcp", true),
            ("http://localhost/mcp", true),
            ("http://mcp.example.com/mcp", false),
            ("http://10.0.0.1/mcp", false),
            ("ftp://127.0.0.1/", false),
        ] {
            assert_eq!(is_secure(&Url::parse(url).unwrap()), secure, "{url}");
        }
    }

    fn metadata(methods: Option<&[&str]>, token_endpoint: &str) -> AuthorizationMetadata {
        serde_json::from_value(json!({
            "authorization_endpoint": "https://as.example.com/authorize",
            "token_endpoint": token_endpoint,
            "registration_endpoint": "https://as.example.com/register",
            "code_challenge_methods_supported": methods,
        }))
        .unwrap()
    }

    #[test]
    fn metadata_needs_s256_and_https_endpoints() {
        let token = "https://as.example.com/token";
        check_metadata(&metadata(Some(&["plain", "S256"]), token)).unwrap();
        for (metadata, expected) in [
            (metadata(None, token), "S256"),
            (metadata(Some(&["plain"]), token), "S256"),
            (
                metadata(Some(&["S256"]), "http://as.example.com/token"),
                "does not use HTTPS",
            ),
        ] {
            let error = check_metadata(&metadata).unwrap_err().to_string();
            assert!(error.contains(expected), "{error}");
        }
    }

    #[test]
    fn resource_must_match_exactly() {
        let endpoint = Url::parse("https://mcp.example.com/mcp").unwrap();
        let url = |resource: &str| {
            Url::parse_with_params("https://as.example.com/authorize", [("resource", resource)])
                .unwrap()
        };
        check_resource(&url("https://mcp.example.com/mcp"), &endpoint).unwrap();
        for resource in [
            "https://mcp.example.com/",
            "https://mcp.example.com/mcp?x=1",
            "https://mcp.example.com/mcp/",
        ] {
            assert!(
                check_resource(&url(resource), &endpoint).is_err(),
                "{resource}"
            );
        }
        let none = Url::parse("https://as.example.com/authorize").unwrap();
        assert!(check_resource(&none, &endpoint).is_err());
    }

    #[test]
    fn accepts_only_this_logins_redirect() {
        let redirect_uri = Url::parse("http://127.0.0.1:4000/callback").unwrap();
        let check = |candidate: &str| {
            check_redirect(
                candidate,
                &redirect_uri,
                "s1",
                Some("https://as.example.com"),
            )
        };
        let Redirect::Code(callback) =
            check(" http://127.0.0.1:4000/callback?code=c&state=s1\n").unwrap()
        else {
            panic!("expected a code");
        };
        assert_eq!(callback.code, "c");
        assert!(matches!(
            check("http://127.0.0.1:4000/callback?code=c&state=s1&iss=https://as.example.com"),
            Ok(Redirect::Code(_))
        ));
        let Redirect::Refused(message) = check(
            "http://127.0.0.1:4000/callback?error=access_denied&error_description=No+thanks&state=s1",
        )
        .unwrap() else {
            panic!("expected a refusal");
        };
        assert_eq!(
            message,
            "the authorization server refused the login (access_denied: No thanks)"
        );
        for (candidate, expected) in [
            ("code=c", "not a URL"),
            (
                "http://127.0.0.1:4001/callback?code=c&state=s1",
                "not the redirect address",
            ),
            (
                "http://localhost:4000/callback?code=c&state=s1",
                "not the redirect address",
            ),
            (
                "https://127.0.0.1:4000/callback?code=c&state=s1",
                "not the redirect address",
            ),
            (
                "http://127.0.0.1:4000/other?code=c&state=s1",
                "not the redirect address",
            ),
            (
                "http://127.0.0.1:4000/callback?code=c&state=s2",
                "state does not match",
            ),
            (
                "http://127.0.0.1:4000/callback?code=c",
                "state does not match",
            ),
            // A refusal must pass the same checks.
            (
                "http://127.0.0.1:4000/callback?error=access_denied",
                "state does not match",
            ),
            (
                "http://127.0.0.1:4000/callback?code=c&state=s1&iss=https://evil.example",
                "another authorization server",
            ),
            ("http://127.0.0.1:4000/callback?state=s1", "missing code"),
        ] {
            let error = match check(candidate) {
                Err(error) => error.to_string(),
                Ok(_) => panic!("{candidate} was accepted"),
            };
            assert!(error.contains(expected), "{candidate}: {error}");
        }
    }

    #[test]
    fn login_required_says_so() {
        assert_eq!(LoginRequired.to_string(), "authorization required");
    }

    #[test]
    fn expiry_is_measured_against_the_real_clock() {
        let real_now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let tokens = json!({"access_token": "a", "expires_in": 600, "refresh_token": "r"});
        assert_eq!(
            state(tokens.clone(), Some(real_now), now()),
            LoginState::LoggedIn
        );
        assert_eq!(
            state(tokens, Some(real_now - 3600), now()),
            LoginState::Refreshable
        );
    }

    #[test]
    fn refresh_lock_is_released_when_rmcp_drops_it() {
        let dir = tempfile::tempdir().unwrap();
        let url = Url::parse("https://mcp.example.com/mcp").unwrap();
        let store = TokenStore::new(dir.path(), "x", &url, Vec::new());
        let (done, finished) = std::sync::mpsc::channel();
        // On a thread, so a lock that is never released fails the test
        // instead of hanging it.
        std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_time()
                .build()
                .unwrap();
            runtime.block_on(async {
                let first = store.acquire_refresh_guard().await.unwrap();
                assert!(first.is_some());
                // While held, saving must not try to take the lock again.
                assert!(store.lock_unless_held().await.unwrap().is_none());
                drop(first);
                let second = store.acquire_refresh_guard().await.unwrap();
                assert!(second.is_some(), "the guard was not released");
            });
            done.send(()).unwrap();
        });
        finished
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("the refresh lock was not released");
    }

    /// The clock is paused, so the limit passes without a real wait.
    #[tokio::test(start_paused = true)]
    async fn refresh_gives_up_on_a_silent_authorization_server() {
        // Connections reach the backlog, but nothing ever answers them.
        let silent = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", silent.local_addr().unwrap());
        let url = Url::parse(&format!("{base}/mcp")).unwrap();
        let entry = json!({
            "resource": url.as_str(),
            "metadata": {
                "issuer": base,
                "authorization_endpoint": format!("{base}/authorize"),
                "token_endpoint": format!("{base}/token"),
                "code_challenge_methods_supported": ["S256"],
            },
            "credentials": {
                "client_id": "c",
                "token_response": {
                    "access_token": "atok-1",
                    "token_type": "bearer",
                    "expires_in": 0,
                    "refresh_token": "rtok-1",
                },
                "granted_scopes": [],
                "token_received_at": 0,
                "issuer": base,
            },
        });
        let file = json!({"connectors": {"x": entry}});
        let dir = tempfile::tempdir().unwrap();
        let store = TokenStore::new(dir.path(), "x", &url, Vec::new());
        // A held lock keeps the cache, so the test needs no sops.
        store.inner.locked.store(true, Ordering::SeqCst);
        *store.inner.cache.lock().unwrap() = Some(file.clone());
        let mut endpoint = HttpEndpoint {
            config: crate::HttpConnector {
                url: crate::Template::parse(url.as_str()).unwrap(),
                headers: Default::default(),
                auth: None,
            },
            url,
            headers: Default::default(),
            secrets: Vec::new(),
            oauth: None,
        };

        let start = tokio::time::Instant::now();
        let error = authorize(&mut endpoint, &store).await.unwrap_err();
        assert_eq!(start.elapsed().as_secs(), REFRESH_TIMEOUT.as_secs());
        assert!(!error.is::<LoginRequired>());
        assert_eq!(
            error.to_string(),
            "could not refresh the OAuth access token: the authorization server did not answer within 15 seconds"
        );
        assert_eq!(store.read().unwrap(), file);
    }

    #[test]
    fn remembers_each_token_once() {
        let url = Url::parse("https://mcp.example.com/mcp").unwrap();
        let store = TokenStore::new(Path::new("/nonexistent"), "x", &url, Vec::new());
        let credentials = json!({"token_response": {"access_token": "a", "refresh_token": "r"}});
        store.remember_tokens(&credentials);
        store.remember_tokens(&credentials);
        assert_eq!(store.tokens(), ["a", "r"]);
    }
}
