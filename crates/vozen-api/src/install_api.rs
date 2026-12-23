//! Server-side Discord bot installation flow for Vozen TTS.
//!
//! The browser receives only an opaque signed state. Discord client secrets,
//! authorization codes and the one-time replay record stay server-side.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::Duration,
};

use axum::{
    Router,
    extract::{Query, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Redirect, Response},
    routing::get,
};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use hmac::{Hmac, Mac};
use reqwest::Client;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use uuid::Uuid;
use vozen_store::{SqliteStore, StoreError};

type HmacSha256 = Hmac<Sha256>;
// Signing in to Discord, 2FA and creating a server all happen before the callback.
const STATE_TTL_MS: i64 = 30 * 60 * 1_000;
const DISCORD_TOKEN_ENDPOINT: &str = "https://discord.com/api/v10/oauth2/token";
const DISCORD_AUTHORIZE_ENDPOINT: &str = "https://discord.com/oauth2/authorize";
const TTS_PERMISSIONS: &str = "326420745232";
// The unauthenticated start route writes one SQLite row per hit, so both the per-client rate and
// the number of live unconsumed states are bounded.
const START_RATE_MAX: usize = 10;
const START_RATE_WINDOW_MS: i64 = 60 * 1_000;
const RATE_MAX_ENTRIES: usize = 2_048;
const MAX_PENDING_STATES: usize = 5_000;

#[derive(Clone, Copy)]
struct RateState {
    count: usize,
    reset: i64,
}

#[derive(Clone)]
pub struct InstallApiConfig {
    pub client_id: String,
    pub client_secret: String,
    pub redirect_uri: String,
    pub success_redirect: String,
    pub state_secret: String,
    pub store: Arc<Mutex<SqliteStore>>,
    pub now: Arc<dyn Fn() -> i64 + Send + Sync>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InstallApiConfigError {
    ClientId,
    ClientSecret,
    RedirectUri,
    SuccessRedirect,
    StateSecret,
}

impl std::fmt::Display for InstallApiConfigError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::ClientId => "TTS install OAuth requires a Discord client id",
            Self::ClientSecret => "TTS install OAuth requires a Discord client secret",
            Self::RedirectUri => "TTS install OAuth callback must be an HTTPS API URL",
            Self::SuccessRedirect => {
                "TTS install OAuth success redirect must be the Vozen dashboard"
            }
            Self::StateSecret => "TTS install OAuth state secret must be at least 32 characters",
        })
    }
}
impl std::error::Error for InstallApiConfigError {}

#[derive(Clone)]
struct InstallState {
    client_id: Arc<str>,
    client_secret: Arc<str>,
    redirect_uri: Arc<str>,
    success_redirect: Arc<str>,
    state_secret: Arc<str>,
    store: Arc<Mutex<SqliteStore>>,
    now: Arc<dyn Fn() -> i64 + Send + Sync>,
    client: Client,
    token_endpoint: &'static str,
    rate: Arc<Mutex<HashMap<String, RateState>>>,
}

pub fn install_router(config: InstallApiConfig) -> Result<Router, InstallApiConfigError> {
    router_with_token_endpoint(config, DISCORD_TOKEN_ENDPOINT)
}

fn router_with_token_endpoint(
    config: InstallApiConfig,
    token_endpoint: &'static str,
) -> Result<Router, InstallApiConfigError> {
    validate_config(&config)?;
    let client = Client::builder()
        .timeout(Duration::from_secs(8))
        .build()
        .unwrap_or_else(|_| Client::new());
    Ok(Router::new()
        .route("/api/install/tts/start", get(start))
        .route("/api/install/tts/callback", get(callback))
        .with_state(InstallState {
            client_id: Arc::from(config.client_id),
            client_secret: Arc::from(config.client_secret),
            redirect_uri: Arc::from(config.redirect_uri),
            success_redirect: Arc::from(config.success_redirect),
            state_secret: Arc::from(config.state_secret),
            store: config.store,
            now: config.now,
            client,
            token_endpoint,
            rate: Arc::new(Mutex::new(HashMap::new())),
        }))
}

fn validate_config(config: &InstallApiConfig) -> Result<(), InstallApiConfigError> {
    if config.client_id.trim().is_empty() {
        return Err(InstallApiConfigError::ClientId);
    }
    if config.client_secret.trim().is_empty() {
        return Err(InstallApiConfigError::ClientSecret);
    }
    if config.state_secret.len() < 32 {
        return Err(InstallApiConfigError::StateSecret);
    }
    if !is_canonical_callback(&config.redirect_uri) {
        return Err(InstallApiConfigError::RedirectUri);
    }
    let success = url::Url::parse(&config.success_redirect)
        .map_err(|_| InstallApiConfigError::SuccessRedirect)?;
    if success.scheme() != "https"
        || !success
            .host_str()
            .is_some_and(|host| host.eq_ignore_ascii_case("vozen.org"))
        || !matches!(success.path(), "/dashboard/" | "/dashboard")
    {
        return Err(InstallApiConfigError::SuccessRedirect);
    }
    Ok(())
}

fn is_canonical_callback(raw: &str) -> bool {
    let Ok(url) = url::Url::parse(raw) else {
        return false;
    };
    url.scheme() == "https"
        && url
            .host_str()
            .is_some_and(|host| host.eq_ignore_ascii_case("api.vozen.org"))
        && url.path() == "/api/install/tts/callback"
        && url.query().is_none()
        && url.fragment().is_none()
}

#[derive(Deserialize)]
struct StartQuery {
    source: Option<String>,
}

async fn start(
    State(state): State<InstallState>,
    headers: HeaderMap,
    Query(query): Query<StartQuery>,
) -> Result<Response, InstallResponseError> {
    let now = (state.now)();
    if rate_limited(&state, client_ip(&headers), now) {
        return Ok(redirect_outcome(&state.success_redirect, "busy"));
    }
    let source = install_source(query.source.as_deref())
        .ok_or(InstallResponseError::BadRequest("invalid_install_source"))?;
    let payload = format!(
        "{source}|{}|{}",
        now.saturating_add(STATE_TTL_MS),
        Uuid::new_v4()
    );
    let token = signed_state(&payload, &state.state_secret).expect("HMAC accepts any key length");
    let state_hash = URL_SAFE_NO_PAD.encode(Sha256::digest(token.as_bytes()));
    let store = state
        .store
        .lock()
        .map_err(|_| InstallResponseError::Internal)?;
    // A best-effort sweep keeps the replay table bounded without a separate
    // scheduler. It cannot affect the newly-created state.
    let _ = store.purge_install_oauth_states(now);
    let pending = store
        .count_pending_install_oauth_states(now)
        .map_err(|_| InstallResponseError::Internal)?;
    if pending >= MAX_PENDING_STATES {
        return Ok(redirect_outcome(&state.success_redirect, "busy"));
    }
    store
        .register_install_oauth_state(&state_hash, now.saturating_add(STATE_TTL_MS))
        .map_err(|_| InstallResponseError::Internal)?;
    let mut url = url::Url::parse(DISCORD_AUTHORIZE_ENDPOINT).expect("constant URL");
    url.query_pairs_mut()
        .append_pair("client_id", &state.client_id)
        .append_pair("response_type", "code")
        .append_pair("redirect_uri", &state.redirect_uri)
        .append_pair("scope", "bot applications.commands")
        .append_pair("permissions", TTS_PERMISSIONS)
        .append_pair("integration_type", "0")
        .append_pair("state", &token);
    Ok(Redirect::temporary(url.as_str()).into_response())
}

#[derive(Deserialize)]
struct CallbackQuery {
    code: Option<String>,
    state: Option<String>,
    error: Option<String>,
}

async fn callback(
    State(state): State<InstallState>,
    Query(query): Query<CallbackQuery>,
) -> Result<Response, InstallResponseError> {
    if query.error.is_some() {
        return Ok(redirect_outcome(&state.success_redirect, "cancelled"));
    }
    let code = query
        .code
        .as_deref()
        .filter(|value| !value.trim().is_empty())
        .ok_or(InstallResponseError::BadRequest("missing_code"))?;
    let state_token = query
        .state
        .as_deref()
        .ok_or(InstallResponseError::BadRequest("missing_state"))?;
    let payload = verify_state(state_token, &state.state_secret)
        .ok_or(InstallResponseError::BadRequest("invalid_state"))?;
    let (source, expires_at, _nonce) =
        parse_state(&payload).ok_or(InstallResponseError::BadRequest("invalid_state"))?;
    let now = (state.now)();
    if expires_at < now {
        return Ok(check_server(&state));
    }
    let state_hash = URL_SAFE_NO_PAD.encode(Sha256::digest(state_token.as_bytes()));
    let consumed = with_store(&state, |store| {
        store.consume_install_oauth_state(&state_hash, now)
    });
    match consumed {
        Ok(true) => {}
        Ok(false) => return Ok(check_server(&state)),
        Err(error) => return Ok(unconfirmed(&state, error)),
    }
    let exchange = state
        .client
        .post(state.token_endpoint)
        .form(&[
            ("client_id", state.client_id.as_ref()),
            ("client_secret", state.client_secret.as_ref()),
            ("grant_type", "authorization_code"),
            ("code", code),
            ("redirect_uri", state.redirect_uri.as_ref()),
        ])
        .send()
        .await;
    let exchange = match exchange {
        Ok(exchange) => exchange,
        Err(error) => return Ok(unconfirmed(&state, error)),
    };
    if !exchange.status().is_success() {
        return Ok(redirect_outcome(&state.success_redirect, "oauth_failed"));
    }
    let body: serde_json::Value = match exchange.json().await {
        Ok(body) => body,
        Err(error) => return Ok(unconfirmed(&state, error)),
    };
    let Some(guild_id) = verified_guild_id(&body) else {
        return Ok(redirect_outcome(&state.success_redirect, "guild_missing"));
    };
    // The bot is in the server at this point, so a source that cannot be saved is only logged.
    if let Err(error) = with_store(&state, |store| {
        store.set_guild_install_source(guild_id, source, now)
    }) {
        eprintln!("[install] TTS install source not saved: {error}");
    }
    Ok(redirect_outcome(&state.success_redirect, "installed"))
}

fn with_store<T>(
    state: &InstallState,
    action: impl FnOnce(&SqliteStore) -> Result<T, StoreError>,
) -> Result<T, String> {
    let store = state.store.lock().map_err(|error| error.to_string())?;
    action(&store).map_err(|error| error.to_string())
}

/// For an install whose result is unknown. Discord may already have added the bot when the person
/// authorized, so the page asks them to look in their server before trying again.
fn check_server(state: &InstallState) -> Response {
    redirect_outcome(&state.success_redirect, "check_server")
}

fn unconfirmed(state: &InstallState, error: impl std::fmt::Display) -> Response {
    eprintln!("[install] TTS install not confirmed: {error}");
    check_server(state)
}

/// Same trusted-proxy rule as the other public routes: the reverse proxy appends the client
/// address, so only the last `X-Forwarded-For` entry is used.
fn client_ip(headers: &HeaderMap) -> String {
    headers
        .get("x-forwarded-for")
        .and_then(|header| header.to_str().ok())
        .and_then(|value| value.rsplit(',').next())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or("unknown")
        .to_owned()
}

fn rate_limited(state: &InstallState, client_ip: String, now: i64) -> bool {
    let Ok(mut rate) = state.rate.lock() else {
        return true;
    };
    rate.retain(|_, value| value.reset > now);
    if !rate.contains_key(&client_ip)
        && rate.len() >= RATE_MAX_ENTRIES
        && let Some(oldest) = rate
            .iter()
            .min_by_key(|(_, value)| value.reset)
            .map(|(key, _)| key.clone())
    {
        rate.remove(&oldest);
    }
    let entry = rate.entry(client_ip).or_insert(RateState {
        count: 0,
        reset: now + START_RATE_WINDOW_MS,
    });
    entry.count += 1;
    entry.count > START_RATE_MAX
}

fn redirect_outcome(base: &str, outcome: &str) -> Response {
    let mut url = url::Url::parse(base).expect("validated success URL");
    url.query_pairs_mut()
        .append_pair("installed", if outcome == "installed" { "1" } else { "0" })
        .append_pair("install", outcome);
    Redirect::to(url.as_str()).into_response()
}

fn install_source(value: Option<&str>) -> Option<&'static str> {
    match value.unwrap_or("home") {
        "home" => Some("home"),
        "tts-hero" => Some("tts-hero"),
        "tts-pricing" => Some("tts-pricing"),
        "commands" => Some("commands"),
        "dashboard" => Some("dashboard"),
        "retry" => Some("retry"),
        "topgg" => Some("topgg"),
        "discordbotlist" => Some("discordbotlist"),
        _ => None,
    }
}

fn signed_state(payload: &str, secret: &str) -> Option<String> {
    let encoded = URL_SAFE_NO_PAD.encode(payload.as_bytes());
    let mut mac = HmacSha256::new_from_slice(secret.as_bytes()).ok()?;
    mac.update(encoded.as_bytes());
    Some(format!(
        "{encoded}.{}",
        URL_SAFE_NO_PAD.encode(mac.finalize().into_bytes())
    ))
}

fn verify_state(token: &str, secret: &str) -> Option<String> {
    let (encoded, signature) = token.split_once('.')?;
    let signature = URL_SAFE_NO_PAD.decode(signature).ok()?;
    let mut mac = HmacSha256::new_from_slice(secret.as_bytes()).ok()?;
    mac.update(encoded.as_bytes());
    mac.verify_slice(&signature).ok()?;
    String::from_utf8(URL_SAFE_NO_PAD.decode(encoded).ok()?).ok()
}

fn parse_state(payload: &str) -> Option<(&str, i64, &str)> {
    let mut parts = payload.split('|');
    let source = install_source(Some(parts.next()?))?;
    let expires_at = parts.next()?.parse().ok()?;
    let nonce = parts.next()?;
    (parts.next().is_none() && !nonce.is_empty()).then_some((source, expires_at, nonce))
}

fn valid_snowflake(value: &str) -> bool {
    (17..=22).contains(&value.len()) && value.bytes().all(|byte| byte.is_ascii_digit())
}

fn verified_guild_id(body: &serde_json::Value) -> Option<&str> {
    // Query parameters are controlled by the browser. Only the server-to-server
    // token exchange can attest which guild the bot was actually installed in.
    body.pointer("/guild/id")
        .and_then(serde_json::Value::as_str)
        .filter(|value| valid_snowflake(value))
}

enum InstallResponseError {
    BadRequest(&'static str),
    Internal,
}
impl IntoResponse for InstallResponseError {
    fn into_response(self) -> Response {
        let (status, code) = match self {
            Self::BadRequest(code) => (StatusCode::BAD_REQUEST, code),
            Self::Internal => (StatusCode::INTERNAL_SERVER_ERROR, "internal"),
        };
        (
            status,
            [(header::CACHE_CONTROL, "no-store")],
            axum::Json(serde_json::json!({"error":code})),
        )
            .into_response()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn installation_adds_only_manage_channels_to_existing_permissions() {
        let permissions: u64 = TTS_PERMISSIONS.parse().unwrap();
        assert_eq!(permissions, 326420745216 | 16);
        assert_eq!(permissions & 8, 0);
    }

    #[test]
    fn installed_guild_requires_the_trusted_token_response() {
        assert_eq!(
            verified_guild_id(&serde_json::json!({"guild":{"id":"123456789012345678"}})),
            Some("123456789012345678")
        );
        for body in [
            serde_json::json!({}),
            serde_json::json!({"guild_id":"123456789012345678"}),
            serde_json::json!({"guild":{"id":"invalid"}}),
            serde_json::json!({"guild":{"id":123456789012345678_u64}}),
        ] {
            assert_eq!(verified_guild_id(&body), None);
        }
    }
    #[test]
    fn signed_state_rejects_tampering_and_unapproved_sources() {
        let state = signed_state(
            "tts-hero|2000|nonce",
            "a-secret-with-at-least-thirty-two-chars",
        )
        .unwrap();
        assert_eq!(
            verify_state(&state, "a-secret-with-at-least-thirty-two-chars").as_deref(),
            Some("tts-hero|2000|nonce")
        );
        assert!(
            verify_state(
                &format!("{state}x"),
                "a-secret-with-at-least-thirty-two-chars"
            )
            .is_none()
        );
        assert_eq!(install_source(Some("https://attacker.invalid")), None);
        assert_eq!(
            install_source(Some("discordbotlist")),
            Some("discordbotlist")
        );
    }

    #[test]
    fn dashboard_and_retry_installs_have_their_own_source() {
        for source in ["dashboard", "retry"] {
            assert_eq!(install_source(Some(source)), Some(source));
            assert_eq!(
                parse_state(&format!("{source}|2000|nonce")),
                Some((source, 2_000, "nonce"))
            );
        }
        assert_eq!(install_source(None), Some("home"));
        assert_eq!(install_source(Some("Dashboard")), None);
    }

    fn test_config(store: Arc<Mutex<SqliteStore>>) -> InstallApiConfig {
        InstallApiConfig {
            client_id: "123".into(),
            client_secret: "secret".into(),
            redirect_uri: "https://api.vozen.org/api/install/tts/callback".into(),
            success_redirect: "https://vozen.org/dashboard/".into(),
            state_secret: "a-secret-with-at-least-thirty-two-chars".into(),
            store,
            now: Arc::new(|| 1_000),
        }
    }

    fn test_router(store: Arc<Mutex<SqliteStore>>) -> Router {
        install_router(test_config(store)).unwrap()
    }

    fn assert_outcome(response: &Response, installed: &str, outcome: &str) {
        assert_eq!(response.status(), StatusCode::SEE_OTHER, "{outcome}");
        assert_eq!(
            response.headers()[header::LOCATION],
            format!("https://vozen.org/dashboard/?installed={installed}&install={outcome}")
        );
    }

    /// A signed state as the start route makes it, with the row that allows it to be used once.
    fn registered_state(store: &Mutex<SqliteStore>) -> String {
        let token =
            signed_state("home|2000|nonce", "a-secret-with-at-least-thirty-two-chars").unwrap();
        store
            .lock()
            .unwrap()
            .register_install_oauth_state(
                &URL_SAFE_NO_PAD.encode(Sha256::digest(token.as_bytes())),
                2_000,
            )
            .unwrap();
        token
    }

    fn callback_request(state: &str) -> axum::http::Request<axum::body::Body> {
        axum::http::Request::get(format!(
            "/api/install/tts/callback?code=synthetic&state={state}"
        ))
        .body(axum::body::Body::empty())
        .unwrap()
    }

    fn lose_store_lock(store: &Arc<Mutex<SqliteStore>>) {
        let store = store.clone();
        let poisoned = std::thread::spawn(move || {
            let _held = store.lock().unwrap();
            panic!("fixture: the store lock is lost");
        })
        .join();
        assert!(poisoned.is_err());
    }

    async fn callback_with_discord_reply(
        store: Arc<Mutex<SqliteStore>>,
        reply: axum::routing::MethodRouter,
    ) -> Response {
        use tower::ServiceExt;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint: &'static str =
            Box::leak(format!("http://{}/token", listener.local_addr().unwrap()).into_boxed_str());
        let server = tokio::spawn(async move {
            axum::serve(listener, Router::new().route("/token", reply))
                .await
                .unwrap();
        });
        let token = registered_state(&store);
        let response = router_with_token_endpoint(test_config(store), endpoint)
            .unwrap()
            .oneshot(callback_request(&token))
            .await
            .unwrap();
        server.abort();
        response
    }

    #[tokio::test]
    async fn late_or_repeated_callbacks_return_to_the_result_page() {
        use tower::ServiceExt;
        let store = Arc::new(Mutex::new(SqliteStore::open_in_memory().unwrap()));
        let app = test_router(store.clone());

        let expired =
            signed_state("home|999|nonce", "a-secret-with-at-least-thirty-two-chars").unwrap();
        let response = app
            .clone()
            .oneshot(callback_request(&expired))
            .await
            .unwrap();
        assert_outcome(&response, "0", "check_server");

        let used = registered_state(&store);
        assert!(
            store
                .lock()
                .unwrap()
                .consume_install_oauth_state(
                    &URL_SAFE_NO_PAD.encode(Sha256::digest(used.as_bytes())),
                    1_000,
                )
                .unwrap()
        );
        let response = app.clone().oneshot(callback_request(&used)).await.unwrap();
        assert_outcome(&response, "0", "check_server");

        lose_store_lock(&store);
        let response = app.clone().oneshot(callback_request(&used)).await.unwrap();
        assert_outcome(&response, "0", "check_server");

        // A state that was never signed here is not a slow or repeated install.
        let response = app.oneshot(callback_request("forged.state")).await.unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn callback_reports_what_the_code_exchange_proved() {
        use axum::routing::post;
        let open = || Arc::new(Mutex::new(SqliteStore::open_in_memory().unwrap()));
        let installed = || axum::Json(serde_json::json!({"guild":{"id":"123456789012345678"}}));

        let response =
            callback_with_discord_reply(open(), post(move || async move { installed() })).await;
        assert_outcome(&response, "1", "installed");

        // The source cannot be saved any more, but the bot is already in the server.
        let store = open();
        let lost = store.clone();
        let reply = post(move || async move {
            lose_store_lock(&lost);
            installed()
        });
        let response = callback_with_discord_reply(store, reply).await;
        assert_outcome(&response, "1", "installed");

        let response =
            callback_with_discord_reply(open(), post(|| async { "not the expected JSON" })).await;
        assert_outcome(&response, "0", "check_server");
    }

    #[tokio::test]
    async fn callback_without_a_discord_reply_asks_to_check_the_server() {
        use tower::ServiceExt;
        let store = Arc::new(Mutex::new(SqliteStore::open_in_memory().unwrap()));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let closed: &'static str =
            Box::leak(format!("http://{}/token", listener.local_addr().unwrap()).into_boxed_str());
        drop(listener);
        let token = registered_state(&store);
        let response = router_with_token_endpoint(test_config(store), closed)
            .unwrap()
            .oneshot(callback_request(&token))
            .await
            .unwrap();
        assert_outcome(&response, "0", "check_server");
    }

    fn start_request(xff: &str) -> axum::http::Request<axum::body::Body> {
        axum::http::Request::get("/api/install/tts/start?source=discordbotlist")
            .header("x-forwarded-for", xff)
            .body(axum::body::Body::empty())
            .unwrap()
    }

    #[tokio::test]
    async fn start_is_rate_limited_per_trusted_client_ip() {
        use tower::ServiceExt;
        let store = Arc::new(Mutex::new(SqliteStore::open_in_memory().unwrap()));
        let app = test_router(store.clone());
        for forged in 0..START_RATE_MAX {
            let response = app
                .clone()
                .oneshot(start_request(&format!("10.0.0.{forged}, 192.0.2.9")))
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::TEMPORARY_REDIRECT);
        }
        let blocked = app
            .clone()
            .oneshot(start_request("203.0.113.7, 192.0.2.9"))
            .await
            .unwrap();
        assert_outcome(&blocked, "0", "busy");
        let other = app.oneshot(start_request("192.0.2.10")).await.unwrap();
        assert_eq!(other.status(), StatusCode::TEMPORARY_REDIRECT);
        assert_eq!(
            store
                .lock()
                .unwrap()
                .count_pending_install_oauth_states(1_000)
                .unwrap(),
            START_RATE_MAX + 1
        );
    }

    #[tokio::test]
    async fn start_refuses_new_state_rows_at_the_pending_cap() {
        use tower::ServiceExt;
        let store = Arc::new(Mutex::new(SqliteStore::open_in_memory().unwrap()));
        {
            let store = store.lock().unwrap();
            for index in 0..MAX_PENDING_STATES {
                store
                    .register_install_oauth_state(&format!("pending-{index}"), 1_000 + STATE_TTL_MS)
                    .unwrap();
            }
        }
        let app = test_router(store.clone());
        let refused = app.oneshot(start_request("192.0.2.1")).await.unwrap();
        assert_outcome(&refused, "0", "busy");
        assert_eq!(
            store
                .lock()
                .unwrap()
                .count_pending_install_oauth_states(1_000)
                .unwrap(),
            MAX_PENDING_STATES
        );
    }

    #[test]
    fn installation_callback_is_pinned_to_the_public_api_origin() {
        assert!(is_canonical_callback(
            "https://api.vozen.org/api/install/tts/callback"
        ));
        assert!(!is_canonical_callback(
            "https://api.vozen.org/api/install/tts/callback?next=https://evil.invalid"
        ));
        assert!(!is_canonical_callback(
            "https://evil.invalid/api/install/tts/callback"
        ));
    }
}
