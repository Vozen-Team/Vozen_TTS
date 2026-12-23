//! Authenticated dashboard HTTP routes.
//!
//! The authorizer is deliberately separate from Discord's mutable gateway cache. A production
//! implementation must prove OAuth audience + `identify guilds`, Manage Guild/Administrator and
//! current bot presence before it returns `Allowed`; no configuration is read before that point.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::{SystemTime, UNIX_EPOCH},
};

use async_trait::async_trait;
use axum::{
    Router,
    body::to_bytes,
    extract::{Path, Request, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use serde::Serialize;
use serde_json::{Value, json};
use vozen_store::{
    ChannelProfile, ChannelProfilePatch, GuildConfig, SqliteStore, UserEngine, VoiceEffect,
    utc_day_key,
};

use crate::bot_profile::{DiscordBotProfile, MAX_PROFILE_BODY, ProfileEdit};
use crate::dashboard_validation::{
    ChannelProfileValidationOptions, InvalidChannelProfile, InvalidDashboardSetting,
    SanitizeChannelProfilePatch, SanitizeDashboardPatch, sanitize_channel_profile_patch,
    sanitize_dashboard_patch,
};

const MAX_DASHBOARD_BODY_BYTES: usize = 8_000;
const DASHBOARD_RATE_MAX: usize = 30;
const DASHBOARD_RATE_WINDOW_MS: i64 = 10_000;
const DASHBOARD_RATE_MAX_ENTRIES: usize = 2_048;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ManageableGuild {
    pub id: String,
    pub name: String,
    pub icon: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DashboardAccess<T> {
    Allowed(T),
    Unauthenticated,
    Forbidden,
    Unavailable,
}

#[async_trait]
pub trait DashboardAuthorizer: Send + Sync {
    /// Lists only guilds that pass all access checks; no raw Discord guild list is exposed.
    async fn manageable_guilds(&self, bearer: &str) -> DashboardAccess<Vec<ManageableGuild>>;
    /// Rechecks live access for each guild operation, even if a guild list was cached upstream.
    async fn authorize_guild(&self, bearer: &str, guild_id: &str) -> DashboardAccess<()>;
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DashboardOption {
    pub id: String,
    pub label: String,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub unavailable: bool,
}

#[derive(Debug, Clone, Default)]
pub struct DashboardOptions {
    pub channels: Vec<DashboardOption>,
    pub voices: Vec<DashboardOption>,
    pub locales: Vec<DashboardOption>,
    pub voice_channels: Vec<DashboardOption>,
    pub roles: Vec<DashboardOption>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DashboardOptionsError {
    Unavailable,
}

pub struct DashboardMemberProfile {
    pub name: String,
    pub avatar_url: String,
}

/// Data obtained from the live Discord client only after authorization. Errors fail closed.
#[async_trait]
pub trait DashboardOptionsProvider: Send + Sync {
    async fn options_for_guild(
        &self,
        guild_id: &str,
    ) -> Result<DashboardOptions, DashboardOptionsError>;

    async fn guild_member_profiles(
        &self,
        _guild_id: &str,
        _user_ids: &[String],
    ) -> HashMap<String, DashboardMemberProfile> {
        HashMap::new()
    }
}

pub struct DashboardApiConfig {
    pub origin: String,
    pub store: Arc<Mutex<SqliteStore>>,
    pub authorizer: Arc<dyn DashboardAuthorizer>,
    pub options: Arc<dyn DashboardOptionsProvider>,
    pub bot_profile: Option<DiscordBotProfile>,
}

#[derive(Clone)]
struct DashboardState {
    origin: HeaderValue,
    store: Arc<Mutex<SqliteStore>>,
    authorizer: Arc<dyn DashboardAuthorizer>,
    options: Arc<dyn DashboardOptionsProvider>,
    bot_profile: Option<DiscordBotProfile>,
    rate: Arc<Mutex<HashMap<String, RateState>>>,
}

#[derive(Clone, Copy)]
struct RateState {
    count: usize,
    reset: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DashboardApiConfigError {
    Origin,
}

impl std::fmt::Display for DashboardApiConfigError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("dashboard API requires a valid exact site origin")
    }
}

impl std::error::Error for DashboardApiConfigError {}

pub fn dashboard_router(config: DashboardApiConfig) -> Result<Router, DashboardApiConfigError> {
    let origin =
        HeaderValue::from_str(&config.origin).map_err(|_| DashboardApiConfigError::Origin)?;
    let state = DashboardState {
        origin,
        store: config.store,
        authorizer: config.authorizer,
        options: config.options,
        bot_profile: config.bot_profile,
        rate: Arc::new(Mutex::new(HashMap::new())),
    };
    Ok(Router::new()
        .route("/api/dashboard/guilds", get(list_guilds).options(preflight))
        .route(
            "/api/dashboard/guild/{guild_id}",
            get(get_guild).post(save_guild).options(preflight),
        )
        .route(
            "/api/dashboard/guild/{guild_id}/profile/{channel_id}",
            post(save_profile).delete(delete_profile).options(preflight),
        )
        .route(
            "/api/dashboard/guild/{guild_id}/bot-profile",
            get(get_bot_profile)
                .post(save_bot_profile)
                .options(preflight),
        )
        .with_state(state))
}

async fn bot_profile_access(
    state: &DashboardState,
    headers: &HeaderMap,
    guild_id: &str,
) -> Result<(), Response> {
    if rate_limited(state, headers) {
        return Err(error(StatusCode::TOO_MANY_REQUESTS, "rate_limited", state));
    }
    let Some(bearer) = bearer_token(headers) else {
        return Err(error(StatusCode::UNAUTHORIZED, "no_token", state));
    };
    if !valid_discord_id(guild_id) {
        return Err(error(StatusCode::BAD_REQUEST, "bad_guild", state));
    }
    authorize(state, bearer, guild_id).await
}

fn can_edit_bot_profile_images(state: &DashboardState, guild_id: &str) -> Option<bool> {
    state
        .store
        .lock()
        .ok()?
        .is_guild_premium(guild_id, now_ms())
        .ok()
}

async fn get_bot_profile(
    State(state): State<DashboardState>,
    Path(guild_id): Path<String>,
    headers: HeaderMap,
) -> Response {
    if let Err(response) = bot_profile_access(&state, &headers, &guild_id).await {
        return response;
    }
    let Some(profile) = &state.bot_profile else {
        return error(
            StatusCode::SERVICE_UNAVAILABLE,
            "profile_unavailable",
            &state,
        );
    };
    let Some(can_edit_images) = can_edit_bot_profile_images(&state, &guild_id) else {
        return error(StatusCode::SERVICE_UNAVAILABLE, "store_unavailable", &state);
    };
    match profile.read(&guild_id).await {
        Ok(mut profile) => {
            profile["canEditImages"] = json!(can_edit_images);
            json_response(StatusCode::OK, profile, &state)
        }
        Err(cause) => {
            let (status, code) = cause.response();
            error(status, code, &state)
        }
    }
}

async fn save_bot_profile(
    State(state): State<DashboardState>,
    Path(guild_id): Path<String>,
    request: Request,
) -> Response {
    let headers = request.headers();
    if headers.get(header::ORIGIN) != Some(&state.origin) {
        return error(StatusCode::FORBIDDEN, "bad_origin", &state);
    }
    if let Err(response) = bot_profile_access(&state, headers, &guild_id).await {
        return response;
    }
    let Some(profile) = &state.bot_profile else {
        return error(
            StatusCode::SERVICE_UNAVAILABLE,
            "profile_unavailable",
            &state,
        );
    };
    let Ok(_permit) = profile.uploads.try_acquire() else {
        return error(StatusCode::TOO_MANY_REQUESTS, "rate_limited", &state);
    };
    let body = match to_bytes(request.into_body(), MAX_PROFILE_BODY).await {
        Ok(body) => body,
        Err(_) => return error(StatusCode::PAYLOAD_TOO_LARGE, "too_large", &state),
    };
    let edit: ProfileEdit = match serde_json::from_slice(&body) {
        Ok(edit) => edit,
        Err(_) => return error(StatusCode::BAD_REQUEST, "bad_json", &state),
    };
    if edit.changes_images() {
        match can_edit_bot_profile_images(&state, &guild_id) {
            Some(true) => {}
            Some(false) => return error(StatusCode::FORBIDDEN, "premium_required", &state),
            None => return error(StatusCode::SERVICE_UNAVAILABLE, "store_unavailable", &state),
        }
    }
    match profile.update(&guild_id, edit).await {
        Ok(profile) => json_response(StatusCode::OK, profile, &state),
        Err(cause) => {
            let (status, code) = cause.response();
            error(status, code, &state)
        }
    }
}

async fn list_guilds(State(state): State<DashboardState>, headers: HeaderMap) -> Response {
    if rate_limited(&state, &headers) {
        return error(StatusCode::TOO_MANY_REQUESTS, "rate_limited", &state);
    }
    let Some(bearer) = bearer_token(&headers) else {
        return error(StatusCode::UNAUTHORIZED, "no_token", &state);
    };
    match state.authorizer.manageable_guilds(bearer).await {
        DashboardAccess::Allowed(guilds) => {
            json_response(StatusCode::OK, json!({"guilds":guilds}), &state)
        }
        DashboardAccess::Unauthenticated => {
            error(StatusCode::UNAUTHORIZED, "invalid_token", &state)
        }
        DashboardAccess::Forbidden => error(StatusCode::FORBIDDEN, "forbidden", &state),
        DashboardAccess::Unavailable => error(
            StatusCode::SERVICE_UNAVAILABLE,
            "authorization_unavailable",
            &state,
        ),
    }
}

async fn get_guild(
    State(state): State<DashboardState>,
    Path(guild_id): Path<String>,
    headers: HeaderMap,
) -> Response {
    if rate_limited(&state, &headers) {
        return error(StatusCode::TOO_MANY_REQUESTS, "rate_limited", &state);
    }
    let Some(bearer) = bearer_token(&headers) else {
        return error(StatusCode::UNAUTHORIZED, "no_token", &state);
    };
    if !valid_discord_id(&guild_id) {
        return error(StatusCode::BAD_REQUEST, "bad_guild", &state);
    }
    match authorize(&state, bearer, &guild_id).await {
        Ok(()) => match build_payload(&state, &guild_id).await {
            Ok(payload) => json_response(StatusCode::OK, payload, &state),
            Err(DashboardOptionsError::Unavailable) => {
                error(StatusCode::INTERNAL_SERVER_ERROR, "internal", &state)
            }
        },
        Err(response) => response,
    }
}

async fn save_guild(
    State(state): State<DashboardState>,
    Path(guild_id): Path<String>,
    headers: HeaderMap,
    request: Request,
) -> Response {
    if rate_limited(&state, &headers) {
        return error(StatusCode::TOO_MANY_REQUESTS, "rate_limited", &state);
    }
    let Some(bearer) = bearer_token(&headers).map(str::to_owned) else {
        return error(StatusCode::UNAUTHORIZED, "no_token", &state);
    };
    if !valid_discord_id(&guild_id) {
        return error(StatusCode::BAD_REQUEST, "bad_guild", &state);
    }
    if let Err(response) = authorize(&state, &bearer, &guild_id).await {
        return response;
    }
    let input = match read_json(request).await {
        Ok(input) => input,
        Err(JsonBodyError::TooLarge) => {
            return error(StatusCode::PAYLOAD_TOO_LARGE, "too_large", &state);
        }
        Err(JsonBodyError::Invalid) => return error(StatusCode::BAD_REQUEST, "bad_json", &state),
    };
    let options = match state.options.options_for_guild(&guild_id).await {
        Ok(options) => options,
        Err(DashboardOptionsError::Unavailable) => {
            return error(StatusCode::INTERNAL_SERVER_ERROR, "internal", &state);
        }
    };
    let result = {
        let Ok(store) = state.store.lock() else {
            return error(StatusCode::INTERNAL_SERVER_ERROR, "internal", &state);
        };
        let current = match store.guild_config(&guild_id) {
            Ok(config) => config,
            Err(_) => return error(StatusCode::INTERNAL_SERVER_ERROR, "internal", &state),
        };
        sanitize_dashboard_patch(&input, &validation_options(&options), &current)
    };
    let SanitizeDashboardPatch::Valid(patch) = result else {
        let SanitizeDashboardPatch::Invalid(field) = result else {
            unreachable!()
        };
        return invalid_setting(field, &state);
    };
    let Ok(store) = state.store.lock() else {
        return error(StatusCode::INTERNAL_SERVER_ERROR, "internal", &state);
    };
    if store.update_guild_config(&guild_id, *patch).is_err() {
        return error(StatusCode::INTERNAL_SERVER_ERROR, "internal", &state);
    }
    drop(store);
    match build_payload_with_options(&state, &guild_id, options) {
        Ok(payload) => json_response(StatusCode::OK, payload, &state),
        Err(DashboardOptionsError::Unavailable) => {
            error(StatusCode::INTERNAL_SERVER_ERROR, "internal", &state)
        }
    }
}

async fn save_profile(
    State(state): State<DashboardState>,
    Path((guild_id, channel_id)): Path<(String, String)>,
    headers: HeaderMap,
    request: Request,
) -> Response {
    if rate_limited(&state, &headers) {
        return error(StatusCode::TOO_MANY_REQUESTS, "rate_limited", &state);
    }
    let Some(bearer) = bearer_token(&headers).map(str::to_owned) else {
        return error(StatusCode::UNAUTHORIZED, "no_token", &state);
    };
    if !valid_discord_id(&guild_id) || !valid_discord_id(&channel_id) {
        return error(StatusCode::BAD_REQUEST, "bad_guild", &state);
    }
    if let Err(response) = authorize(&state, &bearer, &guild_id).await {
        return response;
    }
    let input = match read_json(request).await {
        Ok(input) => input,
        Err(JsonBodyError::TooLarge) => {
            return error(StatusCode::PAYLOAD_TOO_LARGE, "too_large", &state);
        }
        Err(JsonBodyError::Invalid) => return error(StatusCode::BAD_REQUEST, "bad_json", &state),
    };
    let options = match state.options.options_for_guild(&guild_id).await {
        Ok(options) => options,
        Err(DashboardOptionsError::Unavailable) => {
            return error(StatusCode::INTERNAL_SERVER_ERROR, "internal", &state);
        }
    };
    if !options
        .channels
        .iter()
        .any(|channel| channel.id == channel_id)
    {
        return error(StatusCode::BAD_REQUEST, "invalid_channel", &state);
    }
    let result = sanitize_channel_profile_patch(&input, &profile_validation_options(&options));
    let SanitizeChannelProfilePatch::Valid(update) = result else {
        let SanitizeChannelProfilePatch::Invalid(field) = result else {
            unreachable!()
        };
        return invalid_profile(field, &state);
    };
    let Ok(store) = state.store.lock() else {
        return error(StatusCode::INTERNAL_SERVER_ERROR, "internal", &state);
    };
    let current = match store.channel_profile(&guild_id, &channel_id) {
        Ok(profile) => profile
            .map(|profile| ChannelProfilePatch::from(&profile))
            .unwrap_or_default(),
        Err(_) => return error(StatusCode::INTERNAL_SERVER_ERROR, "internal", &state),
    };
    let next = update.apply_to(current.clone());
    if turns_on_paid_voice(&current, &next) {
        match store.is_guild_premium(&guild_id, now_ms()) {
            Ok(true) => {}
            Ok(false) => return error(StatusCode::FORBIDDEN, "premium_required", &state),
            Err(_) => return error(StatusCode::INTERNAL_SERVER_ERROR, "internal", &state),
        }
    }
    match store.save_channel_profile(&guild_id, &channel_id, &next) {
        Ok(true) => {}
        Ok(false) => {
            return json_response(
                StatusCode::BAD_REQUEST,
                json!({"error":"invalid_profile","field":"limit"}),
                &state,
            );
        }
        Err(_) => return error(StatusCode::INTERNAL_SERVER_ERROR, "internal", &state),
    }
    drop(store);
    match build_payload_with_options(&state, &guild_id, options) {
        Ok(payload) => json_response(StatusCode::OK, payload, &state),
        Err(DashboardOptionsError::Unavailable) => {
            error(StatusCode::INTERNAL_SERVER_ERROR, "internal", &state)
        }
    }
}

/// Whether a save would turn on a paid voice or effect. One that is already stored may stay, so a
/// server whose Premium ended can still change its other settings.
fn turns_on_paid_voice(current: &ChannelProfilePatch, next: &ChannelProfilePatch) -> bool {
    let paid_engine = next.engine == Some(UserEngine::Kokoro);
    let paid_effect = next
        .effect
        .as_deref()
        .and_then(VoiceEffect::parse)
        .is_some_and(VoiceEffect::is_premium);
    (paid_engine && next.engine != current.engine) || (paid_effect && next.effect != current.effect)
}

async fn delete_profile(
    State(state): State<DashboardState>,
    Path((guild_id, channel_id)): Path<(String, String)>,
    headers: HeaderMap,
) -> Response {
    if rate_limited(&state, &headers) {
        return error(StatusCode::TOO_MANY_REQUESTS, "rate_limited", &state);
    }
    let Some(bearer) = bearer_token(&headers) else {
        return error(StatusCode::UNAUTHORIZED, "no_token", &state);
    };
    if !valid_discord_id(&guild_id) || !valid_discord_id(&channel_id) {
        return error(StatusCode::BAD_REQUEST, "bad_guild", &state);
    }
    if let Err(response) = authorize(&state, bearer, &guild_id).await {
        return response;
    }
    let Ok(store) = state.store.lock() else {
        return error(StatusCode::INTERNAL_SERVER_ERROR, "internal", &state);
    };
    if store
        .delete_channel_profile(&guild_id, &channel_id)
        .is_err()
    {
        return error(StatusCode::INTERNAL_SERVER_ERROR, "internal", &state);
    }
    let mut response = StatusCode::NO_CONTENT.into_response();
    common_headers(response.headers_mut(), &state);
    response
}

async fn authorize(state: &DashboardState, bearer: &str, guild_id: &str) -> Result<(), Response> {
    match state.authorizer.authorize_guild(bearer, guild_id).await {
        DashboardAccess::Allowed(()) => Ok(()),
        DashboardAccess::Unauthenticated => {
            Err(error(StatusCode::UNAUTHORIZED, "invalid_token", state))
        }
        DashboardAccess::Forbidden => Err(error(StatusCode::FORBIDDEN, "forbidden", state)),
        DashboardAccess::Unavailable => Err(error(
            StatusCode::SERVICE_UNAVAILABLE,
            "authorization_unavailable",
            state,
        )),
    }
}

async fn build_payload(
    state: &DashboardState,
    guild_id: &str,
) -> Result<Value, DashboardOptionsError> {
    let mut payload = build_payload_with_options(
        state,
        guild_id,
        state.options.options_for_guild(guild_id).await?,
    )?;
    let rows = state
        .store
        .lock()
        .ok()
        .and_then(|store| store.talk_leaderboard(guild_id, &utc_day_key(), 5).ok());
    if let Some(rows) = rows {
        let ids: Vec<_> = rows.iter().map(|row| row.user_id.clone()).collect();
        let profiles = state.options.guild_member_profiles(guild_id, &ids).await;
        let entries: Vec<_> = rows
            .into_iter()
            .map(|row| {
                let profile = profiles.get(&row.user_id);
                json!({
                    "name": profile.map(|profile| &profile.name),
                    "avatar": profile.map(|profile| &profile.avatar_url),
                    "count": row.count,
                    "streak": row.streak,
                })
            })
            .collect();
        payload["leaderboard"] = json!({"entries": entries});
    }
    Ok(payload)
}

fn build_payload_with_options(
    state: &DashboardState,
    guild_id: &str,
    mut options: DashboardOptions,
) -> Result<Value, DashboardOptionsError> {
    let store = state
        .store
        .lock()
        .map_err(|_| DashboardOptionsError::Unavailable)?;
    let config = store
        .guild_config(guild_id)
        .map_err(|_| DashboardOptionsError::Unavailable)?;
    let profiles = store
        .list_channel_profiles(guild_id)
        .map_err(|_| DashboardOptionsError::Unavailable)?;
    drop(store);
    if let Some(id) = config.tts_channel_id.as_ref()
        && !options.channels.iter().any(|option| &option.id == id)
    {
        options.channels.insert(0, unavailable(id));
    }
    if !config.default_voice.is_empty()
        && !options
            .voices
            .iter()
            .any(|option| option.id == config.default_voice)
    {
        options.voices.insert(0, unavailable(&config.default_voice));
    }
    for id in [&config.priority_role_id, &config.blocked_role_id]
        .into_iter()
        .flatten()
    {
        if !options.roles.iter().any(|option| &option.id == id) {
            options.roles.insert(0, unavailable(id));
        }
    }
    Ok(json!({
        "config": config_body(&config),
        "capabilities": {"ttsChannelId":true,"defaultVoice":true,"channelProfiles":true},
        "options": {"channels":options.channels,"voices":options.voices,"locales":options.locales,"voiceChannels":options.voice_channels,"roles":options.roles},
        "channelProfiles": profiles.into_iter().map(profile_body).collect::<Vec<_>>(),
    }))
}

fn unavailable(id: &str) -> DashboardOption {
    DashboardOption {
        id: id.to_owned(),
        label: id.to_owned(),
        unavailable: true,
    }
}

fn config_body(config: &GuildConfig) -> Value {
    json!({"autoread":config.autoread,"xsaid":config.xsaid,"autojoin":config.autojoin,"readBots":config.read_bots,"textInVoice":config.text_in_voice,"antispam":config.antispam,"streakAnnounce":config.streak_announce,"soundboard":config.soundboard,"greetOnJoin":config.greet_on_join,"translationEnabled":config.translation_enabled,"votePromos":config.vote_promos,"stayInCall":config.stay_in_call,"maxChars":config.max_chars,"ratePerMin":config.rate_per_min,"locale":config.locale,"ttsChannelId":config.tts_channel_id,"defaultVoice":config.default_voice,"priorityRoleId":config.priority_role_id,"blockedRoleId":config.blocked_role_id})
}

fn profile_body(profile: ChannelProfile) -> Value {
    json!({"guildId":profile.guild_id,"channelId":profile.channel_id,"autoRead":profile.auto_read,"translationEnabled":profile.translation_enabled,"defaultVoice":profile.default_voice,"engine":profile.engine.map(engine_name),"speed":profile.speed,"maxChars":profile.max_chars,"readBots":profile.read_bots,"voiceChannelId":profile.voice_channel_id,"locale":profile.locale,"effect":profile.effect})
}

fn engine_name(engine: vozen_store::UserEngine) -> &'static str {
    match engine {
        // Google HD is retired: an older row is shown as the default Google voice, so sending the
        // form back never fails on a value that can no longer be chosen.
        vozen_store::UserEngine::Google | vozen_store::UserEngine::Gcloud => "google",
        vozen_store::UserEngine::Piper => "piper",
        vozen_store::UserEngine::Kokoro => "kokoro",
    }
}

fn validation_options(
    options: &DashboardOptions,
) -> crate::dashboard_validation::DashboardValidationOptions {
    crate::dashboard_validation::DashboardValidationOptions {
        channel_ids: options
            .channels
            .iter()
            .map(|option| option.id.clone())
            .collect(),
        voice_ids: options
            .voices
            .iter()
            .map(|option| option.id.clone())
            .collect(),
        role_ids: options
            .roles
            .iter()
            .map(|option| option.id.clone())
            .collect(),
    }
}

fn profile_validation_options(options: &DashboardOptions) -> ChannelProfileValidationOptions {
    ChannelProfileValidationOptions {
        dashboard: validation_options(options),
        voice_channel_ids: options
            .voice_channels
            .iter()
            .map(|option| option.id.clone())
            .collect(),
    }
}

fn invalid_setting(field: InvalidDashboardSetting, state: &DashboardState) -> Response {
    json_response(
        StatusCode::BAD_REQUEST,
        json!({"error":"invalid_setting","field":setting_field(field)}),
        state,
    )
}
fn invalid_profile(field: InvalidChannelProfile, state: &DashboardState) -> Response {
    json_response(
        StatusCode::BAD_REQUEST,
        json!({"error":"invalid_profile","field":profile_field(field)}),
        state,
    )
}
fn setting_field(field: InvalidDashboardSetting) -> &'static str {
    match field {
        InvalidDashboardSetting::TtsChannelId => "ttsChannelId",
        InvalidDashboardSetting::DefaultVoice => "defaultVoice",
        InvalidDashboardSetting::PriorityRoleId => "priorityRoleId",
        InvalidDashboardSetting::BlockedRoleId => "blockedRoleId",
    }
}
fn profile_field(field: InvalidChannelProfile) -> &'static str {
    match field {
        InvalidChannelProfile::AutoRead => "autoRead",
        InvalidChannelProfile::TranslationEnabled => "translationEnabled",
        InvalidChannelProfile::DefaultVoice => "defaultVoice",
        InvalidChannelProfile::Engine => "engine",
        InvalidChannelProfile::Speed => "speed",
        InvalidChannelProfile::MaxChars => "maxChars",
        InvalidChannelProfile::ReadBots => "readBots",
        InvalidChannelProfile::VoiceChannelId => "voiceChannelId",
        InvalidChannelProfile::Locale => "locale",
        InvalidChannelProfile::Effect => "effect",
    }
}

enum JsonBodyError {
    TooLarge,
    Invalid,
}

async fn read_json(request: Request) -> Result<Value, JsonBodyError> {
    let body = to_bytes(request.into_body(), MAX_DASHBOARD_BODY_BYTES)
        .await
        .map_err(|_| JsonBodyError::TooLarge)?;
    serde_json::from_slice(&body).map_err(|_| JsonBodyError::Invalid)
}
async fn preflight(State(state): State<DashboardState>) -> Response {
    let mut response = StatusCode::NO_CONTENT.into_response();
    common_headers(response.headers_mut(), &state);
    response.headers_mut().insert(
        header::ACCESS_CONTROL_ALLOW_METHODS,
        HeaderValue::from_static("GET, POST, DELETE, OPTIONS"),
    );
    response.headers_mut().insert(
        header::ACCESS_CONTROL_ALLOW_HEADERS,
        HeaderValue::from_static("Authorization, Content-Type"),
    );
    response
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
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.rsplit(',').next())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or("unknown")
        .to_owned()
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis().min(i64::MAX as u128) as i64)
        .unwrap_or(0)
}

fn rate_limited(state: &DashboardState, headers: &HeaderMap) -> bool {
    let now = now_ms();
    let Ok(mut rate) = state.rate.lock() else {
        return true;
    };
    rate.retain(|_, value| value.reset > now);
    let ip = client_ip(headers);
    if !rate.contains_key(&ip)
        && rate.len() >= DASHBOARD_RATE_MAX_ENTRIES
        && let Some(oldest) = rate
            .iter()
            .min_by_key(|(_, value)| value.reset)
            .map(|(ip, _)| ip.clone())
    {
        rate.remove(&oldest);
    }
    let entry = rate.entry(ip).or_insert(RateState {
        count: 0,
        reset: now + DASHBOARD_RATE_WINDOW_MS,
    });
    entry.count += 1;
    entry.count > DASHBOARD_RATE_MAX
}

pub(crate) fn valid_discord_id(id: &str) -> bool {
    (17..=20).contains(&id.len()) && id.bytes().all(|byte| byte.is_ascii_digit())
}
fn error(status: StatusCode, code: &'static str, state: &DashboardState) -> Response {
    json_response(status, json!({"error":code}), state)
}
fn json_response(status: StatusCode, value: Value, state: &DashboardState) -> Response {
    let mut response = (status, axum::Json(value)).into_response();
    common_headers(response.headers_mut(), state);
    response
}
fn common_headers(headers: &mut HeaderMap, state: &DashboardState) {
    headers.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, state.origin.clone());
    // The public dashboard sends its OAuth bearer request with credentials
    // enabled so a future same-site session bridge can be used as well. Browsers
    // reject that cross-origin response unless this explicit opt-in is present,
    // including for 401s and the OPTIONS preflight.
    headers.insert(
        header::ACCESS_CONTROL_ALLOW_CREDENTIALS,
        HeaderValue::from_static("true"),
    );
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
    use axum::{
        body::Body,
        http::{Method, Request},
    };
    use tower::ServiceExt;

    const GUILD: &str = "999999999999999999";
    const CHANNEL: &str = "888888888888888888";

    struct Auth;
    #[async_trait]
    impl DashboardAuthorizer for Auth {
        async fn manageable_guilds(&self, bearer: &str) -> DashboardAccess<Vec<ManageableGuild>> {
            if bearer == "good" {
                DashboardAccess::Allowed(vec![ManageableGuild {
                    id: GUILD.into(),
                    name: "Mine".into(),
                    icon: None,
                }])
            } else {
                DashboardAccess::Unauthenticated
            }
        }
        async fn authorize_guild(&self, bearer: &str, guild_id: &str) -> DashboardAccess<()> {
            if bearer != "good" {
                DashboardAccess::Unauthenticated
            } else if guild_id == GUILD {
                DashboardAccess::Allowed(())
            } else {
                DashboardAccess::Forbidden
            }
        }
    }
    struct Options;
    #[async_trait]
    impl DashboardOptionsProvider for Options {
        async fn guild_member_profiles(
            &self,
            guild_id: &str,
            user_ids: &[String],
        ) -> HashMap<String, DashboardMemberProfile> {
            assert_eq!(guild_id, GUILD);
            user_ids
                .iter()
                .filter(|id| id.as_str() == CHANNEL)
                .map(|id| {
                    (
                        id.clone(),
                        DashboardMemberProfile {
                            name: "Guild nickname".into(),
                            avatar_url: "https://cdn.discordapp.com/embed/avatars/0.png".into(),
                        },
                    )
                })
                .collect()
        }

        async fn options_for_guild(
            &self,
            _guild_id: &str,
        ) -> Result<DashboardOptions, DashboardOptionsError> {
            Ok(DashboardOptions {
                channels: vec![DashboardOption {
                    id: CHANNEL.into(),
                    label: "#talk".into(),
                    unavailable: false,
                }],
                voices: vec![DashboardOption {
                    id: "en_US-amy-medium".into(),
                    label: "Amy".into(),
                    unavailable: false,
                }],
                voice_channels: vec![DashboardOption {
                    id: "777777777777777777".into(),
                    label: "Call".into(),
                    unavailable: false,
                }],
                ..DashboardOptions::default()
            })
        }
    }

    #[tokio::test]
    async fn leaderboard_returns_only_guild_scoped_display_data() {
        let store = SqliteStore::open_in_memory().unwrap();
        let today = utc_day_key();
        store.bump_talk(GUILD, CHANNEL, &today).unwrap();
        store
            .bump_talk(GUILD, "777777777777777777", "2000-01-01")
            .unwrap();
        store.bump_talk(CHANNEL, CHANNEL, &today).unwrap();
        let app = dashboard_router(DashboardApiConfig {
            origin: "https://bot.example.com".into(),
            store: Arc::new(Mutex::new(store)),
            authorizer: Arc::new(Auth),
            options: Arc::new(Options),
            bot_profile: None,
        })
        .unwrap();
        let own = format!("/api/dashboard/guild/{GUILD}");
        let other = format!("/api/dashboard/guild/{CHANNEL}");
        for (uri, token, expected) in [
            (own.as_str(), None, StatusCode::UNAUTHORIZED),
            (other.as_str(), Some("good"), StatusCode::FORBIDDEN),
            (own.as_str(), Some("good"), StatusCode::OK),
        ] {
            let response = app
                .clone()
                .oneshot(request(Method::GET, uri, token, ""))
                .await
                .unwrap();
            assert_eq!(response.status(), expected);
            assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
            let body = to_bytes(response.into_body(), 32_768).await.unwrap();
            let json: Value = serde_json::from_slice(&body).unwrap();
            if expected == StatusCode::OK {
                assert_eq!(
                    json["leaderboard"],
                    json!({"entries": [
                        {"name": "Guild nickname", "avatar": "https://cdn.discordapp.com/embed/avatars/0.png", "count": 1, "streak": 1},
                        {"name": null, "avatar": null, "count": 1, "streak": 0},
                    ]})
                );
            } else {
                assert!(json.get("leaderboard").is_none());
            }
        }
    }
    fn app() -> Router {
        dashboard_router(DashboardApiConfig {
            origin: "https://bot.example.com".into(),
            store: Arc::new(Mutex::new(SqliteStore::open_in_memory().expect("store"))),
            authorizer: Arc::new(Auth),
            options: Arc::new(Options),
            bot_profile: None,
        })
        .expect("router")
    }
    #[tokio::test]
    async fn bot_profile_requires_guild_access_and_an_exact_write_origin() {
        let app = app();
        let own = format!("/api/dashboard/guild/{GUILD}/bot-profile");
        let other = format!("/api/dashboard/guild/{CHANNEL}/bot-profile");
        let check = |method, uri: &str, token, origin| {
            let mut req = request(method, uri, token, r#"{"reset":true}"#);
            req.headers_mut()
                .insert(header::ORIGIN, HeaderValue::from_static(origin));
            app.clone().oneshot(req)
        };
        let origin = "https://bot.example.com";
        for (method, uri, token, source, status) in [
            (
                Method::GET,
                own.as_str(),
                None,
                origin,
                StatusCode::UNAUTHORIZED,
            ),
            (
                Method::GET,
                other.as_str(),
                Some("good"),
                origin,
                StatusCode::FORBIDDEN,
            ),
            (
                Method::POST,
                own.as_str(),
                Some("good"),
                "https://other.example.com",
                StatusCode::FORBIDDEN,
            ),
            (
                Method::POST,
                other.as_str(),
                Some("good"),
                origin,
                StatusCode::FORBIDDEN,
            ),
            (
                Method::POST,
                own.as_str(),
                Some("good"),
                origin,
                StatusCode::SERVICE_UNAVAILABLE,
            ),
        ] {
            let res = check(method, uri, token, source).await.unwrap();
            assert_eq!(res.status(), status);
            assert_eq!(res.headers()[header::CACHE_CONTROL], "no-store");
        }
    }

    #[tokio::test]
    async fn bot_profile_images_require_active_guild_premium() {
        let store = Arc::new(Mutex::new(SqliteStore::open_in_memory().unwrap()));
        let origin = "https://bot.example.com";
        let app = dashboard_router(DashboardApiConfig {
            origin: origin.into(),
            store: Arc::clone(&store),
            authorizer: Arc::new(Auth),
            options: Arc::new(Options),
            bot_profile: DiscordBotProfile::new("test-fixture", || None),
        })
        .unwrap();
        let uri = format!("/api/dashboard/guild/{GUILD}/bot-profile");
        let post = |body: &str| {
            let mut req = request(Method::POST, &uri, Some("good"), body);
            req.headers_mut()
                .insert(header::ORIGIN, HeaderValue::from_static(origin));
            app.clone().oneshot(req)
        };
        // Invalid edits expose the validation boundary without contacting Discord.
        let now = now_ms();
        for (plan, expected) in [
            ("free", StatusCode::FORBIDDEN),
            ("plus", StatusCode::FORBIDDEN),
            ("expired", StatusCode::FORBIDDEN),
            ("premium", StatusCode::BAD_REQUEST),
        ] {
            match plan {
                "plus" => {
                    store
                        .lock()
                        .unwrap()
                        .grant_user_premium(CHANNEL, 1, "fixture", now)
                        .unwrap();
                }
                "expired" => {
                    store
                        .lock()
                        .unwrap()
                        .grant_guild_premium(GUILD, 1, "fixture", now - 2 * 24 * 60 * 60 * 1_000)
                        .unwrap();
                }
                "premium" => {
                    store
                        .lock()
                        .unwrap()
                        .grant_guild_premium(GUILD, 1, "fixture", now)
                        .unwrap();
                }
                _ => {}
            }
            for (body, expected) in [
                (r#"{"avatar":"invalid","nick":"Vozen QA"}"#, expected),
                (r#"{"banner":"invalid"}"#, expected),
                (r#"{"reset":true,"avatar":"invalid"}"#, expected),
                // Removing the images is open to every plan, so this one is always validated.
                (
                    r#"{"reset":true,"nick":"invalid combination"}"#,
                    StatusCode::BAD_REQUEST,
                ),
            ] {
                assert_eq!(
                    post(body).await.unwrap().status(),
                    expected,
                    "{plan}: {body}"
                );
            }
            let invalid_name = post(r#"{"nick":" "}"#).await.unwrap();
            assert_eq!(invalid_name.status(), StatusCode::BAD_REQUEST, "{plan}");
            let body = to_bytes(invalid_name.into_body(), 512).await.unwrap();
            assert_eq!(
                serde_json::from_slice::<Value>(&body).unwrap()["error"],
                "invalid_name"
            );
        }
    }

    fn request(method: Method, uri: &str, token: Option<&str>, body: &str) -> Request<Body> {
        let mut builder = Request::builder().method(method).uri(uri);
        if let Some(token) = token {
            builder = builder.header(header::AUTHORIZATION, format!("Bearer {token}"));
        }
        builder.body(Body::from(body.to_owned())).expect("request")
    }

    #[tokio::test]
    async fn stay_in_call_survives_dashboard_save_reload_and_unrelated_edits() {
        let app = app();
        let uri = format!("/api/dashboard/guild/{GUILD}");
        for (body, expected) in [
            (r#"{"stayInCall":true}"#, true),
            (r#"{"xsaid":false}"#, true),
            (r#"{"stayInCall":false}"#, false),
        ] {
            let saved = app
                .clone()
                .oneshot(request(Method::POST, &uri, Some("good"), body))
                .await
                .expect("save response");
            assert_eq!(saved.status(), StatusCode::OK);
            let bytes = axum::body::to_bytes(saved.into_body(), usize::MAX)
                .await
                .expect("save body");
            let saved: Value = serde_json::from_slice(&bytes).expect("save JSON");
            assert_eq!(saved["config"]["stayInCall"], expected);
            let reloaded = app
                .clone()
                .oneshot(request(Method::GET, &uri, Some("good"), ""))
                .await
                .expect("reload response");
            assert_eq!(reloaded.status(), StatusCode::OK);
            let bytes = axum::body::to_bytes(reloaded.into_body(), usize::MAX)
                .await
                .expect("reload body");
            let reloaded: Value = serde_json::from_slice(&bytes).expect("reload JSON");
            assert_eq!(reloaded["config"]["stayInCall"], expected);
        }
    }

    #[tokio::test]
    async fn a_stored_gcloud_override_is_shown_as_google_and_can_be_saved_again() {
        let store = SqliteStore::open_in_memory().expect("store");
        assert!(
            store
                .save_channel_profile(
                    GUILD,
                    CHANNEL,
                    &ChannelProfilePatch {
                        engine: Some(vozen_store::UserEngine::Gcloud),
                        ..ChannelProfilePatch::default()
                    },
                )
                .expect("stored profile")
        );
        let app = dashboard_router(DashboardApiConfig {
            origin: "https://bot.example.com".into(),
            store: Arc::new(Mutex::new(store)),
            authorizer: Arc::new(Auth),
            options: Arc::new(Options),
            bot_profile: None,
        })
        .expect("router");
        let guild = format!("/api/dashboard/guild/{GUILD}");
        let loaded = app
            .clone()
            .oneshot(request(Method::GET, &guild, Some("good"), ""))
            .await
            .expect("load response");
        assert_eq!(loaded.status(), StatusCode::OK);
        let bytes = to_bytes(loaded.into_body(), usize::MAX)
            .await
            .expect("load body");
        let loaded: Value = serde_json::from_slice(&bytes).expect("load JSON");
        let profile = &loaded["channelProfiles"][0];
        assert_eq!(profile["engine"], "google");

        let uri = format!("/api/dashboard/guild/{GUILD}/profile/{CHANNEL}");
        for (body, expected) in [
            (
                json!({"engine": profile["engine"], "speed": 1.5}).to_string(),
                StatusCode::OK,
            ),
            (
                json!({"engine": "gcloud"}).to_string(),
                StatusCode::BAD_REQUEST,
            ),
        ] {
            let saved = app
                .clone()
                .oneshot(request(Method::POST, &uri, Some("good"), &body))
                .await
                .expect("save response");
            assert_eq!(saved.status(), expected, "{body}");
        }
    }

    #[tokio::test]
    async fn stored_roles_missing_from_the_options_are_listed_and_kept() {
        const BOOSTER: &str = "666666666666666666";
        const INTEGRATION: &str = "555555555555555555";
        let store = SqliteStore::open_in_memory().unwrap();
        store
            .update_guild_config(
                GUILD,
                vozen_store::GuildConfigPatch {
                    priority_role_id: Some(Some(BOOSTER.into())),
                    blocked_role_id: Some(Some(INTEGRATION.into())),
                    ..Default::default()
                },
            )
            .unwrap();
        let app = dashboard_router(DashboardApiConfig {
            origin: "https://bot.example.com".into(),
            store: Arc::new(Mutex::new(store)),
            authorizer: Arc::new(Auth),
            options: Arc::new(Options),
            bot_profile: None,
        })
        .unwrap();
        let uri = format!("/api/dashboard/guild/{GUILD}");
        let keep = format!(r#"{{"xsaid":false,"priorityRoleId":"{BOOSTER}"}}"#);
        for (method, body) in [
            (Method::GET, ""),
            (Method::POST, r#"{"xsaid":true}"#),
            (Method::POST, keep.as_str()),
        ] {
            let response = app
                .clone()
                .oneshot(request(method, &uri, Some("good"), body))
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK, "{body}");
            let bytes = to_bytes(response.into_body(), 32_768).await.unwrap();
            let payload: Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(payload["config"]["priorityRoleId"], BOOSTER, "{body}");
            assert_eq!(payload["config"]["blockedRoleId"], INTEGRATION, "{body}");
            let roles = payload["options"]["roles"].as_array().unwrap();
            for id in [BOOSTER, INTEGRATION] {
                assert!(
                    roles.contains(&json!({"id":id,"label":id,"unavailable":true})),
                    "{body}: {id}"
                );
            }
            assert_eq!(roles.len(), 2, "{body}");
        }
    }

    #[tokio::test]
    async fn access_precedes_config_and_post_returns_authoritative_state() {
        let app = app();
        let unauthenticated = app
            .clone()
            .oneshot(request(Method::GET, "/api/dashboard/guilds", None, ""))
            .await
            .expect("response");
        assert_eq!(unauthenticated.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(
            unauthenticated
                .headers()
                .get(header::ACCESS_CONTROL_ALLOW_CREDENTIALS),
            Some(&HeaderValue::from_static("true"))
        );
        assert_eq!(
            app.clone()
                .oneshot(request(
                    Method::GET,
                    "/api/dashboard/guild/999999999999999998",
                    Some("good"),
                    ""
                ))
                .await
                .expect("response")
                .status(),
            StatusCode::FORBIDDEN
        );
        let saved = app
            .oneshot(request(
                Method::POST,
                &format!("/api/dashboard/guild/{GUILD}"),
                Some("good"),
                &format!(r#"{{"ttsChannelId":"{CHANNEL}","defaultVoice":"en_US-amy-medium"}}"#),
            ))
            .await
            .expect("response");
        assert_eq!(saved.status(), StatusCode::OK);
        assert_eq!(
            saved.headers().get(header::ACCESS_CONTROL_ALLOW_ORIGIN),
            Some(&HeaderValue::from_static("https://bot.example.com"))
        );
        assert_eq!(
            saved
                .headers()
                .get(header::ACCESS_CONTROL_ALLOW_CREDENTIALS),
            Some(&HeaderValue::from_static("true"))
        );
    }

    #[tokio::test]
    async fn dashboard_preflight_allows_credentialed_browser_requests() {
        let response = app()
            .oneshot(
                Request::builder()
                    .method(Method::OPTIONS)
                    .uri("/api/dashboard/guilds")
                    .header(header::ORIGIN, "https://bot.example.com")
                    .header(header::ACCESS_CONTROL_REQUEST_METHOD, "GET")
                    .body(Body::empty())
                    .expect("request"),
            )
            .await
            .expect("response");

        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        assert_eq!(
            response
                .headers()
                .get(header::ACCESS_CONTROL_ALLOW_CREDENTIALS),
            Some(&HeaderValue::from_static("true"))
        );
    }

    #[tokio::test]
    async fn malformed_or_tampered_settings_do_not_write() {
        let app = app();
        let route = format!("/api/dashboard/guild/{GUILD}");
        let bad_guild = app
            .clone()
            .oneshot(request(
                Method::GET,
                "/api/dashboard/guild/not-a-discord-id",
                Some("good"),
                "",
            ))
            .await
            .expect("response");
        assert_eq!(bad_guild.status(), StatusCode::BAD_REQUEST);
        assert_eq!(
            to_bytes(bad_guild.into_body(), 1024)
                .await
                .expect("body")
                .as_ref(),
            br#"{"error":"bad_guild"}"#
        );
        assert_eq!(
            app.clone()
                .oneshot(request(Method::POST, &route, Some("good"), "{no"))
                .await
                .expect("response")
                .status(),
            StatusCode::BAD_REQUEST
        );
        let too_large = "x".repeat(MAX_DASHBOARD_BODY_BYTES + 1);
        assert_eq!(
            app.clone()
                .oneshot(request(Method::POST, &route, Some("good"), &too_large))
                .await
                .expect("response")
                .status(),
            StatusCode::PAYLOAD_TOO_LARGE
        );
        let invalid = app
            .oneshot(request(
                Method::POST,
                &route,
                Some("good"),
                r#"{"ttsChannelId":"forged"}"#,
            ))
            .await
            .expect("response");
        assert_eq!(invalid.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn channel_profile_routes_keep_the_same_authorization_boundary() {
        let app = app();
        let route = format!("/api/dashboard/guild/{GUILD}/profile/{CHANNEL}");
        let forbidden = app
            .clone()
            .oneshot(request(
                Method::POST,
                &route,
                Some("bad"),
                r#"{"autoRead":true}"#,
            ))
            .await
            .expect("response");
        assert_eq!(forbidden.status(), StatusCode::UNAUTHORIZED);
        let saved = app
            .clone()
            .oneshot(request(
                Method::POST,
                &route,
                Some("good"),
                r#"{"autoRead":true,"engine":"piper","maxChars":500}"#,
            ))
            .await
            .expect("response");
        assert_eq!(saved.status(), StatusCode::OK);
        let deleted = app
            .oneshot(request(Method::DELETE, &route, Some("good"), ""))
            .await
            .expect("response");
        assert_eq!(deleted.status(), StatusCode::NO_CONTENT);
    }

    #[tokio::test]
    async fn a_channel_profile_turns_on_paid_voices_only_with_guild_premium() {
        let store = Arc::new(Mutex::new(SqliteStore::open_in_memory().expect("store")));
        let app = dashboard_router(DashboardApiConfig {
            origin: "https://bot.example.com".into(),
            store: Arc::clone(&store),
            authorizer: Arc::new(Auth),
            options: Arc::new(Options),
            bot_profile: None,
        })
        .expect("router");
        let route = format!("/api/dashboard/guild/{GUILD}/profile/{CHANNEL}");
        let save = |body: &str| {
            app.clone()
                .oneshot(request(Method::POST, &route, Some("good"), body))
        };
        let now = now_ms();

        for paid in [r#"{"engine":"kokoro"}"#, r#"{"effect":"demon"}"#] {
            let refused = save(paid).await.expect("response");
            assert_eq!(refused.status(), StatusCode::FORBIDDEN, "{paid}");
            assert_eq!(
                to_bytes(refused.into_body(), 1024)
                    .await
                    .expect("body")
                    .as_ref(),
                br#"{"error":"premium_required"}"#
            );
        }
        let free = save(r#"{"engine":"piper","effect":"robot"}"#).await;
        assert_eq!(free.expect("response").status(), StatusCode::OK);

        // Turned on while Premium was active, which has ended since.
        store
            .lock()
            .expect("store")
            .save_channel_profile(
                GUILD,
                CHANNEL,
                &ChannelProfilePatch {
                    engine: Some(UserEngine::Kokoro),
                    effect: Some("demon".into()),
                    ..ChannelProfilePatch::default()
                },
            )
            .expect("stored profile");
        store
            .lock()
            .expect("store")
            .grant_guild_premium(GUILD, 1, "fixture", now - 2 * 24 * 60 * 60 * 1_000)
            .expect("expired premium");
        for (body, expected) in [
            (
                r#"{"engine":"kokoro","effect":"demon","maxChars":500}"#,
                StatusCode::OK,
            ),
            (r#"{"effect":"deep"}"#, StatusCode::FORBIDDEN),
            (r#"{"engine":null,"effect":null}"#, StatusCode::OK),
            (r#"{"engine":"kokoro"}"#, StatusCode::FORBIDDEN),
        ] {
            let response = save(body).await.expect("response");
            assert_eq!(response.status(), expected, "{body}");
        }

        store
            .lock()
            .expect("store")
            .grant_guild_premium(GUILD, 1, "fixture", now)
            .expect("premium");
        let paid = save(r#"{"engine":"kokoro","effect":"demon"}"#).await;
        assert_eq!(paid.expect("response").status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn dashboard_rate_limit_matches_node_window_and_limit() {
        let app = app();
        for _ in 0..DASHBOARD_RATE_MAX {
            let response = app
                .clone()
                .oneshot(request(
                    Method::GET,
                    "/api/dashboard/guilds",
                    Some("good"),
                    "",
                ))
                .await
                .expect("response");
            assert_eq!(response.status(), StatusCode::OK);
        }
        let limited = app
            .oneshot(request(
                Method::GET,
                "/api/dashboard/guilds",
                Some("good"),
                "",
            ))
            .await
            .expect("response");
        assert_eq!(limited.status(), StatusCode::TOO_MANY_REQUESTS);
    }
}
