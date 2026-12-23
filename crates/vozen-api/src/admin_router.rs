//! HTTP compatibility surface for the owner admin console.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};

use axum::{
    Router,
    body::Bytes,
    extract::{DefaultBodyLimit, State},
    http::{HeaderMap, HeaderValue, Method, StatusCode, Uri, header},
    response::{IntoResponse, Response},
    routing::any,
};
use serde::Deserialize;
use serde_json::json;
use time::{Date, Month};
use vozen_store::utc_day_key_from_unix_millis;

use crate::admin_api::{AdminApi, AdminGrant, AdminGrantError, AdminRevoke};
use crate::web_analytics::CloudflareWebAnalyticsConfig;

const BODY_MAX_BYTES: usize = 4_000;
const API_RATE_MAX: usize = 30;
const API_RATE_WINDOW_MS: i64 = 10_000;
const LOGIN_RATE_MAX: usize = 6;
const LOGIN_RATE_WINDOW_MS: i64 = 10 * 60 * 1_000;
const RATE_MAX_ENTRIES: usize = 2_048;
const GROWTH_MAX_RANGE_DAYS: i32 = 90;

pub struct AdminRouterConfig {
    pub origin: String,
    pub api: Arc<AdminApi>,
    pub now: Arc<dyn Fn() -> i64 + Send + Sync>,
    /// Omitted until the server has a read-only Cloudflare token. The route
    /// remains owner-only either way and never returns configuration values.
    pub web_analytics: Option<CloudflareWebAnalyticsConfig>,
    pub giveaway_guild: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AdminRouterConfigError {
    Origin,
}

impl std::fmt::Display for AdminRouterConfigError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("admin API requires a valid exact panel origin")
    }
}
impl std::error::Error for AdminRouterConfigError {}

#[derive(Clone)]
struct AdminState {
    origin: HeaderValue,
    api: Arc<AdminApi>,
    now: Arc<dyn Fn() -> i64 + Send + Sync>,
    web_analytics: Option<CloudflareWebAnalyticsConfig>,
    giveaway_guild: Option<String>,
    rate: Arc<Mutex<HashMap<String, RateState>>>,
    login_rate: Arc<Mutex<HashMap<String, RateState>>>,
}

#[derive(Clone, Copy)]
struct RateState {
    count: usize,
    reset: i64,
}

pub fn admin_router(config: AdminRouterConfig) -> Result<Router, AdminRouterConfigError> {
    let origin =
        HeaderValue::from_str(&config.origin).map_err(|_| AdminRouterConfigError::Origin)?;
    Ok(Router::new()
        .route("/api/admin/login", any(admin_request))
        .route("/api/admin/passes", any(admin_request))
        .route("/api/admin/giveaways", any(admin_request))
        .route("/api/admin/guilds", any(admin_request))
        .route("/api/admin/toptalkers", any(admin_request))
        .route("/api/admin/metrics", any(admin_request))
        .route("/api/admin/growth", any(admin_request))
        .route("/api/admin/web-analytics", any(admin_request))
        .route("/api/admin/grant", any(admin_request))
        .route("/api/admin/revoke", any(admin_request))
        .route("/api/admin/privacy/block", any(admin_request))
        .layer(DefaultBodyLimit::max(BODY_MAX_BYTES))
        .with_state(AdminState {
            origin,
            api: config.api,
            now: config.now,
            web_analytics: config.web_analytics,
            giveaway_guild: config.giveaway_guild,
            rate: Arc::new(Mutex::new(HashMap::new())),
            login_rate: Arc::new(Mutex::new(HashMap::new())),
        }))
}

async fn admin_request(
    State(state): State<AdminState>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if !state.api.enabled() {
        return response(StatusCode::NOT_FOUND, json!({"error":"not_found"}), &state);
    }
    if method == Method::OPTIONS {
        return preflight(&state);
    }
    let path = uri.path();
    let bearer = bearer_token(&headers);
    if path == "/api/admin/login" {
        if method != Method::POST {
            return response(
                StatusCode::METHOD_NOT_ALLOWED,
                json!({"error":"method_not_allowed"}),
                &state,
            );
        }
        let now = (state.now)();
        if rate_limited(
            &state.login_rate,
            &headers,
            now,
            LOGIN_RATE_MAX,
            LOGIN_RATE_WINDOW_MS,
        ) {
            return response(
                StatusCode::TOO_MANY_REQUESTS,
                json!({"error":"rate_limited"}),
                &state,
            );
        }
        return match state.api.login(bearer).await {
            Some(login) => response(
                StatusCode::OK,
                serde_json::to_value(login).unwrap_or_else(|_| json!({"error":"internal"})),
                &state,
            ),
            None => response(StatusCode::FORBIDDEN, json!({"error":"denied"}), &state),
        };
    }
    let now = (state.now)();
    if rate_limited(&state.rate, &headers, now, API_RATE_MAX, API_RATE_WINDOW_MS) {
        return response(
            StatusCode::TOO_MANY_REQUESTS,
            json!({"error":"rate_limited"}),
            &state,
        );
    }
    if state.api.authorize(bearer).is_none() {
        return response(StatusCode::FORBIDDEN, json!({"error":"forbidden"}), &state);
    }
    if path == "/api/admin/giveaways" {
        let Some(guild) = &state.giveaway_guild else {
            return response(
                StatusCode::SERVICE_UNAVAILABLE,
                json!({"error":"giveaway_disabled"}),
                &state,
            );
        };
        let result = match method {
            Method::GET => state
                .api
                .giveaways(guild)
                .map(|campaigns| json!({"campaigns":campaigns})),
            Method::POST => {
                let Ok(action) = serde_json::from_slice(&body) else {
                    return response(
                        StatusCode::BAD_REQUEST,
                        json!({"error":"invalid_giveaway"}),
                        &state,
                    );
                };
                match state.api.giveaway_action(guild, action, now) {
                    Ok(Some(id)) => Ok(json!({"id":id})),
                    Ok(None) => {
                        return response(
                            StatusCode::CONFLICT,
                            json!({"error":"invalid_giveaway_state"}),
                            &state,
                        );
                    }
                    Err(error) => Err(error),
                }
            }
            _ => {
                return response(
                    StatusCode::METHOD_NOT_ALLOWED,
                    json!({"error":"method_not_allowed"}),
                    &state,
                );
            }
        };
        return match result {
            Ok(value) => response(StatusCode::OK, value, &state),
            Err(_) => response(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({"error":"internal"}),
                &state,
            ),
        };
    }
    match (path, method) {
        ("/api/admin/passes", Method::GET) => match state.api.list_passes_with_profiles().await {
            Ok(value) => response(
                StatusCode::OK,
                serde_json::to_value(value).unwrap_or_else(|_| json!({"error":"internal"})),
                &state,
            ),
            Err(_) => response(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({"error":"internal"}),
                &state,
            ),
        },
        ("/api/admin/guilds", Method::GET) => match state.api.list_guilds_with_history() {
            Ok(guilds) => response(
                StatusCode::OK,
                serde_json::to_value(guilds).unwrap_or_else(|_| json!({"error":"internal"})),
                &state,
            ),
            Err(_) => response(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({"error":"internal"}),
                &state,
            ),
        },
        ("/api/admin/toptalkers", Method::GET) => match state.api.list_top_talkers().await {
            Ok(talkers) => response(StatusCode::OK, json!({"talkers":talkers}), &state),
            Err(_) => response(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({"error":"internal"}),
                &state,
            ),
        },
        ("/api/admin/metrics", Method::GET) => {
            // The reading walks folders and starts a process, so it never runs on an async thread.
            let api = state.api.clone();
            match tokio::task::spawn_blocking(move || api.system_metrics()).await {
                Ok(metrics) => response(
                    StatusCode::OK,
                    serde_json::to_value(metrics).unwrap_or_else(|_| json!({"error":"internal"})),
                    &state,
                ),
                Err(_) => response(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    json!({"error":"internal"}),
                    &state,
                ),
            }
        }
        ("/api/admin/growth", Method::GET) => {
            let Ok((commands, from_day, to_day)) = growth_query(&uri, (state.now)()) else {
                return response(
                    StatusCode::BAD_REQUEST,
                    json!({"error":"bad_range"}),
                    &state,
                );
            };
            if commands {
                // The report adds up many rows, so it never runs on an async thread.
                let api = state.api.clone();
                let report = move || api.command_usage(&from_day, &to_day);
                let Ok(Ok(usage)) = tokio::task::spawn_blocking(report).await else {
                    return response(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        json!({"error":"internal"}),
                        &state,
                    );
                };
                return response(
                    StatusCode::OK,
                    serde_json::to_value(usage).unwrap_or_else(|_| json!({"error":"internal"})),
                    &state,
                );
            }
            match state.api.growth(&from_day, &to_day) {
                Ok(growth) => response(
                    StatusCode::OK,
                    serde_json::to_value(growth).unwrap_or_else(|_| json!({"error":"internal"})),
                    &state,
                ),
                Err(_) => response(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    json!({"error":"internal"}),
                    &state,
                ),
            }
        }
        ("/api/admin/web-analytics", Method::GET) => {
            let query = uri.query().unwrap_or_default();
            let Ok((from_day, to_day)) = growth_range(query, (state.now)()) else {
                return response(
                    StatusCode::BAD_REQUEST,
                    json!({"error":"bad_range"}),
                    &state,
                );
            };
            let Some(web_analytics) = state.web_analytics.as_ref() else {
                return response(
                    StatusCode::SERVICE_UNAVAILABLE,
                    json!({"error":"web_analytics_unavailable"}),
                    &state,
                );
            };
            match web_analytics.fetch(&from_day, &to_day, (state.now)()).await {
                Ok(value) => response(
                    StatusCode::OK,
                    serde_json::to_value(value).unwrap_or_else(|_| json!({"error":"internal"})),
                    &state,
                ),
                Err(_) => response(
                    StatusCode::BAD_GATEWAY,
                    json!({"error":"web_analytics_unavailable"}),
                    &state,
                ),
            }
        }
        ("/api/admin/grant", Method::POST) => grant(body, &state),
        ("/api/admin/revoke", Method::POST) => revoke(body, &state),
        ("/api/admin/privacy/block", Method::POST) => privacy_block(body, &state),
        (
            "/api/admin/passes"
            | "/api/admin/guilds"
            | "/api/admin/toptalkers"
            | "/api/admin/metrics"
            | "/api/admin/growth"
            | "/api/admin/web-analytics"
            | "/api/admin/grant"
            | "/api/admin/revoke"
            | "/api/admin/privacy/block",
            _,
        ) => response(
            StatusCode::METHOD_NOT_ALLOWED,
            json!({"error":"method_not_allowed"}),
            &state,
        ),
        _ => response(StatusCode::NOT_FOUND, json!({"error":"not_found"}), &state),
    }
}

#[derive(Debug, Deserialize)]
struct GrantBody {
    kind: Option<String>,
    id: Option<String>,
    days: Option<i64>,
    seats: Option<i64>,
}

fn grant(body: Bytes, state: &AdminState) -> Response {
    let Ok(input) = serde_json::from_slice::<GrantBody>(&body) else {
        return response(
            StatusCode::BAD_REQUEST,
            json!({"error":"bad_request"}),
            state,
        );
    };
    let (Some(kind), Some(id), Some(days)) = (input.kind, input.id, input.days) else {
        return response(
            StatusCode::BAD_REQUEST,
            json!({"error":"bad_request"}),
            state,
        );
    };
    let grant = match kind.as_str() {
        "plus" => AdminGrant::Plus { id, days },
        "premium" => match input.seats {
            Some(seats) => AdminGrant::Premium { id, days, seats },
            None => return response(StatusCode::BAD_REQUEST, json!({"error":"bad_seats"}), state),
        },
        _ => return response(StatusCode::BAD_REQUEST, json!({"error":"bad_kind"}), state),
    };
    match state.api.grant(grant) {
        Ok(expires_at) => response(
            StatusCode::OK,
            json!({"ok":true,"expiresAt":expires_at}),
            state,
        ),
        Err(AdminGrantError::Store) => response(
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({"error":"internal"}),
            state,
        ),
        Err(error) => response(
            StatusCode::BAD_REQUEST,
            json!({"error":grant_error(error)}),
            state,
        ),
    }
}

/// Owner-only under-13 procedure: `{"id":"<discord user id>","action":"erase_and_block"}` erases
/// the user's data and blocks the account; `"action":"unblock"` lifts a mistaken block.
fn privacy_block(body: Bytes, state: &AdminState) -> Response {
    #[derive(Deserialize)]
    struct BlockBody {
        id: Option<String>,
        action: Option<String>,
    }
    let Ok(BlockBody {
        id: Some(id),
        action: Some(action),
    }) = serde_json::from_slice::<BlockBody>(&body)
    else {
        return response(
            StatusCode::BAD_REQUEST,
            json!({"error":"bad_request"}),
            state,
        );
    };
    let result = match action.as_str() {
        "erase_and_block" => state.api.erase_and_block_minor(&id),
        "unblock" => state.api.unblock_processing(&id),
        _ => {
            return response(
                StatusCode::BAD_REQUEST,
                json!({"error":"bad_action"}),
                state,
            );
        }
    };
    match result {
        Ok(ok) => response(StatusCode::OK, json!({"ok":ok}), state),
        Err(AdminGrantError::BadId) => {
            response(StatusCode::BAD_REQUEST, json!({"error":"bad_id"}), state)
        }
        Err(_) => response(
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({"error":"internal"}),
            state,
        ),
    }
}

fn revoke(body: Bytes, state: &AdminState) -> Response {
    #[derive(Deserialize)]
    struct RevokeBody {
        kind: Option<String>,
        id: Option<String>,
    }
    let Ok(input) = serde_json::from_slice::<RevokeBody>(&body) else {
        return response(
            StatusCode::BAD_REQUEST,
            json!({"error":"bad_request"}),
            state,
        );
    };
    let (Some(kind), Some(id)) = (input.kind, input.id) else {
        return response(
            StatusCode::BAD_REQUEST,
            json!({"error":"bad_request"}),
            state,
        );
    };
    let revoke = match kind.as_str() {
        "plus" => AdminRevoke::Plus { id },
        "premium" => AdminRevoke::Premium { id },
        _ => {
            return response(
                StatusCode::BAD_REQUEST,
                json!({"error":"bad_request"}),
                state,
            );
        }
    };
    match state.api.revoke(revoke) {
        Ok(ok) => response(StatusCode::OK, json!({"ok":ok}), state),
        Err(_) => response(
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({"error":"internal"}),
            state,
        ),
    }
}

fn grant_error(error: AdminGrantError) -> &'static str {
    match error {
        AdminGrantError::BadId => "bad_id",
        AdminGrantError::BadDays => "bad_days",
        AdminGrantError::BadSeats => "bad_seats",
        AdminGrantError::Store => "internal",
    }
}

/// Only the growth route has a second view, and true asks for it. The view is taken out before the
/// range check, which the web analytics share and which refuses every other name.
fn growth_query(uri: &Uri, now: i64) -> Result<(bool, String, String), ()> {
    let (views, range): (Vec<&str>, Vec<&str>) = uri
        .query()
        .unwrap_or_default()
        .split('&')
        .partition(|pair| pair.starts_with("view="));
    let commands = match views.as_slice() {
        [] => false,
        ["view=commands"] => true,
        _ => return Err(()),
    };
    let (from, to) = growth_range(&range.join("&"), now)?;
    Ok((commands, from, to))
}

fn growth_range(query: &str, now: i64) -> Result<(String, String), ()> {
    let mut from = None;
    let mut to = None;
    let mut product = None;
    for pair in query.split('&').filter(|pair| !pair.is_empty()) {
        let Some((key, value)) = pair.split_once('=') else {
            return Err(());
        };
        match key {
            "from" if from.replace(value).is_none() => {}
            "to" if to.replace(value).is_none() => {}
            "product" if product.replace(value).is_none() && value == "tts" => {}
            _ => return Err(()),
        }
    }
    let to = to
        .map(str::to_owned)
        .unwrap_or_else(|| utc_day_key_from_unix_millis(now));
    let to_date = parse_utc_day(&to).ok_or(())?;
    let from = from.map(str::to_owned).unwrap_or_else(|| {
        Date::from_julian_day(to_date.to_julian_day() - 6)
            .expect("six days before a valid date")
            .to_string()
    });
    let from_date = parse_utc_day(&from).ok_or(())?;
    let range = to_date.to_julian_day() - from_date.to_julian_day();
    if !(0..GROWTH_MAX_RANGE_DAYS).contains(&range) {
        return Err(());
    }
    Ok((from, to))
}

fn parse_utc_day(value: &str) -> Option<Date> {
    let mut parts = value.split('-');
    let year = parts.next()?.parse::<i32>().ok()?;
    let month = parts.next()?.parse::<u8>().ok()?;
    let day = parts.next()?.parse::<u8>().ok()?;
    if parts.next().is_some() || value.len() != 10 {
        return None;
    }
    Date::from_calendar_date(year, Month::try_from(month).ok()?, day).ok()
}

fn bearer_token(headers: &HeaderMap) -> Option<&str> {
    headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

fn client_ip(headers: &HeaderMap) -> String {
    headers
        .get("x-forwarded-for")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.rsplit(',').next())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or("unknown")
        .to_owned()
}

fn rate_limited(
    bucket: &Arc<Mutex<HashMap<String, RateState>>>,
    headers: &HeaderMap,
    now: i64,
    max: usize,
    window: i64,
) -> bool {
    let Ok(mut bucket) = bucket.lock() else {
        return true;
    };
    bucket.retain(|_, state| state.reset > now);
    let ip = client_ip(headers);
    if !bucket.contains_key(&ip)
        && bucket.len() >= RATE_MAX_ENTRIES
        && let Some(oldest) = bucket
            .iter()
            .min_by_key(|(_, state)| state.reset)
            .map(|(ip, _)| ip.clone())
    {
        bucket.remove(&oldest);
    }
    let state = bucket.entry(ip).or_insert(RateState {
        count: 0,
        reset: now + window,
    });
    state.count += 1;
    state.count > max
}

fn preflight(state: &AdminState) -> Response {
    let mut response = StatusCode::NO_CONTENT.into_response();
    common_headers(response.headers_mut(), state);
    let headers = response.headers_mut();
    headers.insert(
        header::ACCESS_CONTROL_ALLOW_METHODS,
        HeaderValue::from_static("GET, POST, OPTIONS"),
    );
    headers.insert(
        header::ACCESS_CONTROL_ALLOW_HEADERS,
        HeaderValue::from_static("Authorization, Content-Type"),
    );
    headers.insert(
        header::ACCESS_CONTROL_MAX_AGE,
        HeaderValue::from_static("600"),
    );
    response
}

fn response(status: StatusCode, body: serde_json::Value, state: &AdminState) -> Response {
    let mut response = (status, axum::Json(body)).into_response();
    common_headers(response.headers_mut(), state);
    response
}

fn common_headers(headers: &mut HeaderMap, state: &AdminState) {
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
    use crate::admin_api::{
        AdminActiveVoiceServer, AdminApiConfig, AdminAuthorization, AdminAuthorizationResolver,
        AdminDatabaseUsageSample, AdminSystemMetrics,
    };
    use async_trait::async_trait;
    use axum::{body::Body, body::to_bytes, http::Request};
    use std::{
        collections::BTreeSet,
        time::{SystemTime, UNIX_EPOCH},
    };
    use tower::ServiceExt;
    use vozen_store::{
        CommandKind, CommandOutcome, CommandRefusal, CommandRun, RegisteredCommand, SqliteStore,
    };

    const OWNER: &str = "100000000000000001";
    const CLIENT: &str = "100000000000000003";
    const SECRET: &str = "sess-secret-abcdefghijklmnopqrstuvwxyz";
    const NOW: i64 = 1_700_000_000_000;

    struct Resolver;
    #[async_trait]
    impl AdminAuthorizationResolver for Resolver {
        async fn resolve_authorization(&self, bearer: &str) -> Option<AdminAuthorization> {
            (bearer == "owner-token").then(|| AdminAuthorization {
                user_id: OWNER.into(),
                application_id: CLIENT.into(),
            })
        }
    }

    fn router() -> Router {
        router_with_giveaways(None)
    }

    fn router_with_giveaways(giveaway_guild: Option<String>) -> Router {
        router_with_store(
            giveaway_guild,
            Arc::new(Mutex::new(SqliteStore::open_in_memory().expect("store"))),
        )
    }

    fn router_with_store(giveaway_guild: Option<String>, store: Arc<Mutex<SqliteStore>>) -> Router {
        router_with_metrics(giveaway_guild, store, || AdminSystemMetrics {
            product_bytes: 98_765,
            database_bytes: 12_345,
            volume_total_bytes: Some(100_000),
            volume_used_bytes: Some(25_000),
            volume_available_bytes: Some(75_000),
            active_voice_sessions: 3,
            active_voice_servers: vec![AdminActiveVoiceServer {
                name: "Servidor de teste".into(),
            }],
            database_history: vec![AdminDatabaseUsageSample {
                day: "2026-07-23".into(),
                product_bytes: 98_765,
                database_bytes: 12_345,
                volume_total_bytes: Some(100_000),
                volume_used_bytes: Some(25_000),
            }],
            supabase: None,
            postgres_outbox: None,
        })
    }

    fn router_with_metrics(
        giveaway_guild: Option<String>,
        store: Arc<Mutex<SqliteStore>>,
        system_metrics: impl Fn() -> AdminSystemMetrics + Send + Sync + 'static,
    ) -> Router {
        let api = Arc::new(AdminApi::new(AdminApiConfig {
            store,
            resolver: Arc::new(Resolver),
            now: Arc::new(|| NOW),
            admin_session_secret: Some(SECRET.into()),
            owner_id: Some(OWNER.into()),
            admin_client_id: Some(CLIENT.into()),
            session_ttl_seconds: None,
            log: Arc::new(|_| {}),
            resolve_guilds: None,
            resolve_talker_profiles: None,
            local_day: Arc::new(|| "2026-07-23".into()),
            system_metrics: Some(Arc::new(system_metrics)),
            commands: vec![
                RegisteredCommand {
                    name: "join".into(),
                    kind: CommandKind::Slash,
                    restricted: false,
                },
                RegisteredCommand {
                    name: "Speak".into(),
                    kind: CommandKind::Menu,
                    restricted: false,
                },
            ],
        }));
        admin_router(AdminRouterConfig {
            origin: "https://admin.example.com".into(),
            api,
            now: Arc::new(|| NOW),
            web_analytics: None,
            giveaway_guild,
        })
        .expect("router")
    }

    #[tokio::test]
    async fn giveaways_are_owner_only_and_round_trip_a_draft() {
        let app = router_with_giveaways(Some("123456789012345678".into()));
        let unauthorized = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/admin/giveaways")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(unauthorized.status(), StatusCode::FORBIDDEN);

        let login = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/admin/login")
                    .header("authorization", "Bearer owner-token")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let login: serde_json::Value =
            serde_json::from_slice(&to_bytes(login.into_body(), BODY_MAX_BYTES).await.unwrap())
                .unwrap();
        let bearer = format!("Bearer {}", login["token"].as_str().unwrap());
        let draft = json!({
            "action":"save","request_id":"ea01298f-a728-489a-9639-856befd711cc","channel_id":"234567890123456789",
            "plan":"premium","seats":2,"days":30,"winner_count":2,"starts_at":0,"ends_at":NOW+3_600_000,
            "claim_hours":48,"title":"Fixture","description":""
        });
        for _ in 0..2 {
            let saved = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri("/api/admin/giveaways")
                        .header("authorization", &bearer)
                        .body(Body::from(draft.to_string()))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(saved.status(), StatusCode::OK);
        }
        let retried = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/admin/giveaways")
                    .header("authorization", &bearer)
                    .body(Body::from(r#"{"action":"retry","id":999}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(retried.status(), StatusCode::CONFLICT);
        let listed = app
            .oneshot(
                Request::builder()
                    .uri("/api/admin/giveaways")
                    .header("authorization", bearer)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let listed: serde_json::Value =
            serde_json::from_slice(&to_bytes(listed.into_body(), BODY_MAX_BYTES).await.unwrap())
                .unwrap();
        let campaigns = listed["campaigns"].as_array().unwrap();
        assert_eq!(campaigns.len(), 1);
        assert_eq!(campaigns[0]["status"], "draft");
        assert_eq!(campaigns[0]["guild_id"], "123456789012345678");
    }

    #[tokio::test]
    async fn login_is_owner_only_and_passes_requires_the_signed_session() {
        let app = router();
        let login = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/admin/login")
                    .header("authorization", "Bearer owner-token")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .expect("login");
        assert_eq!(login.status(), StatusCode::OK);
        let login_body: serde_json::Value =
            serde_json::from_slice(&to_bytes(login.into_body(), BODY_MAX_BYTES).await.unwrap())
                .unwrap();
        let token = login_body["token"].as_str().expect("session token");

        let bare = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/admin/passes")
                    .header("authorization", "Bearer owner-token")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .expect("bare session response");
        assert_eq!(bare.status(), StatusCode::FORBIDDEN);

        let passes = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/admin/passes")
                    .header("authorization", format!("Bearer {token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .expect("passes");
        assert_eq!(passes.status(), StatusCode::OK);
        let body: serde_json::Value =
            serde_json::from_slice(&to_bytes(passes.into_body(), BODY_MAX_BYTES).await.unwrap())
                .unwrap();
        assert_eq!(body, json!({"plus":[],"passes":[],"pending":[]}));

        let metrics = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/admin/metrics")
                    .header("authorization", format!("Bearer {token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .expect("metrics");
        assert_eq!(metrics.status(), StatusCode::OK);
        let body: serde_json::Value =
            serde_json::from_slice(&to_bytes(metrics.into_body(), BODY_MAX_BYTES).await.unwrap())
                .unwrap();
        assert_eq!(
            body,
            json!({
                "productBytes": 98_765,
                "databaseBytes": 12_345,
                "volumeTotalBytes": 100_000,
                "volumeUsedBytes": 25_000,
                "volumeAvailableBytes": 75_000,
                "activeVoiceSessions": 3,
                "activeVoiceServers": [{"name": "Servidor de teste"}],
                "databaseHistory": [{
                    "day": "2026-07-23",
                    "productBytes": 98_765,
                    "databaseBytes": 12_345,
                    "volumeTotalBytes": 100_000,
                    "volumeUsedBytes": 25_000
                }]
            })
        );

        let growth = app
            .oneshot(
                Request::builder()
                    .uri("/api/admin/growth?from=2023-11-10&to=2023-11-16")
                    .header("authorization", format!("Bearer {token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .expect("growth");
        assert_eq!(growth.status(), StatusCode::OK);
        let growth: serde_json::Value =
            serde_json::from_slice(&to_bytes(growth.into_body(), BODY_MAX_BYTES).await.unwrap())
                .unwrap();
        assert_eq!(growth["currentGuilds"], 0);
        assert_eq!(growth["baselineGuilds"], 0);
        assert_eq!(growth["measurementStartedOn"], serde_json::Value::Null);
        assert_eq!(growth["configuredGuilds"], 0);
        assert_eq!(growth["usedGuilds"], 0);
        assert_eq!(growth["votes"], 0);
        assert_eq!(growth["daily"], json!([]));
    }

    #[tokio::test]
    async fn metrics_run_off_the_async_threads_and_a_failure_is_a_server_error() {
        for fails in [false, true] {
            let async_thread = std::thread::current().id();
            let store = Arc::new(Mutex::new(SqliteStore::open_in_memory().expect("store")));
            let app = router_with_metrics(None, store, move || {
                assert!(!fails, "synthetic metrics failure");
                AdminSystemMetrics {
                    active_voice_sessions: u64::from(std::thread::current().id() != async_thread),
                    ..AdminSystemMetrics::default()
                }
            });
            let login = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri("/api/admin/login")
                        .header("authorization", "Bearer owner-token")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .expect("login");
            let login: serde_json::Value =
                serde_json::from_slice(&to_bytes(login.into_body(), BODY_MAX_BYTES).await.unwrap())
                    .unwrap();
            let metrics = app
                .oneshot(
                    Request::builder()
                        .uri("/api/admin/metrics")
                        .header(
                            "authorization",
                            format!("Bearer {}", login["token"].as_str().unwrap()),
                        )
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .expect("metrics");
            if fails {
                assert_eq!(metrics.status(), StatusCode::INTERNAL_SERVER_ERROR);
                continue;
            }
            assert_eq!(metrics.status(), StatusCode::OK);
            let body: serde_json::Value = serde_json::from_slice(
                &to_bytes(metrics.into_body(), BODY_MAX_BYTES).await.unwrap(),
            )
            .unwrap();
            assert_eq!(body["activeVoiceSessions"], 1);
        }
    }

    /// Signs the owner in and returns the authorization header.
    async fn owner_session(app: &Router) -> String {
        let login = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/admin/login")
                    .header("authorization", "Bearer owner-token")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .expect("login");
        let login: serde_json::Value =
            serde_json::from_slice(&to_bytes(login.into_body(), BODY_MAX_BYTES).await.unwrap())
                .unwrap();
        format!("Bearer {}", login["token"].as_str().expect("token"))
    }

    async fn get(app: &Router, uri: &str, authorization: &str) -> (StatusCode, serde_json::Value) {
        let answer = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(uri)
                    .header("authorization", authorization)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .expect("answer");
        let status = answer.status();
        let body = to_bytes(answer.into_body(), usize::MAX).await.unwrap();
        (status, serde_json::from_slice(&body).unwrap())
    }

    #[tokio::test]
    async fn the_commands_view_is_owner_only_and_refuses_every_other_view() {
        let app = router();
        let commands = "/api/admin/growth?view=commands";
        assert_eq!(get(&app, commands, "").await.0, StatusCode::FORBIDDEN);

        let owner = owner_session(&app).await;
        let (status, body) = get(&app, commands, &owner).await;
        assert_eq!(status, StatusCode::OK);
        // Without days it covers the same seven days as the growth answer.
        assert_eq!(body["from"], "2023-11-08");
        assert_eq!(body["to"], "2023-11-14");

        for query in [
            "growth?view",
            "growth?view=",
            "growth?view=other",
            "growth?view=commands&view=commands",
            "growth?view=commands&view=other",
            "growth?view=commands&product=music",
            "growth?view=commands&from=2023-08-01&to=2023-11-14",
            "growth?view=commands&from=2023-11-14&to=2023-11-13",
            // The web analytics share the range check and have no views.
            "web-analytics?view=commands",
        ] {
            let (status, body) = get(&app, &format!("/api/admin/{query}"), &owner).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{query}");
            assert_eq!(body, json!({"error":"bad_range"}), "{query}");
        }

        let (status, growth) = get(&app, "/api/admin/growth?product=tts", &owner).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(growth["currentGuilds"], 0);
        assert!(growth.get("view").is_none());
        assert!(growth.get("commands").is_none());
    }

    #[tokio::test]
    async fn the_commands_view_has_the_agreed_shape() {
        let store = Arc::new(Mutex::new(SqliteStore::open_in_memory().expect("store")));
        // The counting starts on the real day, so this report needs real days too.
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
        let now = i64::try_from(now.as_millis()).unwrap();
        let today = utc_day_key_from_unix_millis(now);
        let yesterday = utc_day_key_from_unix_millis(now - 24 * 60 * 60 * 1_000);
        {
            let store = store.lock().unwrap();
            let guild_id = "100000000000000009";
            store.record_guild_join(guild_id, None, now).expect("join");
            store
                .record_command_run(
                    CommandRun {
                        guild_id: Some(guild_id),
                        kind: CommandKind::Slash,
                        command: "join",
                        outcome: CommandOutcome::Refused(CommandRefusal::NotInCall),
                    },
                    now,
                )
                .expect("run");
            store.record_guild_departure(guild_id, now).expect("leave");
        }
        let app = router_with_store(None, store);
        let owner = owner_session(&app).await;
        let uri =
            format!("/api/admin/growth?view=commands&product=tts&from={yesterday}&to={today}");
        let (status, body) = get(&app, &uri, &owner).await;
        assert_eq!(status, StatusCode::OK);

        let names: BTreeSet<&str> = body
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(
            names,
            BTreeSet::from([
                "view",
                "product",
                "from",
                "to",
                "updatedAt",
                "startedOn",
                "serversFrom",
                "totals",
                "commands",
                "funnel",
                "firstCommands",
                "lastCommands",
            ])
        );
        assert_eq!(body["view"], "commands");
        assert_eq!(body["product"], "tts");
        assert_eq!(body["from"], yesterday);
        assert_eq!(body["to"], today);
        assert_eq!(body["updatedAt"], NOW);
        assert_eq!(body["startedOn"], today);
        assert_eq!(body["serversFrom"], yesterday);
        assert_eq!(
            body["totals"],
            json!({
                "runs": 1, "previousRuns": null, "ok": 0, "refused": 1, "failed": 0, "servers": 1
            })
        );
        assert_eq!(
            body["commands"][0],
            json!({
                "name": "join", "kind": "slash", "registered": true, "restricted": false,
                "runs": 1, "previousRuns": null, "servers": 1, "ok": 0, "refused": 1, "failed": 0,
                "reasons": [{"outcome": "refused", "reason": "not_in_call", "runs": 1}],
                "lastUsedOn": today, "daily": [{"day": today, "runs": 1}]
            })
        );
        // A registered command that nobody used is listed too.
        assert_eq!(
            body["commands"][1],
            json!({
                "name": "Speak", "kind": "menu", "registered": true, "restricted": false,
                "runs": 0, "previousRuns": null, "servers": 0, "ok": 0, "refused": 0, "failed": 0,
                "reasons": [], "lastUsedOn": null, "daily": []
            })
        );
        assert_eq!(
            body["funnel"],
            json!({
                "from": today, "added": 1, "firstCommand": 1, "setup": 0, "firstUse": 0,
                "weekLater": 0, "weekLaterEligible": 0, "left": 1, "leftSameDay": 1
            })
        );
        assert_eq!(
            body["firstCommands"],
            json!([{"name": "join", "kind": "slash", "servers": 1}])
        );
        assert_eq!(
            body["lastCommands"],
            json!([{"name": "join", "kind": "slash", "outcome": "refused", "servers": 1}])
        );
    }

    #[tokio::test]
    async fn web_analytics_is_owner_only_and_fails_closed_when_unconfigured() {
        let app = router();
        let denied = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/admin/web-analytics?from=2023-11-10&to=2023-11-16")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .expect("denied response");
        assert_eq!(denied.status(), StatusCode::FORBIDDEN);
        let login = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/admin/login")
                    .header("authorization", "Bearer owner-token")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .expect("login response");
        let login: serde_json::Value =
            serde_json::from_slice(&to_bytes(login.into_body(), BODY_MAX_BYTES).await.unwrap())
                .unwrap();
        let token = login["token"].as_str().expect("session token");
        let unavailable = app
            .oneshot(
                Request::builder()
                    .uri("/api/admin/web-analytics?from=2023-11-10&to=2023-11-16")
                    .header("authorization", format!("Bearer {token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .expect("unavailable response");
        assert_eq!(unavailable.status(), StatusCode::SERVICE_UNAVAILABLE);
        let body: serde_json::Value = serde_json::from_slice(
            &to_bytes(unavailable.into_body(), BODY_MAX_BYTES)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(body, json!({"error":"web_analytics_unavailable"}));
    }

    #[tokio::test]
    async fn grant_and_revoke_keep_http_error_contract() {
        let app = router();
        let login = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/admin/login")
                    .header("authorization", "Bearer owner-token")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let body: serde_json::Value =
            serde_json::from_slice(&to_bytes(login.into_body(), BODY_MAX_BYTES).await.unwrap())
                .unwrap();
        let token = body["token"].as_str().unwrap().to_owned();
        let grant = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/admin/grant")
                    .header("authorization", format!("Bearer {token}"))
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"kind":"plus","id":"111","days":30}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(grant.status(), StatusCode::OK);
        let bad = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/admin/revoke")
                    .header("authorization", format!("Bearer {token}"))
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"kind":"plus","id":"bad"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(bad.status(), StatusCode::OK);
        let bad_body: serde_json::Value =
            serde_json::from_slice(&to_bytes(bad.into_body(), BODY_MAX_BYTES).await.unwrap())
                .unwrap();
        assert_eq!(bad_body, json!({"ok":false}));
    }
    #[tokio::test]
    async fn privacy_block_is_owner_only_erases_and_blocks_and_can_be_lifted() {
        const CHILD: &str = "123456789012345678";
        let store = Arc::new(Mutex::new(SqliteStore::open_in_memory().expect("store")));
        store
            .lock()
            .unwrap()
            .set_opt_out("guild", CHILD)
            .expect("seed personal row");
        let app = router_with_store(None, store.clone());
        let post = |bearer: String, body: &'static str| {
            Request::builder()
                .method("POST")
                .uri("/api/admin/privacy/block")
                .header("authorization", bearer)
                .header("content-type", "application/json")
                .body(Body::from(body))
                .unwrap()
        };
        let body = r#"{"id":"123456789012345678","action":"erase_and_block"}"#;
        let anonymous = app
            .clone()
            .oneshot(post("Bearer nobody".into(), body))
            .await
            .unwrap();
        assert_eq!(anonymous.status(), StatusCode::FORBIDDEN);
        assert!(!store.lock().unwrap().is_processing_blocked(CHILD).unwrap());

        let login = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/admin/login")
                    .header("authorization", "Bearer owner-token")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let login: serde_json::Value =
            serde_json::from_slice(&to_bytes(login.into_body(), BODY_MAX_BYTES).await.unwrap())
                .unwrap();
        let bearer = format!("Bearer {}", login["token"].as_str().unwrap());

        let blocked = app
            .clone()
            .oneshot(post(bearer.clone(), body))
            .await
            .unwrap();
        assert_eq!(blocked.status(), StatusCode::OK);
        assert!(store.lock().unwrap().is_processing_blocked(CHILD).unwrap());
        assert!(!store.lock().unwrap().is_opted_out("guild", CHILD).unwrap());

        let bad = app
            .clone()
            .oneshot(post(
                bearer.clone(),
                r#"{"id":"x","action":"erase_and_block"}"#,
            ))
            .await
            .unwrap();
        assert_eq!(bad.status(), StatusCode::BAD_REQUEST);

        let lifted = app
            .oneshot(post(
                bearer,
                r#"{"id":"123456789012345678","action":"unblock"}"#,
            ))
            .await
            .unwrap();
        assert_eq!(lifted.status(), StatusCode::OK);
        assert!(!store.lock().unwrap().is_processing_blocked(CHILD).unwrap());
    }
}
