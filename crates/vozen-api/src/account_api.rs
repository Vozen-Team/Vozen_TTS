//! Account status and server licence management for the Vozen site.
//!
//! It is deliberately a separate router so the runtime can compose it only when the authenticated
//! HTTP surface is explicitly enabled during the staged cutover.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};

use axum::{
    Router,
    extract::{Path, State},
    http::{HeaderMap, HeaderValue, Method, StatusCode, header},
    response::{IntoResponse, Response},
    routing::any,
};
use serde::Serialize;
use serde_json::json;
use vozen_store::{ActivateStatus, PremiumPassStatus, PremiumStatusView, SqliteStore};

use crate::{
    dashboard_api::{DashboardAccess, DashboardAuthorizer, valid_discord_id},
    premium_api::{DiscordIdentity, DiscordIdentityVerifier, IdentityError},
};

const STATUS_RATE_MAX: usize = 30;
const STATUS_RATE_WINDOW_MS: i64 = 10_000;
const RATE_MAX_ENTRIES: usize = 2_048;

type GuildNameResolver = Arc<dyn Fn(&str) -> Option<String> + Send + Sync>;

pub struct AccountApiConfig {
    /// Exact public site origin, normally `https://vozen.org`.
    pub origin: String,
    pub store: Arc<Mutex<SqliteStore>>,
    pub identity_verifier: Arc<dyn DiscordIdentityVerifier>,
    pub seat_authorizer: Arc<dyn DashboardAuthorizer>,
    pub now: Arc<dyn Fn() -> i64 + Send + Sync>,
    /// The Discord gateway can inject a cached name. No remote lookup happens on this request.
    pub resolve_guild_name: Option<GuildNameResolver>,
}

#[derive(Clone)]
struct AccountApiState {
    origin: HeaderValue,
    store: Arc<Mutex<SqliteStore>>,
    identity_verifier: Arc<dyn DiscordIdentityVerifier>,
    seat_authorizer: Arc<dyn DashboardAuthorizer>,
    now: Arc<dyn Fn() -> i64 + Send + Sync>,
    resolve_guild_name: Option<GuildNameResolver>,
    rate: Arc<Mutex<HashMap<String, RateState>>>,
}

#[derive(Clone, Copy)]
struct RateState {
    count: usize,
    reset: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccountApiConfigError {
    Origin,
}

impl std::fmt::Display for AccountApiConfigError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("account API requires a valid exact site origin")
    }
}

impl std::error::Error for AccountApiConfigError {}

pub fn account_router(config: AccountApiConfig) -> Result<Router, AccountApiConfigError> {
    let origin =
        HeaderValue::from_str(&config.origin).map_err(|_| AccountApiConfigError::Origin)?;
    Ok(Router::new()
        .route("/api/me/premium", any(account_status))
        .route("/api/me/premium/servers", any(available_servers))
        .route("/api/me/premium/servers/{guild_id}", any(server_seat))
        .with_state(AccountApiState {
            origin,
            store: config.store,
            identity_verifier: config.identity_verifier,
            seat_authorizer: config.seat_authorizer,
            now: config.now,
            resolve_guild_name: config.resolve_guild_name,
            rate: Arc::new(Mutex::new(HashMap::new())),
        }))
}

async fn account_status(
    State(state): State<AccountApiState>,
    method: Method,
    headers: HeaderMap,
) -> Response {
    if method == Method::OPTIONS {
        return preflight(&state, false);
    }
    if method != Method::GET {
        return text_response(StatusCode::METHOD_NOT_ALLOWED, "method not allowed", &state);
    }
    let now = (state.now)();
    let (identity, bearer) = match account_identity(&state, &headers, now).await {
        Ok(identity) => identity,
        Err((status, code)) => return account_error(status, code, &state),
    };
    let status = match state.store.lock() {
        Ok(store) => store.premium_status(&identity.id, now),
        Err(_) => {
            return json_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({"error":"internal"}),
                &state,
            );
        }
    };
    let Ok(status) = status else {
        return json_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({"error":"internal"}),
            &state,
        );
    };
    // Servers using only Helper or Music may be missing from the TTS gateway's name cache.
    let mut additional_names = HashMap::new();
    if status.pass.as_ref().is_some_and(|pass| {
        pass.guilds
            .iter()
            .chain(&pass.inactive_guilds)
            .any(|id| guild_name(&state, id).is_none())
    }) && let DashboardAccess::Allowed(guilds) =
        state.seat_authorizer.manageable_guilds(bearer).await
    {
        additional_names.extend(guilds.into_iter().map(|guild| (guild.id, guild.name)));
    }
    let body = match serde_json::to_value(account_body(
        identity.id,
        identity.username,
        identity.avatar,
        identity.avatar_decoration_asset,
        status,
        &state,
        &additional_names,
    )) {
        Ok(body) => body,
        Err(_) => {
            return json_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({"error":"internal"}),
                &state,
            );
        }
    };
    json_response(StatusCode::OK, body, &state)
}

type AccountError = (StatusCode, &'static str);

async fn account_identity<'a>(
    state: &AccountApiState,
    headers: &'a HeaderMap,
    now: i64,
) -> Result<(DiscordIdentity, &'a str), AccountError> {
    if rate_limited(state, client_ip(headers), now) {
        return Err((StatusCode::TOO_MANY_REQUESTS, "rate_limited"));
    }
    let bearer = bearer_token(headers).ok_or((StatusCode::UNAUTHORIZED, "no_token"))?;
    let identity = state
        .identity_verifier
        .resolve_identity(bearer)
        .await
        .map_err(|error| match error {
            IdentityError::Invalid => (StatusCode::UNAUTHORIZED, "invalid_token"),
            IdentityError::Unavailable => {
                (StatusCode::SERVICE_UNAVAILABLE, "authorization_unavailable")
            }
        })?;
    Ok((identity, bearer))
}

fn account_error(status: StatusCode, code: &'static str, state: &AccountApiState) -> Response {
    json_response(status, json!({"error": code}), state)
}

fn guild_access<T>(access: DashboardAccess<T>) -> Result<T, AccountError> {
    match access {
        DashboardAccess::Allowed(value) => Ok(value),
        DashboardAccess::Unauthenticated => Err((StatusCode::FORBIDDEN, "guild_scope_required")),
        DashboardAccess::Forbidden => Err((StatusCode::FORBIDDEN, "guild_not_managed")),
        DashboardAccess::Unavailable => {
            Err((StatusCode::SERVICE_UNAVAILABLE, "discord_unavailable"))
        }
    }
}

async fn available_servers(
    State(state): State<AccountApiState>,
    method: Method,
    headers: HeaderMap,
) -> Response {
    if method == Method::OPTIONS {
        return preflight(&state, false);
    }
    if method != Method::GET {
        return text_response(StatusCode::METHOD_NOT_ALLOWED, "method not allowed", &state);
    }
    let now = (state.now)();
    let (_, bearer) = match account_identity(&state, &headers, now).await {
        Ok(identity) => identity,
        Err((status, code)) => return account_error(status, code, &state),
    };
    let guilds = match guild_access(state.seat_authorizer.manageable_guilds(bearer).await) {
        Ok(guilds) => guilds,
        Err((status, code)) => return account_error(status, code, &state),
    };
    let Ok(store) = state.store.lock() else {
        return account_error(StatusCode::INTERNAL_SERVER_ERROR, "internal", &state);
    };
    let mut available = Vec::new();
    for guild in guilds {
        match store.is_guild_premium(&guild.id, now) {
            Ok(false) => available.push(guild),
            Ok(true) => {}
            Err(_) => return account_error(StatusCode::INTERNAL_SERVER_ERROR, "internal", &state),
        }
    }
    json_response(StatusCode::OK, json!({"guilds": available}), &state)
}

async fn server_seat(
    State(state): State<AccountApiState>,
    Path(guild_id): Path<String>,
    method: Method,
    headers: HeaderMap,
) -> Response {
    if method == Method::OPTIONS {
        return preflight(&state, true);
    }
    if method != Method::PUT && method != Method::DELETE {
        return text_response(StatusCode::METHOD_NOT_ALLOWED, "method not allowed", &state);
    }
    if headers.get(header::ORIGIN) != Some(&state.origin) {
        return account_error(StatusCode::FORBIDDEN, "origin_required", &state);
    }
    if !valid_discord_id(&guild_id) {
        return account_error(StatusCode::BAD_REQUEST, "bad_guild", &state);
    }
    let now = (state.now)();
    let (identity, bearer) = match account_identity(&state, &headers, now).await {
        Ok(identity) => identity,
        Err((status, code)) => return account_error(status, code, &state),
    };
    // A user can release their own licence even after leaving that server.
    if method == Method::PUT {
        let guild = state
            .seat_authorizer
            .authorize_guild(bearer, &guild_id)
            .await;
        if let Err((status, code)) = guild_access(guild) {
            return account_error(status, code, &state);
        }
    }
    let now = (state.now)();
    let Ok(store) = state.store.lock() else {
        return account_error(StatusCode::INTERNAL_SERVER_ERROR, "internal", &state);
    };
    if method == Method::PUT {
        match store.is_guild_premium(&guild_id, now) {
            Ok(true) => return json_response(StatusCode::OK, json!({"ok": true}), &state),
            Ok(false) => {}
            Err(_) => return account_error(StatusCode::INTERNAL_SERVER_ERROR, "internal", &state),
        }
        let status = match store.activate_seat(&identity.id, &guild_id, now) {
            Ok(result) => result.status,
            Err(_) => return account_error(StatusCode::INTERNAL_SERVER_ERROR, "internal", &state),
        };
        match status {
            ActivateStatus::Ok | ActivateStatus::Already => {}
            ActivateStatus::NoSeats => {
                return account_error(StatusCode::CONFLICT, "no_seats", &state);
            }
            ActivateStatus::NoPass | ActivateStatus::Expired => {
                return account_error(StatusCode::CONFLICT, "no_active_pass", &state);
            }
        }
    } else if store.deactivate_seat(&identity.id, &guild_id).is_err() {
        return account_error(StatusCode::INTERNAL_SERVER_ERROR, "internal", &state);
    }
    json_response(StatusCode::OK, json!({"ok": true}), &state)
}

#[derive(Serialize)]
struct AccountBody {
    user: UserBody,
    plus: PlusBody,
    pass: Option<PassBody>,
}

#[derive(Serialize)]
struct UserBody {
    id: String,
    username: String,
    avatar: Option<String>,
    #[serde(rename = "avatarDecorationAsset")]
    avatar_decoration_asset: Option<String>,
}

#[derive(Serialize)]
struct PlusBody {
    active: bool,
    #[serde(rename = "expiresAt")]
    expires_at: Option<i64>,
}

#[derive(Serialize)]
struct PassBody {
    seats: i64,
    used: i64,
    #[serde(rename = "expiresAt")]
    expires_at: i64,
    active: bool,
    servers: Vec<GuildBody>,
    #[serde(rename = "inactiveServers", skip_serializing_if = "Vec::is_empty")]
    inactive_servers: Vec<GuildBody>,
}

#[derive(Serialize)]
struct GuildBody {
    id: String,
    name: Option<String>,
}

fn account_body(
    id: String,
    username: String,
    avatar: Option<String>,
    avatar_decoration_asset: Option<String>,
    status: PremiumStatusView,
    state: &AccountApiState,
    additional_names: &HashMap<String, String>,
) -> AccountBody {
    AccountBody {
        user: UserBody {
            id,
            username,
            avatar,
            avatar_decoration_asset,
        },
        plus: PlusBody {
            active: status.plus_active,
            expires_at: status.plus_expires_at,
        },
        pass: status
            .pass
            .map(|pass| pass_body(pass, state, additional_names)),
    }
}

fn guild_name(state: &AccountApiState, id: &str) -> Option<String> {
    state
        .resolve_guild_name
        .as_ref()
        .and_then(|resolve| resolve(id))
}

fn pass_body(
    pass: PremiumPassStatus,
    state: &AccountApiState,
    additional_names: &HashMap<String, String>,
) -> PassBody {
    let resolve = |id: String| GuildBody {
        name: guild_name(state, &id).or_else(|| additional_names.get(&id).cloned()),
        id,
    };
    PassBody {
        seats: pass.seats,
        used: pass.used,
        expires_at: pass.expires_at,
        active: pass.active,
        servers: pass.guilds.into_iter().map(resolve).collect(),
        inactive_servers: pass.inactive_guilds.into_iter().map(resolve).collect(),
    }
}

fn bearer_token(headers: &HeaderMap) -> Option<&str> {
    headers
        .get(header::AUTHORIZATION)?
        .to_str()
        .ok()?
        .strip_prefix("Bearer ")
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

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

fn rate_limited(state: &AccountApiState, client_ip: String, now: i64) -> bool {
    let Ok(mut rate) = state.rate.lock() else {
        return true;
    };
    rate.retain(|_, value| value.reset > now);
    if !rate.contains_key(&client_ip) && rate.len() >= RATE_MAX_ENTRIES {
        let oldest = rate
            .iter()
            .min_by_key(|(_, value)| value.reset)
            .map(|(key, _)| key.clone());
        if let Some(oldest) = oldest {
            rate.remove(&oldest);
        }
    }
    let entry = rate.entry(client_ip).or_insert(RateState {
        count: 0,
        reset: now + STATUS_RATE_WINDOW_MS,
    });
    entry.count += 1;
    entry.count > STATUS_RATE_MAX
}

fn preflight(state: &AccountApiState, seat: bool) -> Response {
    let mut response = StatusCode::NO_CONTENT.into_response();
    let headers = response.headers_mut();
    common_headers(headers, state);
    headers.insert(
        header::ACCESS_CONTROL_ALLOW_METHODS,
        HeaderValue::from_static(if seat {
            "PUT, DELETE, OPTIONS"
        } else {
            "GET, OPTIONS"
        }),
    );
    headers.insert(
        header::ACCESS_CONTROL_ALLOW_HEADERS,
        HeaderValue::from_static("Authorization"),
    );
    headers.insert(
        header::ACCESS_CONTROL_MAX_AGE,
        HeaderValue::from_static("600"),
    );
    response
}

fn json_response(status: StatusCode, body: serde_json::Value, state: &AccountApiState) -> Response {
    let mut response = (status, axum::Json(body)).into_response();
    common_headers(response.headers_mut(), state);
    response
}

fn text_response(status: StatusCode, text: &'static str, state: &AccountApiState) -> Response {
    let mut response = (status, text).into_response();
    common_headers(response.headers_mut(), state);
    response
}

fn common_headers(headers: &mut HeaderMap, state: &AccountApiState) {
    headers.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, state.origin.clone());
    headers.insert(header::VARY, HeaderValue::from_static("Origin"));
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use axum::{body::Body, body::to_bytes, http::Request};
    use tower::ServiceExt;
    use vozen_store::SqliteStore;

    use crate::premium_api::DiscordIdentity;

    const MANAGED_GUILD: &str = "123456789012345678";
    const OTHER_MANAGED_GUILD: &str = "223456789012345678";
    const UNMANAGED_GUILD: &str = "323456789012345678";

    struct Identities;

    #[async_trait]
    impl DiscordIdentityVerifier for Identities {
        async fn resolve_identity(&self, bearer: &str) -> Result<DiscordIdentity, IdentityError> {
            let id = match bearer {
                "valid" => "user",
                "other" => "other",
                "outage" => return Err(IdentityError::Unavailable),
                _ => return Err(IdentityError::Invalid),
            };
            Ok(DiscordIdentity {
                id: id.into(),
                username: "Rexy".into(),
                avatar: Some("avatar-hash".into()),
                avatar_decoration_asset: Some("a_fed43ab12698df65902ba06727e20c0e".into()),
            })
        }
    }

    struct Guilds;

    #[async_trait]
    impl DashboardAuthorizer for Guilds {
        async fn manageable_guilds(
            &self,
            _: &str,
        ) -> DashboardAccess<Vec<crate::dashboard_api::ManageableGuild>> {
            DashboardAccess::Allowed(
                [MANAGED_GUILD, OTHER_MANAGED_GUILD]
                    .into_iter()
                    .map(|id| crate::dashboard_api::ManageableGuild {
                        id: id.into(),
                        name: "QA".into(),
                        icon: None,
                    })
                    .collect(),
            )
        }
        async fn authorize_guild(&self, _: &str, guild_id: &str) -> DashboardAccess<()> {
            if [MANAGED_GUILD, OTHER_MANAGED_GUILD].contains(&guild_id) {
                DashboardAccess::Allowed(())
            } else {
                DashboardAccess::Forbidden
            }
        }
    }

    fn router(store: Arc<Mutex<SqliteStore>>) -> Router {
        account_router(AccountApiConfig {
            origin: "https://bot.example.com".into(),
            store,
            identity_verifier: Arc::new(Identities),
            seat_authorizer: Arc::new(Guilds),
            now: Arc::new(|| 1_000),
            resolve_guild_name: Some(Arc::new(|id| (id == "guild").then(|| "Server".into()))),
        })
        .expect("router")
    }

    #[tokio::test]
    async fn returns_the_node_account_contract_from_verified_identity_only() {
        let store = Arc::new(Mutex::new(SqliteStore::open_in_memory().expect("store")));
        {
            let store_guard = store.lock().unwrap();
            store_guard
                .grant_user_premium("user", 30, "kofi", 1_000)
                .expect("plus");
            store_guard
                .grant_guild_pass("user", 3, 30, "kofi", 1_000)
                .expect("pass");
            store_guard
                .activate_seat("user", "guild", 1_000)
                .expect("seat");
        }
        let response = router(store)
            .oneshot(
                Request::builder()
                    .uri("/api/me/premium")
                    .header("authorization", "Bearer valid")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body: serde_json::Value =
            serde_json::from_slice(&to_bytes(response.into_body(), 16_384).await.unwrap()).unwrap();
        assert_eq!(
            body,
            serde_json::json!({
                "user":{"id":"user","username":"Rexy","avatar":"avatar-hash","avatarDecorationAsset":"a_fed43ab12698df65902ba06727e20c0e"},
                "plus":{"active":true,"expiresAt":2_592_001_000i64},
                "pass":{"seats":3,"used":1,"expiresAt":2_592_001_000i64,"active":true,"servers":[{"id":"guild","name":"Server"}]}
            })
        );
    }

    #[tokio::test]
    async fn keeps_cors_preflight_and_token_errors_compatible() {
        let store = Arc::new(Mutex::new(SqliteStore::open_in_memory().expect("store")));
        let router = router(store);
        let preflight = router
            .clone()
            .oneshot(
                Request::builder()
                    .method("OPTIONS")
                    .uri("/api/me/premium")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(preflight.status(), StatusCode::NO_CONTENT);
        assert_eq!(
            preflight
                .headers()
                .get(header::ACCESS_CONTROL_ALLOW_METHODS)
                .unwrap(),
            "GET, OPTIONS"
        );
        let missing = router
            .oneshot(
                Request::builder()
                    .uri("/api/me/premium")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(missing.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(
            to_bytes(missing.into_body(), 1_024).await.unwrap().as_ref(),
            br#"{"error":"no_token"}"#
        );
    }

    #[tokio::test]
    async fn discord_outage_answers_503_not_invalid_token() {
        let store = Arc::new(Mutex::new(SqliteStore::open_in_memory().expect("store")));
        let app = router(store);
        for (bearer, status, code) in [
            (
                "outage",
                StatusCode::SERVICE_UNAVAILABLE,
                "authorization_unavailable",
            ),
            ("expired", StatusCode::UNAUTHORIZED, "invalid_token"),
        ] {
            for path in ["/api/me/premium", "/api/me/premium/servers"] {
                let response = app
                    .clone()
                    .oneshot(
                        Request::builder()
                            .uri(path)
                            .header(header::AUTHORIZATION, format!("Bearer {bearer}"))
                            .body(Body::empty())
                            .unwrap(),
                    )
                    .await
                    .unwrap();
                assert_eq!(response.status(), status, "{bearer} {path}");
                let body = to_bytes(response.into_body(), 1_024).await.unwrap();
                assert_eq!(
                    serde_json::from_slice::<serde_json::Value>(&body).unwrap(),
                    json!({"error": code})
                );
            }
        }
    }

    async fn seat_request(
        app: &Router,
        method: Method,
        guild_id: Option<&str>,
        bearer: &str,
        origin: &str,
    ) -> Response {
        let path = "/api/me/premium/servers";
        let uri = guild_id.map_or_else(|| path.to_owned(), |id| format!("{path}/{id}"));
        app.clone()
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri(uri)
                    .header(header::AUTHORIZATION, format!("Bearer {bearer}"))
                    .header(header::ORIGIN, origin)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn account_activates_and_releases_only_an_owned_licence() {
        let store = Arc::new(Mutex::new(SqliteStore::open_in_memory().unwrap()));
        store
            .lock()
            .unwrap()
            .grant_guild_pass("user", 1, 30, "test", 950)
            .unwrap();
        let app = router(store.clone());
        let origin = "https://bot.example.com";
        let invalid = seat_request(
            &app,
            Method::PUT,
            Some(MANAGED_GUILD),
            "valid",
            "https://other.example",
        )
        .await;
        assert_eq!(invalid.status(), StatusCode::FORBIDDEN);
        let invalid = seat_request(&app, Method::PUT, Some(UNMANAGED_GUILD), "valid", origin).await;
        assert_eq!(invalid.status(), StatusCode::FORBIDDEN);
        let invalid = seat_request(&app, Method::PUT, Some(MANAGED_GUILD), "invalid", origin).await;
        assert_eq!(invalid.status(), StatusCode::UNAUTHORIZED);

        for _ in 0..2 {
            let activate =
                seat_request(&app, Method::PUT, Some(MANAGED_GUILD), "valid", origin).await;
            assert_eq!(activate.status(), StatusCode::OK);
        }
        let no_seats = seat_request(
            &app,
            Method::PUT,
            Some(OTHER_MANAGED_GUILD),
            "valid",
            origin,
        )
        .await;
        assert_eq!(no_seats.status(), StatusCode::CONFLICT);
        let available = seat_request(&app, Method::GET, None, "valid", origin).await;
        assert_eq!(available.status(), StatusCode::OK);
        let contents = to_bytes(available.into_body(), 4096).await.unwrap();
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&contents).unwrap()["guilds"],
            json!([{"id": OTHER_MANAGED_GUILD, "name": "QA", "icon": null}])
        );

        let other = seat_request(&app, Method::DELETE, Some(MANAGED_GUILD), "other", origin).await;
        assert_eq!(other.status(), StatusCode::OK);
        assert!(
            store
                .lock()
                .unwrap()
                .is_guild_premium(MANAGED_GUILD, 1_000)
                .unwrap()
        );
        let owned = seat_request(&app, Method::DELETE, Some(MANAGED_GUILD), "valid", origin).await;
        assert_eq!(owned.status(), StatusCode::OK);
        assert!(
            !store
                .lock()
                .unwrap()
                .is_guild_premium(MANAGED_GUILD, 1_000)
                .unwrap()
        );

        let activate = seat_request(
            &app,
            Method::PUT,
            Some(OTHER_MANAGED_GUILD),
            "valid",
            origin,
        )
        .await;
        assert_eq!(activate.status(), StatusCode::OK);
        let account = app
            .oneshot(
                Request::builder()
                    .uri("/api/me/premium")
                    .header(header::AUTHORIZATION, "Bearer valid")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let body = to_bytes(account.into_body(), 4096).await.unwrap();
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&body).unwrap()["pass"]["servers"],
            json!([{"id": OTHER_MANAGED_GUILD, "name": "QA"}])
        );
    }
}
