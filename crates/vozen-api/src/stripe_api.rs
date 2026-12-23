//! Stripe Checkout, Billing Portal and webhook integration.
//!
//! This module creates Stripe Checkout Sessions for both the Stripe-hosted fallback and the
//! on-site Payment Element. Vozen never receives card data or shipping addresses. The only
//! identity sent to Stripe is the already-authenticated Discord user ID.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::Duration,
};

use axum::{
    Router,
    body::Bytes,
    extract::State,
    http::{HeaderMap, HeaderValue, Method, StatusCode, header},
    response::{IntoResponse, Response},
    routing::any,
};
use hmac::{Hmac, Mac};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::Sha256;
use subtle::ConstantTimeEq;
use vozen_store::{
    SqliteStore, StoreError, StripeEventApplyOutcome, StripeEventInput, StripePaidPlan,
    StripeSubscriptionInput,
};

use crate::{
    premium_api::{DiscordIdentity, DiscordIdentityVerifier, IdentityError},
    request_limit::{FixedWindowLimiter, client_ip},
};

mod plan_changes;

type HmacSha256 = Hmac<Sha256>;

const STRIPE_API: &str = "https://api.stripe.com/v1";
/// Which wording of the "start my plan now" box the site shows. A new wording gets a new date here
/// and on the site.
const START_CONSENT_VERSION: &str = "2026-12-23";
// Pin the contract used by the server. Stripe's account default moved to this version, where
// `ui_mode=embedded` was removed in favour of `embedded_page`.
const STRIPE_API_VERSION: &str = "2026-06-24.dahlia";
const SIGNATURE_TOLERANCE_SECONDS: i64 = 300;
// Per-IP budget for every `/api/billing/*` route, matching the dashboard, account and admin APIs.
// After a payment the site polls `checkout/status` five times in about eleven seconds, well inside
// this window. The signed Stripe webhook is not limited.
const BILLING_RATE_MAX: usize = 30;
const BILLING_RATE_WINDOW_MS: i64 = 10_000;
const BILLING_RATE_MAX_ENTRIES: usize = 2_048;
// Each checkout call creates a Stripe Checkout Session, so it is also capped per Discord user.
const CHECKOUT_SESSIONS_PER_BURST: usize = 5;
const CHECKOUT_BURST_WINDOW_MS: i64 = 10 * 60 * 1_000;
const CHECKOUT_SESSIONS_PER_DAY: usize = 20;
const CHECKOUT_DAY_WINDOW_MS: i64 = 24 * 60 * 60 * 1_000;
/// Stripe closes an unpaid Checkout Session 24 hours after its creation.
const CHECKOUT_SESSION_LIFE_MS: i64 = 24 * 60 * 60 * 1_000;

/// Convert Stripe's Unix-seconds timestamps to the store's Unix-milliseconds unit.
fn stripe_period_end_ms(seconds: i64) -> Option<i64> {
    seconds.checked_mul(1_000)
}

#[derive(Debug, Clone)]
pub struct StripePriceIds {
    pub plus_monthly: String,
    pub plus_yearly: String,
    pub premium_monthly: String,
    pub premium_yearly: String,
    pub max_monthly: String,
    pub max_yearly: String,
    pub retired: RetiredPriceIds,
}

/// Former prices of each plan. Older subscriptions still renew on them, but no new checkout or
/// plan change uses them.
#[derive(Debug, Clone, Default)]
pub struct RetiredPriceIds {
    pub plus: Vec<String>,
    pub premium: Vec<String>,
    pub max: Vec<String>,
}

impl StripePriceIds {
    fn plan_for_price(&self, price: &str) -> Option<(&'static str, i64)> {
        let mut found = None;
        for (plan, seats, ids, retired) in [
            (
                "plus",
                1,
                [&self.plus_monthly, &self.plus_yearly],
                &self.retired.plus,
            ),
            (
                "premium",
                2,
                [&self.premium_monthly, &self.premium_yearly],
                &self.retired.premium,
            ),
            (
                "max",
                5,
                [&self.max_monthly, &self.max_yearly],
                &self.retired.max,
            ),
        ] {
            if ids.into_iter().chain(retired).any(|id| id == price) {
                if found.is_some() {
                    return None;
                }
                found = Some((plan, seats));
            }
        }
        found
    }
    fn get(&self, plan: &str, interval: &str) -> Option<(&str, i64)> {
        match (plan, interval) {
            ("plus", "monthly") => Some((&self.plus_monthly, 1)),
            ("plus", "yearly") => Some((&self.plus_yearly, 1)),
            ("premium", "monthly") => Some((&self.premium_monthly, 2)),
            ("premium", "yearly") => Some((&self.premium_yearly, 2)),
            ("max", "monthly") => Some((&self.max_monthly, 5)),
            ("max", "yearly") => Some((&self.max_yearly, 5)),
            _ => None,
        }
    }
}

pub struct StripeApiConfig {
    pub origin: String,
    pub purchases_enabled: bool,
    /// Refuse a checkout that does not say the buyer ticked the "start my plan now" box.
    pub start_consent_required: bool,
    pub secret_key: String,
    pub publishable_key: String,
    pub webhook_secret: String,
    pub prices: StripePriceIds,
    pub store: Arc<Mutex<SqliteStore>>,
    pub identity_verifier: Arc<dyn DiscordIdentityVerifier>,
    pub now: Arc<dyn Fn() -> i64 + Send + Sync>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StripeApiConfigError {
    Origin,
    MissingSecret,
    MissingPublishableKey,
    MissingWebhookSecret,
    MissingPrice,
}

impl std::fmt::Display for StripeApiConfigError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Origin => "Stripe requires a valid site origin",
            Self::MissingSecret => "Stripe secret key is missing",
            Self::MissingPublishableKey => "Stripe publishable key is missing",
            Self::MissingWebhookSecret => "Stripe webhook secret is missing",
            Self::MissingPrice => "a Stripe price ID is missing",
        })
    }
}
impl std::error::Error for StripeApiConfigError {}

#[derive(Clone)]
struct StripeState {
    origin: HeaderValue,
    purchases_enabled: bool,
    start_consent_required: bool,
    secret_key: Arc<str>,
    publishable_key: Arc<str>,
    webhook_secret: Arc<str>,
    prices: Arc<StripePriceIds>,
    store: Arc<Mutex<SqliteStore>>,
    verifier: Arc<dyn DiscordIdentityVerifier>,
    now: Arc<dyn Fn() -> i64 + Send + Sync>,
    client: reqwest::Client,
    subscription_lookup: Arc<dyn StripeSubscriptionLookup>,
    change_gate: Arc<tokio::sync::Mutex<()>>,
    limits: Arc<BillingLimits>,
    open_checkouts: Arc<OpenCheckouts>,
}

struct OpenCheckout {
    session_id: String,
    expires_at: i64,
}

type CheckoutSlot = Arc<tokio::sync::Mutex<Option<OpenCheckout>>>;

/// The last Checkout Session of each user and plan family. Holding a slot also keeps the user's
/// other tabs waiting. Memory is enough: one process owns billing, and the webhook logs the
/// duplicate that a restart could let through.
#[derive(Default)]
struct OpenCheckouts {
    slots: Mutex<HashMap<(String, &'static str), CheckoutSlot>>,
}

impl OpenCheckouts {
    fn slot(&self, user_id: &str, family: &'static str, now_ms: i64) -> Option<CheckoutSlot> {
        let mut slots = self.slots.lock().ok()?;
        let key = (user_id.to_owned(), family);
        if let Some(slot) = slots.get(&key) {
            return Some(slot.clone());
        }
        slots.retain(|_, slot| Self::idle_until(slot).is_none_or(|until| until > now_ms));
        if slots.len() >= BILLING_RATE_MAX_ENTRIES
            && let Some(oldest) = slots
                .iter()
                .filter_map(|(key, slot)| Some((Self::idle_until(slot)?, key)))
                .min_by_key(|(until, _)| *until)
                .map(|(_, key)| key.clone())
        {
            slots.remove(&oldest);
        }
        Some(slots.entry(key).or_default().clone())
    }

    /// When a slot stops mattering, or `None` while a request holds it.
    fn idle_until(slot: &CheckoutSlot) -> Option<i64> {
        if Arc::strong_count(slot) > 1 {
            return None;
        }
        let open = slot.try_lock().ok()?;
        Some(open.as_ref().map_or(0, |open| open.expires_at))
    }
}

/// Abuse limits for the billing routes: per client IP for every route, and per Discord user for
/// Checkout Session creation.
struct BillingLimits {
    per_ip: FixedWindowLimiter,
    checkout_burst: FixedWindowLimiter,
    checkout_daily: FixedWindowLimiter,
}

impl BillingLimits {
    fn new() -> Self {
        Self {
            per_ip: FixedWindowLimiter::new(
                BILLING_RATE_MAX,
                BILLING_RATE_WINDOW_MS,
                BILLING_RATE_MAX_ENTRIES,
            ),
            checkout_burst: FixedWindowLimiter::new(
                CHECKOUT_SESSIONS_PER_BURST,
                CHECKOUT_BURST_WINDOW_MS,
                BILLING_RATE_MAX_ENTRIES,
            ),
            checkout_daily: FixedWindowLimiter::new(
                CHECKOUT_SESSIONS_PER_DAY,
                CHECKOUT_DAY_WINDOW_MS,
                BILLING_RATE_MAX_ENTRIES,
            ),
        }
    }

    /// Counts one checkout attempt against both windows. Both are always counted so retrying
    /// while blocked does not open a gap in the daily budget.
    fn checkout_limited(&self, user_id: &str, now_ms: i64) -> bool {
        let burst = self.checkout_burst.hit(user_id, now_ms);
        let daily = self.checkout_daily.hit(user_id, now_ms);
        burst || daily
    }
}

async fn billing_rate_limit(
    State(state): State<StripeState>,
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    if state
        .limits
        .per_ip
        .hit(&client_ip(request.headers()), (state.now)())
    {
        return rate_limited(&state);
    }
    next.run(request).await
}

fn rate_limited(state: &StripeState) -> Response {
    json_no_store_response(
        StatusCode::TOO_MANY_REQUESTS,
        json!({"error":"rate_limited"}),
        state,
    )
}

pub fn stripe_router(config: StripeApiConfig) -> Result<Router, StripeApiConfigError> {
    build_stripe_router(config, None)
}

/// Why Stripe did not answer a Checkout Session request. The adapter has already logged it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StripeCheckoutError {
    Rejected,
    Unavailable,
    InvalidResponse,
}

/// Why a subscription could not be read. An id that Stripe does not have is a settled answer; every
/// other failure leaves the subscription unknown.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StripeLookupError {
    NotFound,
    Unavailable,
}

/// Provider boundary for deterministic offline billing tests. Production always uses Stripe's
/// authenticated HTTPS API; this adapter does not change the provider URL or expose credentials.
#[async_trait::async_trait]
pub trait StripeSubscriptionLookup: Send + Sync {
    async fn retrieve(&self, subscription_id: &str) -> Result<Value, StripeLookupError>;
    /// Reads any other object or list by its route.
    async fn get(&self, _route: &str) -> Result<Value, StripeLookupError> {
        Err(StripeLookupError::Unavailable)
    }
    /// Ends the subscription now, without a final invoice, a credit or a refund.
    async fn cancel(&self, _subscription_id: &str) -> Result<(), StripeLookupError> {
        Err(StripeLookupError::Unavailable)
    }
    async fn schedule(&self, _schedule_id: &str) -> Result<Value, ()> {
        Err(())
    }
    async fn price(&self, _price_id: &str) -> Result<Value, ()> {
        Err(())
    }
    async fn post(
        &self,
        _route: &str,
        _form: &[(String, String)],
        _idempotency: &str,
    ) -> Result<Value, ()> {
        Err(())
    }
    async fn create_checkout(
        &self,
        form: &[(String, String)],
    ) -> Result<Value, StripeCheckoutError> {
        self.post("checkout/sessions", form, "")
            .await
            .map_err(|()| StripeCheckoutError::Unavailable)
    }
    async fn checkout_session(&self, _session_id: &str) -> Result<Value, StripeCheckoutError> {
        Err(StripeCheckoutError::Unavailable)
    }
}

/// An outage or a rate limit at Stripe says nothing about the request, so it is not a refusal.
fn checkout_failure(status: StatusCode) -> StripeCheckoutError {
    if status.is_server_error() || status == StatusCode::TOO_MANY_REQUESTS {
        StripeCheckoutError::Unavailable
    } else {
        StripeCheckoutError::Rejected
    }
}

struct ProviderSubscriptionLookup {
    client: reqwest::Client,
    secret: String,
}

impl ProviderSubscriptionLookup {
    async fn lookup_call(
        &self,
        request: reqwest::RequestBuilder,
    ) -> Result<reqwest::Response, StripeLookupError> {
        let response = request
            .header("Stripe-Version", STRIPE_API_VERSION)
            .basic_auth(&self.secret, Some(""))
            .send()
            .await
            .map_err(|_| StripeLookupError::Unavailable)?;
        if response.status() == StatusCode::NOT_FOUND {
            return Err(StripeLookupError::NotFound);
        }
        response
            .error_for_status()
            .map_err(|_| StripeLookupError::Unavailable)
    }

    async fn checkout_call(
        &self,
        request: reqwest::RequestBuilder,
    ) -> Result<Value, StripeCheckoutError> {
        let response = request
            .header("Stripe-Version", STRIPE_API_VERSION)
            .basic_auth(&self.secret, Some(""))
            .send()
            .await
            .map_err(|error| {
                eprintln!(
                    "[stripe] checkout transport failure timeout={} connect={}",
                    error.is_timeout(),
                    error.is_connect()
                );
                StripeCheckoutError::Unavailable
            })?;
        let status = response.status();
        if !status.is_success() {
            let request_id = response
                .headers()
                .get("request-id")
                .and_then(|value| value.to_str().ok())
                .unwrap_or("unknown")
                .to_owned();
            let body = response.text().await.unwrap_or_default();
            let fields = stripe_error_fields(&body);
            eprintln!(
                "[stripe] checkout rejected status={} request_id={} type={} code={} param={}",
                status.as_u16(),
                request_id,
                fields.kind,
                fields.code,
                fields.param
            );
            return Err(checkout_failure(status));
        }
        response
            .json()
            .await
            .map_err(|_| StripeCheckoutError::InvalidResponse)
    }
}

#[async_trait::async_trait]
impl StripeSubscriptionLookup for ProviderSubscriptionLookup {
    async fn create_checkout(
        &self,
        form: &[(String, String)],
    ) -> Result<Value, StripeCheckoutError> {
        let request = self
            .client
            .post(format!("{STRIPE_API}/checkout/sessions"))
            .form(form);
        self.checkout_call(request).await
    }
    async fn checkout_session(&self, session_id: &str) -> Result<Value, StripeCheckoutError> {
        let request = self
            .client
            .get(format!("{STRIPE_API}/checkout/sessions/{session_id}"));
        self.checkout_call(request).await
    }
    async fn schedule(&self, schedule_id: &str) -> Result<Value, ()> {
        self.client
            .get(format!("{STRIPE_API}/subscription_schedules/{schedule_id}"))
            .header("Stripe-Version", STRIPE_API_VERSION)
            .basic_auth(&self.secret, Some(""))
            .send()
            .await
            .map_err(|_| ())?
            .error_for_status()
            .map_err(|_| ())?
            .json()
            .await
            .map_err(|_| ())
    }
    async fn price(&self, price_id: &str) -> Result<Value, ()> {
        self.client
            .get(format!("{STRIPE_API}/prices/{price_id}"))
            .header("Stripe-Version", STRIPE_API_VERSION)
            .basic_auth(&self.secret, Some(""))
            .send()
            .await
            .map_err(|_| ())?
            .error_for_status()
            .map_err(|_| ())?
            .json()
            .await
            .map_err(|_| ())
    }
    async fn post(
        &self,
        route: &str,
        form: &[(String, String)],
        idempotency: &str,
    ) -> Result<Value, ()> {
        let mut request = self
            .client
            .post(format!("{STRIPE_API}/{route}"))
            .header("Stripe-Version", STRIPE_API_VERSION)
            .basic_auth(&self.secret, Some(""));
        if !idempotency.is_empty() {
            request = request.header("Idempotency-Key", idempotency);
        }
        request
            .form(form)
            .send()
            .await
            .map_err(|_| ())?
            .error_for_status()
            .map_err(|_| ())?
            .json()
            .await
            .map_err(|_| ())
    }
    async fn retrieve(&self, subscription_id: &str) -> Result<Value, StripeLookupError> {
        self.get(&format!("subscriptions/{subscription_id}")).await
    }
    async fn get(&self, route: &str) -> Result<Value, StripeLookupError> {
        self.lookup_call(self.client.get(format!("{STRIPE_API}/{route}")))
            .await?
            .json()
            .await
            .map_err(|_| StripeLookupError::Unavailable)
    }
    async fn cancel(&self, subscription_id: &str) -> Result<(), StripeLookupError> {
        let url = format!("{STRIPE_API}/subscriptions/{subscription_id}");
        self.lookup_call(self.client.delete(url)).await.map(|_| ())
    }
}

pub fn stripe_router_with_subscription_lookup(
    config: StripeApiConfig,
    lookup: Arc<dyn StripeSubscriptionLookup>,
) -> Result<Router, StripeApiConfigError> {
    build_stripe_router(config, Some(lookup))
}

fn build_stripe_router(
    config: StripeApiConfig,
    lookup: Option<Arc<dyn StripeSubscriptionLookup>>,
) -> Result<Router, StripeApiConfigError> {
    if config.secret_key.trim().is_empty() {
        return Err(StripeApiConfigError::MissingSecret);
    }
    if config.publishable_key.trim().is_empty() {
        return Err(StripeApiConfigError::MissingPublishableKey);
    }
    if config.webhook_secret.trim().is_empty() {
        return Err(StripeApiConfigError::MissingWebhookSecret);
    }
    if config.prices.get("plus", "monthly").is_none()
        || [
            &config.prices.plus_monthly,
            &config.prices.plus_yearly,
            &config.prices.premium_monthly,
            &config.prices.premium_yearly,
            &config.prices.max_monthly,
            &config.prices.max_yearly,
        ]
        .iter()
        .any(|id| id.trim().is_empty())
    {
        return Err(StripeApiConfigError::MissingPrice);
    }
    let origin = HeaderValue::from_str(&config.origin).map_err(|_| StripeApiConfigError::Origin)?;
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .build()
        .unwrap_or_else(|_| reqwest::Client::new());
    let subscription_lookup = lookup.unwrap_or_else(|| {
        Arc::new(ProviderSubscriptionLookup {
            client: client.clone(),
            secret: config.secret_key.clone(),
        })
    });
    let state = StripeState {
        origin,
        purchases_enabled: config.purchases_enabled,
        start_consent_required: config.start_consent_required,
        secret_key: Arc::from(config.secret_key),
        publishable_key: Arc::from(config.publishable_key),
        webhook_secret: Arc::from(config.webhook_secret),
        prices: Arc::new(config.prices),
        store: config.store,
        verifier: config.identity_verifier,
        now: config.now,
        client,
        subscription_lookup,
        change_gate: Arc::new(tokio::sync::Mutex::new(())),
        limits: Arc::new(BillingLimits::new()),
        open_checkouts: Arc::new(OpenCheckouts::default()),
    };
    let router = Router::new()
        .route("/api/billing/plans", any(plan_changes::plans))
        .route("/api/billing/change/preview", any(plan_changes::preview))
        .route("/api/billing/change/confirm", any(plan_changes::confirm))
        .route(
            "/api/billing/change/cancel",
            any(plan_changes::cancel_pending),
        )
        .route("/api/billing/checkout", any(checkout))
        .route("/api/billing/checkout/elements", any(checkout_elements))
        .route("/api/billing/checkout/status", any(checkout_status))
        .route("/api/billing/portal", any(portal))
        // `route_layer` covers only the billing routes above; the webhook below stays unlimited.
        .route_layer(axum::middleware::from_fn_with_state(
            state.clone(),
            billing_rate_limit,
        ))
        .route("/webhook/stripe", any(webhook))
        .with_state(state)
        .layer(axum::extract::DefaultBodyLimit::max(256_000));
    Ok(router)
}

#[derive(Deserialize)]
struct CheckoutInput {
    plan: String,
    interval: String,
    locale: Option<String>,
    /// `{"accepted": true, "version": "..."}` once the buyer has ticked the box. Kept as raw JSON
    /// so that any other shape, `null` included, is refused as a missing consent.
    #[serde(default, deserialize_with = "present_value")]
    start_consent: Option<Value>,
}

/// Keeps a field that is `null` apart from one that is absent.
fn present_value<'de, D>(deserializer: D) -> Result<Option<Value>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Value::deserialize(deserializer).map(Some)
}

/// The language of the Stripe form for a site language. The site's Chinese is Traditional. With an
/// unknown language nothing is sent and Stripe follows the browser. Arabic is left out on purpose:
/// `STRIPE_API_VERSION` does not list it, so Stripe would refuse the whole checkout.
fn stripe_locale(site_locale: &str) -> Option<&'static str> {
    [
        ("en", "en"),
        ("pt", "pt"),
        ("fr", "fr"),
        ("es", "es"),
        ("de", "de"),
        ("tr", "tr"),
        ("zh", "zh-TW"),
        ("ru", "ru"),
        ("ko", "ko"),
    ]
    .into_iter()
    .find_map(|(site, stripe)| (site == site_locale).then_some(stripe))
}

fn locale_field(input: &CheckoutInput) -> Option<(&'static str, String)> {
    let locale = stripe_locale(input.locale.as_deref()?)?;
    Some(("locale", locale.to_owned()))
}

/// Keeps on the Checkout Session and on the subscription that the buyer asked for the plan to start
/// now. The time is the server's, never the browser's. `None` refuses the checkout: the box was not
/// ticked, its wording is another one, or it is required and the request does not mention it.
fn start_consent_fields(
    state: &StripeState,
    input: &CheckoutInput,
) -> Option<Vec<(&'static str, String)>> {
    let Some(consent) = &input.start_consent else {
        return (!state.start_consent_required).then(Vec::new);
    };
    if consent.get("accepted").and_then(Value::as_bool) != Some(true)
        || consent.get("version").and_then(Value::as_str) != Some(START_CONSENT_VERSION)
    {
        return None;
    }
    let at = time::OffsetDateTime::from_unix_timestamp((state.now)() / 1000)
        .ok()?
        .format(&time::format_description::well_known::Rfc3339)
        .ok()?;
    Some(vec![
        ("metadata[start_consent]", "accepted".to_owned()),
        (
            "metadata[start_consent_version]",
            START_CONSENT_VERSION.to_owned(),
        ),
        ("metadata[start_consent_at]", at.clone()),
        (
            "subscription_data[metadata][start_consent]",
            "accepted".to_owned(),
        ),
        (
            "subscription_data[metadata][start_consent_version]",
            START_CONSENT_VERSION.to_owned(),
        ),
        ("subscription_data[metadata][start_consent_at]", at),
    ])
}

/// Plans of which a user can have only one. Premium for 2 servers (`premium`) and for 5 (`max`)
/// are one family: seats do not stack across subscriptions, so a second one would only charge
/// twice. Plus is a separate product and can be bought next to Premium.
fn plan_family(plan: &str) -> &'static [&'static str] {
    match plan {
        "premium" | "max" => &["premium", "max"],
        _ => &["plus"],
    }
}

/// Why no Checkout Session was opened. Nothing is charged in any of these cases.
#[derive(Debug, PartialEq, Eq)]
enum CheckoutRefusal {
    /// The user already pays for the requested plan family; change or manage it in the account
    /// instead.
    SubscriptionExists,
    /// Without the saved subscriptions a second charge cannot be ruled out.
    StoreUnavailable,
    RateLimited,
    Stripe(StripeCheckoutError),
}

impl From<StripeCheckoutError> for CheckoutRefusal {
    fn from(error: StripeCheckoutError) -> Self {
        Self::Stripe(error)
    }
}

fn store_unavailable(error: impl std::fmt::Display) -> CheckoutRefusal {
    eprintln!("[stripe] billing request stopped, saved subscriptions unavailable: {error}");
    CheckoutRefusal::StoreUnavailable
}

fn checkout_refused(refusal: CheckoutRefusal, state: &StripeState) -> Response {
    match refusal {
        CheckoutRefusal::SubscriptionExists => json_response(
            StatusCode::CONFLICT,
            json!({"error":"subscription_exists"}),
            state,
        ),
        CheckoutRefusal::StoreUnavailable => json_no_store_response(
            StatusCode::SERVICE_UNAVAILABLE,
            json!({"error":"billing_unavailable"}),
            state,
        ),
        CheckoutRefusal::RateLimited => rate_limited(state),
        CheckoutRefusal::Stripe(error) => checkout_provider_failed(error, state),
    }
}

fn checkout_provider_failed(error: StripeCheckoutError, state: &StripeState) -> Response {
    let code = match error {
        StripeCheckoutError::Rejected => "stripe_provider_rejected",
        StripeCheckoutError::Unavailable => "stripe_unavailable",
        StripeCheckoutError::InvalidResponse => "stripe_response",
    };
    json_response(StatusCode::BAD_GATEWAY, json!({"error":code}), state)
}

/// Reuses the user's Stripe customer and refuses a plan family the user already pays for. Size
/// and interval changes go through the plan-change routes.
fn checkout_customer(
    state: &StripeState,
    user_id: &str,
    plan: &str,
) -> Result<Option<String>, CheckoutRefusal> {
    let now = (state.now)();
    let store = state.store.lock().map_err(store_unavailable)?;
    for owned in plan_family(plan) {
        if store
            .has_live_stripe_subscription(user_id, owned, now)
            .map_err(store_unavailable)?
        {
            return Err(CheckoutRefusal::SubscriptionExists);
        }
    }
    store
        .stripe_customer_for_user(user_id)
        .map_err(store_unavailable)
}

/// Whether an earlier Checkout Session of the user is still open. A paid one refuses the purchase
/// until its webhook has saved the subscription; from then on the saved status decides.
async fn earlier_checkout_is_open(
    state: &StripeState,
    user_id: &str,
    plan: &str,
    session_id: &str,
) -> Result<bool, CheckoutRefusal> {
    let session = state
        .subscription_lookup
        .checkout_session(session_id)
        .await?;
    match session.get("status").and_then(Value::as_str) {
        Some("open") => Ok(true),
        Some("expired") => Ok(false),
        Some("complete") => {
            let Some(subscription_id) = session.get("subscription").and_then(Value::as_str) else {
                return Err(CheckoutRefusal::SubscriptionExists);
            };
            let saved = state
                .store
                .lock()
                .map_err(store_unavailable)?
                .stripe_subscription(subscription_id)
                .map_err(store_unavailable)?;
            if saved.is_none() {
                return Err(CheckoutRefusal::SubscriptionExists);
            }
            checkout_customer(state, user_id, plan).map(|_| false)
        }
        _ => Err(StripeCheckoutError::InvalidResponse.into()),
    }
}

/// Opens a Checkout Session after closing the user's earlier one for the same plan family, so two
/// tabs cannot both be paid.
async fn open_checkout(
    state: &StripeState,
    user_id: &str,
    plan: &str,
    form: Vec<(&'static str, String)>,
) -> Result<Value, CheckoutRefusal> {
    let slot = state
        .open_checkouts
        .slot(user_id, plan_family(plan)[0], (state.now)())
        .ok_or(CheckoutRefusal::StoreUnavailable)?;
    let mut last = slot.lock().await;
    let now = (state.now)();
    // A refusal creates no session, so it must not use up one of the user's attempts.
    let customer = checkout_customer(state, user_id, plan)?;
    let mut earlier = None;
    if let Some(open) = last.as_ref().filter(|open| open.expires_at > now)
        && earlier_checkout_is_open(state, user_id, plan, &open.session_id).await?
    {
        earlier = Some(open.session_id.clone());
    }
    if state.limits.checkout_limited(user_id, now) {
        return Err(CheckoutRefusal::RateLimited);
    }
    if let Some(session_id) = earlier {
        let route = format!("checkout/sessions/{session_id}/expire");
        let closed = state.subscription_lookup.post(&route, &[], "").await;
        // It may have been paid, or have run out, between the two calls.
        if closed.is_err() && earlier_checkout_is_open(state, user_id, plan, &session_id).await? {
            eprintln!("[stripe] checkout stopped, the earlier session could not be closed");
            return Err(StripeCheckoutError::Unavailable.into());
        }
    }
    let form = form
        .into_iter()
        .map(|(key, value)| (key.to_owned(), value))
        .chain(customer.map(|customer| ("customer".to_owned(), customer)))
        .collect::<Vec<_>>();
    let session = state.subscription_lookup.create_checkout(&form).await?;
    *last = session
        .get("id")
        .and_then(Value::as_str)
        .filter(|id| valid_stripe_session_id(id))
        .map(|id| OpenCheckout {
            session_id: id.to_owned(),
            expires_at: now + CHECKOUT_SESSION_LIFE_MS,
        });
    Ok(session)
}

#[derive(Deserialize)]
struct CheckoutStatusInput {
    session_id: String,
}

async fn checkout(
    State(state): State<StripeState>,
    method: Method,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if method == Method::OPTIONS {
        return cors(StatusCode::NO_CONTENT, "", &state);
    }
    if method != Method::POST {
        return cors(StatusCode::METHOD_NOT_ALLOWED, "method not allowed", &state);
    }
    if let Some(response) = purchases_paused(&state) {
        return response;
    }
    let user = match identity(&state, &headers).await {
        Ok(user) => user,
        Err(error) => return identity_refused(error, &state),
    };
    let Ok(input) = serde_json::from_slice::<CheckoutInput>(&body) else {
        return cors(StatusCode::BAD_REQUEST, "invalid checkout request", &state);
    };
    let Some((price, seats)) = state.prices.get(&input.plan, &input.interval) else {
        return cors(StatusCode::BAD_REQUEST, "unsupported plan", &state);
    };
    let Some(start_consent) = start_consent_fields(&state, &input) else {
        return cors(StatusCode::BAD_REQUEST, "start consent required", &state);
    };
    let (success_url, cancel_url) =
        hosted_return_urls(state.origin.to_str().unwrap_or("https://vozen.org"));
    let mut form = vec![
        ("mode", "subscription".to_owned()),
        ("line_items[0][price]", price.to_owned()),
        ("line_items[0][quantity]", "1".to_owned()),
        ("client_reference_id", user.id.clone()),
        ("metadata[discord_user_id]", user.id.clone()),
        ("metadata[plan]", input.plan.clone()),
        ("metadata[seats]", seats.to_string()),
        (
            "subscription_data[metadata][discord_user_id]",
            user.id.clone(),
        ),
        ("subscription_data[metadata][plan]", input.plan.clone()),
        ("subscription_data[metadata][seats]", seats.to_string()),
        // Use Stripe-hosted Checkout so payment remains available even when a CDN security
        // policy blocks third-party scripts or frames on vozen.org. Stripe returns customers to
        // the account page after success and to pricing when they cancel.
        ("ui_mode", "hosted_page".to_owned()),
        ("success_url", success_url),
        ("cancel_url", cancel_url),
        ("allow_promotion_codes", "true".to_owned()),
    ];
    form.extend(start_consent);
    form.extend(locale_field(&input));
    let session = match open_checkout(&state, &user.id, &input.plan, form).await {
        Ok(session) => session,
        Err(refusal) => return checkout_refused(refusal, &state),
    };
    match session.get("url").and_then(Value::as_str) {
        Some(url) => json_response(StatusCode::OK, json!({ "url": url }), &state),
        None => checkout_provider_failed(StripeCheckoutError::InvalidResponse, &state),
    }
}

/// The success and cancel addresses of the Stripe-hosted page. Stripe fills in the session id,
/// which the account page needs to confirm the payment.
fn hosted_return_urls(origin: &str) -> (String, String) {
    let origin = origin.trim_end_matches('/');
    (
        format!("{origin}/account/?checkout=return&session_id={{CHECKOUT_SESSION_ID}}"),
        format!("{origin}/premium#plans"),
    )
}

/// Creates a Checkout Session for Stripe's custom Checkout / Payment Element integration.
/// The client secret is deliberately returned with no-store caching and is never persisted by
/// the browser. Stripe remains responsible for every payment field and confirmation.
async fn checkout_elements(
    State(state): State<StripeState>,
    method: Method,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if method == Method::OPTIONS {
        return cors(StatusCode::NO_CONTENT, "", &state);
    }
    if method != Method::POST {
        return cors(StatusCode::METHOD_NOT_ALLOWED, "method not allowed", &state);
    }
    if let Some(response) = purchases_paused(&state) {
        return response;
    }
    let user = match identity(&state, &headers).await {
        Ok(user) => user,
        Err(error) => return identity_refused(error, &state),
    };
    let Ok(input) = serde_json::from_slice::<CheckoutInput>(&body) else {
        return cors(StatusCode::BAD_REQUEST, "invalid checkout request", &state);
    };
    let Some((price, seats)) = state.prices.get(&input.plan, &input.interval) else {
        return cors(StatusCode::BAD_REQUEST, "unsupported plan", &state);
    };
    let Some(start_consent) = start_consent_fields(&state, &input) else {
        return cors(StatusCode::BAD_REQUEST, "start consent required", &state);
    };
    let mut form = vec![
        ("mode", "subscription".to_owned()),
        ("line_items[0][price]", price.to_owned()),
        ("line_items[0][quantity]", "1".to_owned()),
        ("client_reference_id", user.id.clone()),
        ("metadata[discord_user_id]", user.id.clone()),
        ("metadata[plan]", input.plan.clone()),
        ("metadata[seats]", seats.to_string()),
        (
            "subscription_data[metadata][discord_user_id]",
            user.id.clone(),
        ),
        ("subscription_data[metadata][plan]", input.plan.clone()),
        ("subscription_data[metadata][seats]", seats.to_string()),
        // The production Stripe account rejects Checkout's custom UI mode. Its pinned
        // API contract accepts the embedded page instead, which still keeps Checkout
        // inside Vozen and never sends card data through our application.
        ("ui_mode", "embedded_page".to_owned()),
        ("redirect_on_completion", "never".to_owned()),
        ("allow_promotion_codes", "true".to_owned()),
    ];
    form.extend(start_consent);
    form.extend(locale_field(&input));
    let session = match open_checkout(&state, &user.id, &input.plan, form).await {
        Ok(session) => session,
        Err(refusal) => return checkout_refused(refusal, &state),
    };
    match (
        session.get("id").and_then(Value::as_str),
        session.get("client_secret").and_then(Value::as_str),
    ) {
        (Some(session_id), Some(client_secret)) => json_no_store_response(
            StatusCode::OK,
            json!({
                "sessionId": session_id,
                "clientSecret": client_secret,
                "publishableKey": &*state.publishable_key,
            }),
            &state,
        ),
        _ => checkout_provider_failed(StripeCheckoutError::InvalidResponse, &state),
    }
}

/// Returns only state needed to resume a redirect payment method. The request is bound to the
/// Discord identity recorded on the Checkout Session, so a guessed session ID cannot be queried
/// by another signed-in user.
async fn checkout_status(
    State(state): State<StripeState>,
    method: Method,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if method == Method::OPTIONS {
        return cors(StatusCode::NO_CONTENT, "", &state);
    }
    if method != Method::POST {
        return cors(StatusCode::METHOD_NOT_ALLOWED, "method not allowed", &state);
    }
    let user = match identity(&state, &headers).await {
        Ok(user) => user,
        Err(error) => return identity_refused(error, &state),
    };
    let Ok(input) = serde_json::from_slice::<CheckoutStatusInput>(&body) else {
        return cors(
            StatusCode::BAD_REQUEST,
            "invalid checkout status request",
            &state,
        );
    };
    if !valid_stripe_session_id(&input.session_id) {
        return cors(StatusCode::BAD_REQUEST, "invalid checkout session", &state);
    }
    match state
        .subscription_lookup
        .checkout_session(&input.session_id)
        .await
    {
        Ok(session)
            if session.get("client_reference_id").and_then(Value::as_str)
                == Some(user.id.as_str()) =>
        {
            json_no_store_response(
                StatusCode::OK,
                json!({
                    "status": session.get("status").and_then(Value::as_str).unwrap_or("unknown"),
                    "paymentStatus": session.get("payment_status").and_then(Value::as_str).unwrap_or("unknown"),
                }),
                &state,
            )
        }
        Ok(_) => json_no_store_response(
            StatusCode::FORBIDDEN,
            json!({"error":"checkout_identity_mismatch"}),
            &state,
        ),
        Err(error) => checkout_provider_failed(error, &state),
    }
}

fn valid_stripe_session_id(value: &str) -> bool {
    value.starts_with("cs_")
        && value.len() <= 255
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
}

async fn portal(State(state): State<StripeState>, method: Method, headers: HeaderMap) -> Response {
    if method == Method::OPTIONS {
        return cors(StatusCode::NO_CONTENT, "", &state);
    }
    if method != Method::POST {
        return cors(StatusCode::METHOD_NOT_ALLOWED, "method not allowed", &state);
    }
    let user = match identity(&state, &headers).await {
        Ok(user) => user,
        Err(error) => return identity_refused(error, &state),
    };
    let customer = state
        .store
        .lock()
        .map_err(store_unavailable)
        .and_then(|store| {
            store
                .stripe_customer_for_user(&user.id)
                .map_err(store_unavailable)
        });
    let customer = match customer {
        Ok(Some(customer)) => customer,
        Ok(None) => {
            return json_response(
                StatusCode::NOT_FOUND,
                json!({"error":"no_subscription"}),
                &state,
            );
        }
        // A failed read does not mean that the user pays for nothing.
        Err(refusal) => return checkout_refused(refusal, &state),
    };
    let form = [
        ("customer", customer),
        (
            "return_url",
            format!(
                "{}/account",
                state.origin.to_str().unwrap_or("https://vozen.org")
            ),
        ),
    ];
    match state
        .client
        .post(format!("{STRIPE_API}/billing_portal/sessions"))
        .header("Stripe-Version", STRIPE_API_VERSION)
        .basic_auth(&*state.secret_key, Some(""))
        .form(&form)
        .send()
        .await
    {
        Ok(response) if response.status().is_success() => match response
            .json::<Value>()
            .await
            .ok()
            .and_then(|v| v.get("url").and_then(Value::as_str).map(str::to_owned))
        {
            Some(url) => json_response(StatusCode::OK, json!({"url": url}), &state),
            None => json_response(
                StatusCode::BAD_GATEWAY,
                json!({"error":"stripe_response"}),
                &state,
            ),
        },
        _ => json_response(
            StatusCode::BAD_GATEWAY,
            json!({"error":"stripe_unavailable"}),
            &state,
        ),
    }
}

/// Why a webhook was not accepted. Stripe retries every answer other than 200.
#[derive(Debug)]
struct WebhookRefusal {
    status: StatusCode,
    reason: String,
}

impl WebhookRefusal {
    fn invalid(reason: impl Into<String>) -> Self {
        Self {
            status: StatusCode::BAD_REQUEST,
            reason: reason.into(),
        }
    }

    /// Stripe could not settle the question now; the same event can succeed later.
    fn unsettled(reason: impl Into<String>) -> Self {
        Self {
            status: StatusCode::SERVICE_UNAVAILABLE,
            reason: reason.into(),
        }
    }

    fn store(error: impl std::fmt::Display) -> Self {
        Self {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            reason: error.to_string(),
        }
    }

    /// Provider ids only: never the user id, the metadata or the body.
    fn log_line(&self, event: &Value) -> String {
        fn text(value: Option<&Value>) -> &str {
            value.and_then(Value::as_str).unwrap_or("unknown")
        }
        let kind = text(event.get("type"));
        let object = event.pointer("/data/object").unwrap_or(&Value::Null);
        let subscription = if kind.starts_with("customer.subscription.") {
            text(object.get("id"))
        } else {
            invoice_subscription_id(object).unwrap_or("unknown")
        };
        format!(
            "[stripe] webhook rejected event_id={} type={kind} subscription={subscription} reason={:?} status={}",
            text(event.get("id")),
            self.reason,
            self.status.as_u16()
        )
    }
}

fn webhook_store<T>(
    state: &StripeState,
    read: impl FnOnce(&SqliteStore) -> Result<T, StoreError>,
) -> Result<T, WebhookRefusal> {
    let store = state.store.lock().map_err(WebhookRefusal::store)?;
    read(&store).map_err(WebhookRefusal::store)
}

async fn webhook(State(state): State<StripeState>, headers: HeaderMap, body: Bytes) -> Response {
    let event = match signed_event(&state, &headers, &body) {
        Ok(event) => event,
        // Without a valid signature the body is not trusted, so nothing from it is logged.
        Err(refusal) => {
            eprintln!(
                "[stripe] webhook rejected reason={:?} status={}",
                refusal.reason,
                refusal.status.as_u16()
            );
            return refusal.status.into_response();
        }
    };
    match apply_webhook(&state, &event).await {
        Ok(()) => StatusCode::OK.into_response(),
        Err(refusal) => {
            eprintln!("{}", refusal.log_line(&event));
            refusal.status.into_response()
        }
    }
}

fn signed_event(
    state: &StripeState,
    headers: &HeaderMap,
    body: &[u8],
) -> Result<Value, WebhookRefusal> {
    let signature = headers
        .get("stripe-signature")
        .and_then(|v| v.to_str().ok())
        .ok_or_else(|| WebhookRefusal::invalid("missing signature"))?;
    let now = (state.now)() / 1000;
    if !verify_signature(body, signature, &state.webhook_secret, now) {
        return Err(WebhookRefusal {
            status: StatusCode::UNAUTHORIZED,
            reason: "invalid signature".into(),
        });
    }
    serde_json::from_slice(body).map_err(|_| WebhookRefusal::invalid("invalid JSON"))
}

async fn apply_webhook(state: &StripeState, event: &Value) -> Result<(), WebhookRefusal> {
    let event_id = event.get("id").and_then(Value::as_str).unwrap_or_default();
    let event_type = event
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if event_id.is_empty() {
        return Err(WebhookRefusal::invalid("missing event id"));
    }
    let object = event
        .pointer("/data/object")
        .cloned()
        .unwrap_or(Value::Null);
    let mut input = stripe_event_input(event_type, &object).map_err(WebhookRefusal::invalid)?;
    let live = state.secret_key.starts_with("sk_live_") || state.secret_key.starts_with("rk_live_");
    if event
        .get("livemode")
        .and_then(Value::as_bool)
        .is_some_and(|mode| mode != live)
    {
        return Err(WebhookRefusal::invalid("wrong livemode"));
    }
    // `None` keeps compatibility with pre-price legacy event fixtures.
    if event_type == "invoice.paid"
        && let Some(paid) =
            paid_invoice_plan(&object, &state.prices).map_err(WebhookRefusal::invalid)?
    {
        input = paid;
    }
    if webhook_store(state, |db| db.stripe_event_processed(event_id))? {
        return Ok(());
    }
    if payment_taken_back(event_type, &object) {
        input = end_reversed_plan(state, event_id, &object).await?;
    }
    let mut ignore_paid_invoice = false;
    if let StripeEventInput::InvoicePaidPlan {
        subscription_id,
        paid,
        ..
    } = &mut input
    {
        let previous = webhook_store(state, |db| db.stripe_paid_invoice_stamp(subscription_id))?;
        if let Some((previous_id, issued, previous_plan)) = previous
            && issued == paid.issued_at
            && previous_plan != paid.plan
            && previous_id != paid.invoice_id
        {
            let value = state
                .subscription_lookup
                .retrieve(subscription_id)
                .await
                .map_err(|_| WebhookRefusal::unsettled("subscription lookup failed"))?;
            let customer = object
                .get("customer")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let latest = value
                .get("latest_invoice")
                .and_then(Value::as_str)
                .or_else(|| value.pointer("/latest_invoice/id").and_then(Value::as_str));
            if value.get("id").and_then(Value::as_str) != Some(subscription_id.as_str())
                || value.get("customer").and_then(Value::as_str) != Some(customer)
                || value.get("livemode").and_then(Value::as_bool) != Some(live)
            {
                return Err(WebhookRefusal::unsettled("subscription lookup mismatch"));
            }
            if latest == Some(previous_id.as_str()) {
                ignore_paid_invoice = true;
            } else if latest == Some(paid.invoice_id.as_str()) {
                paid.canonical_previous_invoice = Some(previous_id);
            } else {
                return Err(WebhookRefusal::unsettled("latest invoice not settled"));
            }
        }
    }
    if ignore_paid_invoice {
        input = StripeEventInput::Ignored;
    }
    let recovered = if let StripeEventInput::InvoicePaid {
        subscription_id, ..
    }
    | StripeEventInput::InvoicePaidPlan {
        subscription_id, ..
    } = &input
    {
        let existing = webhook_store(state, |db| db.stripe_subscription(subscription_id))?;
        if let Some(existing) = existing {
            if object
                .get("customer")
                .and_then(Value::as_str)
                .is_some_and(|id| id != existing.customer_id)
            {
                return Err(WebhookRefusal::invalid("customer mismatch"));
            }
            None
        } else {
            let priced = matches!(input, StripeEventInput::InvoicePaidPlan { .. });
            Some(recover_subscription(state, subscription_id, &object, priced).await?)
        }
    } else {
        None
    };
    let outcome = webhook_store(state, |store| {
        store.apply_stripe_event_once_with_subscription(
            event_id,
            &input,
            recovered.as_ref(),
            (state.now)(),
        )
    })?;
    if outcome == StripeEventApplyOutcome::Applied {
        log_duplicate_subscription(state, event_id, &input);
    }
    Ok(())
}

/// Reads the subscription of an invoice from Stripe when it is not stored yet.
async fn recover_subscription(
    state: &StripeState,
    subscription_id: &str,
    invoice: &Value,
    priced: bool,
) -> Result<StripeSubscriptionInput, WebhookRefusal> {
    if !plan_changes::provider_id(subscription_id, "sub_") {
        return Err(WebhookRefusal::invalid("invalid subscription id"));
    }
    let Some(customer) = invoice
        .get("customer")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
    else {
        return Err(WebhookRefusal::invalid("invoice missing customer"));
    };
    let mut value = state
        .subscription_lookup
        .retrieve(subscription_id)
        .await
        .map_err(|_| WebhookRefusal::unsettled("subscription lookup failed"))?;
    if priced {
        // Portal changes do not rewrite Checkout metadata. Only the configured Price
        // identifies today's plan; the immutable Discord identity still comes from Stripe.
        let Some((plan, seats)) = value
            .pointer("/items/data/0/price/id")
            .and_then(Value::as_str)
            .and_then(|id| state.prices.plan_for_price(id))
        else {
            return Err(WebhookRefusal::invalid("unknown subscription price"));
        };
        value["metadata"]["plan"] = json!(plan);
        value["metadata"]["seats"] = json!(seats.to_string());
    }
    recovered_subscription(&value, subscription_id, customer, state)
        .ok_or_else(|| WebhookRefusal::invalid("subscription cannot be recovered"))
}

/// Whether the event takes a payment back: a full refund, or a lost dispute of any amount, because a
/// currency conversion can make the disputed amount lower than the payment. A partial refund, and a
/// dispute with any other status, take nothing back.
fn payment_taken_back(event_type: &str, object: &Value) -> bool {
    match event_type {
        "charge.refunded" => object.get("refunded").and_then(Value::as_bool) == Some(true),
        // A dispute that nobody can answer can already be lost when it is created.
        "charge.dispute.created" | "charge.dispute.closed" => {
            object.get("status").and_then(Value::as_str) == Some("lost")
        }
        _ => false,
    }
}

/// The id of a linked object, which Stripe sends as text or as the whole object.
fn linked_id<'a>(value: Option<&'a Value>, prefix: &str) -> Option<&'a str> {
    let value = value?;
    value
        .as_str()
        .or_else(|| value.get("id")?.as_str())
        .filter(|id| plan_changes::provider_id(id, prefix))
}

/// The payment intent of a charge or a dispute. Stripe can leave it out of a dispute, and then the
/// disputed charge names it.
async fn payment_intent_of(
    state: &StripeState,
    object: &Value,
) -> Result<Option<String>, WebhookRefusal> {
    if let Some(payment) = linked_id(object.get("payment_intent"), "pi_") {
        return Ok(Some(payment.to_owned()));
    }
    let charge = object.get("charge");
    let Some(id) = linked_id(charge, "ch_").or_else(|| linked_id(charge, "py_")) else {
        return Ok(None);
    };
    let charge = state
        .subscription_lookup
        .get(&format!("charges/{id}"))
        .await
        .map_err(|_| WebhookRefusal::unsettled("charge lookup failed"))?;
    Ok(linked_id(charge.get("payment_intent"), "pi_").map(str::to_owned))
}

/// The invoice that a charge or a dispute belongs to, or `None` for a payment without one. Old API
/// versions name it on the charge. Since Basil only the invoice payments link the two.
async fn invoice_of_payment(
    state: &StripeState,
    object: &Value,
) -> Result<Option<Value>, WebhookRefusal> {
    let mut invoice = linked_id(object.get("invoice"), "in_").map(str::to_owned);
    if invoice.is_none()
        && let Some(payment) = payment_intent_of(state, object).await?
    {
        let route = format!(
            "invoice_payments?status=paid&payment[type]=payment_intent&payment[payment_intent]={payment}"
        );
        let payments = state
            .subscription_lookup
            .get(&route)
            .await
            .map_err(|_| WebhookRefusal::unsettled("payment lookup failed"))?;
        let mut invoices = payments
            .get("data")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .map(|paid| linked_id(paid.get("invoice"), "in_"));
        let first = invoices.next().flatten();
        // Stripe allows one payment for several invoices. No Vozen plan is paid like that.
        if invoices.any(|other| other != first) {
            return Err(WebhookRefusal::invalid("payment of several invoices"));
        }
        invoice = first.map(str::to_owned);
    }
    let Some(id) = invoice else {
        return Ok(None);
    };
    state
        .subscription_lookup
        .get(&format!("invoices/{id}"))
        .await
        .map(Some)
        .map_err(|_| WebhookRefusal::unsettled("invoice lookup failed"))
}

/// Ends the plan when a payment for its current period was refunded or lost, and stops its
/// subscription at Stripe, which would otherwise charge the next period. After an upgrade that keeps
/// the period, the first payment and the upgrade both count. After a change from monthly to yearly
/// only the yearly payment does. Access ends first. When Stripe does not confirm the cancellation
/// the event is refused, so Stripe sends it again and both steps repeat safely.
async fn end_reversed_plan(
    state: &StripeState,
    event_id: &str,
    object: &Value,
) -> Result<StripeEventInput, WebhookRefusal> {
    let unchanged = |reason: &str| {
        eprintln!(
            "[stripe] refund or lost dispute ends no plan event_id={event_id} reason={reason:?}"
        );
        Ok(StripeEventInput::Ignored)
    };
    let Some(invoice) = invoice_of_payment(state, object).await? else {
        return unchanged("payment without an invoice");
    };
    let Ok(subscription_id) = invoice_subscription_id(&invoice) else {
        return unchanged("invoice without a subscription");
    };
    let known = webhook_store(state, |db| db.stripe_subscription(subscription_id))?;
    let (status, recovered) = match known {
        Some(known) => {
            if invoice.get("customer").and_then(Value::as_str) != Some(known.customer_id.as_str()) {
                return Err(WebhookRefusal::invalid("customer mismatch"));
            }
            (known.status, None)
        }
        // The refund can arrive before the payment does. Anything that is not a Vozen plan ends here.
        None => match recover_subscription(state, subscription_id, &invoice, true).await {
            Ok(found) => (found.status.clone(), Some(found)),
            Err(refusal) if refusal.status == StatusCode::BAD_REQUEST => {
                return unchanged("unknown subscription");
            }
            Err(refusal) => return Err(refusal),
        },
    };
    let refused =
        |reason: &str| WebhookRefusal::invalid(format!("{reason} subscription={subscription_id}"));
    let Some(StripeEventInput::InvoicePaidPlan {
        period_end: Some(period_end),
        paid,
        ..
    }) = paid_invoice_plan(&invoice, &state.prices).map_err(|reason| refused(&reason))?
    else {
        return Err(refused("invoice without a price"));
    };
    let ended = webhook_store(state, |db| {
        db.end_stripe_paid_period(
            subscription_id,
            recovered.as_ref(),
            &paid,
            period_end,
            (state.now)(),
        )
    })?;
    if !ended {
        return unchanged("invoice of a period that is not the current one");
    }
    if !matches!(status.as_str(), "canceled" | "incomplete_expired") {
        match state.subscription_lookup.cancel(subscription_id).await {
            // Stripe answers 404 for a subscription that was already cancelled. Its reference does
            // not say so. With any other answer the event is refused until the
            // `customer.subscription.deleted` event stores the cancellation.
            Ok(()) | Err(StripeLookupError::NotFound) => {}
            Err(StripeLookupError::Unavailable) => {
                return Err(WebhookRefusal::unsettled(format!(
                    "access ended but the subscription is not cancelled at Stripe subscription={subscription_id}"
                )));
            }
        }
    }
    eprintln!(
        "[stripe] refund or lost dispute ended the plan event_id={event_id} subscription={subscription_id}"
    );
    Ok(StripeEventInput::SubscriptionUpdated {
        subscription_id: subscription_id.into(),
        period_end: None,
        status: Some("canceled".into()),
    })
}

/// A restart forgets the open Checkout Sessions, so two of them can still both be paid. This only
/// leaves a trace: nothing is cancelled or refunded without the owner.
fn log_duplicate_subscription(state: &StripeState, event_id: &str, input: &StripeEventInput) {
    let StripeEventInput::Checkout {
        subscription_id,
        user_id,
        plan,
        ..
    } = input
    else {
        return;
    };
    let Ok(store) = state.store.lock() else {
        return;
    };
    for owned in plan_family(plan) {
        if let Ok(Some(other)) =
            store.other_live_stripe_subscription(user_id, owned, subscription_id, (state.now)())
        {
            eprintln!(
                "[stripe] duplicate subscription event_id={event_id} subscription={subscription_id} other={other} plan={plan}"
            );
        }
    }
}

/// Select the charged recurring line, not a negative credit for the previous plan. An invoice can
/// also charge the rest of the current period next to the following one; the line that ends last
/// is the plan the customer keeps. Reject truncated/ambiguous invoices rather than guessing from
/// line zero or stale metadata.
fn paid_invoice_plan(
    object: &Value,
    prices: &StripePriceIds,
) -> Result<Option<StripeEventInput>, String> {
    let lines = object
        .pointer("/lines/data")
        .and_then(Value::as_array)
        .ok_or("invoice without lines")?;
    if !lines
        .iter()
        .any(|line| line.get("price").is_some() || line.get("pricing").is_some())
    {
        return Ok(None);
    }
    if object.pointer("/lines/has_more").and_then(Value::as_bool) == Some(true)
        || object.get("status").and_then(Value::as_str) != Some("paid")
        || object.get("paid").and_then(Value::as_bool) == Some(false)
    {
        return Err("invoice truncated or not paid".into());
    }
    let subscription = invoice_subscription_id(object)?;
    let invoice_id = object
        .get("id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .ok_or("invoice missing id")?;
    let issued_at = object
        .get("created")
        .and_then(Value::as_i64)
        .filter(|v| *v > 0)
        .and_then(stripe_period_end_ms)
        .ok_or("invoice missing date")?;
    let mut charged = Vec::new();
    for line in lines {
        let amount = line.get("amount").and_then(Value::as_i64);
        if amount.ok_or("invoice line missing amount")? < 0 {
            continue;
        }
        let price = line
            .pointer("/price/id")
            .and_then(Value::as_str)
            .or_else(|| line.get("price").and_then(Value::as_str))
            .or_else(|| {
                line.pointer("/pricing/price_details/price")
                    .and_then(Value::as_str)
            })
            .ok_or("invoice line missing price")?;
        let (plan, seats) = prices
            .plan_for_price(price)
            .ok_or_else(|| format!("unknown price {price}"))?;
        if line.get("quantity").and_then(Value::as_i64) != Some(1) {
            return Err("invoice line quantity is not one".into());
        }
        if let Some(parent) = line.get("parent").filter(|value| !value.is_null()) {
            if parent.get("type").and_then(Value::as_str) != Some("subscription_item_details")
                || parent
                    .pointer("/subscription_item_details/subscription")
                    .and_then(Value::as_str)
                    != Some(subscription)
            {
                return Err("invoice line of another subscription".into());
            }
        } else if line.get("type").and_then(Value::as_str) != Some("subscription") {
            return Err("invoice line is not a subscription".into());
        }
        let period = |key: &str| {
            line.pointer(key)
                .and_then(Value::as_i64)
                .filter(|value| *value > 0)
                .and_then(stripe_period_end_ms)
        };
        let (Some(starts_at), Some(period_end)) = (period("/period/start"), period("/period/end"))
        else {
            return Err("invoice line missing period".into());
        };
        if starts_at >= period_end {
            return Err("invoice line with an invalid period".into());
        }
        charged.push((period_end, starts_at, plan, seats));
    }
    let latest = *charged
        .iter()
        .max_by_key(|(period_end, ..)| *period_end)
        .ok_or("invoice without a charged line")?;
    let (period_end, starts_at, plan, seats) = latest;
    if charged
        .iter()
        .any(|(end, _, other, _)| *end == period_end && *other != plan)
    {
        return Err("invoice charges two plans for the same period".into());
    }
    Ok(Some(StripeEventInput::InvoicePaidPlan {
        subscription_id: subscription.into(),
        period_end: Some(period_end),
        paid: StripePaidPlan {
            invoice_id: invoice_id.into(),
            issued_at,
            starts_at,
            plan: plan.into(),
            seats,
            canonical_previous_invoice: None,
        },
    }))
}

fn recovered_subscription(
    value: &Value,
    id: &str,
    customer: &str,
    state: &StripeState,
) -> Option<StripeSubscriptionInput> {
    let live = state.secret_key.starts_with("sk_live_") || state.secret_key.starts_with("rk_live_");
    if value.get("id")?.as_str()? != id
        || value.get("customer")?.as_str()? != customer
        || value.get("livemode")?.as_bool()? != live
    {
        return None;
    }
    let metadata = value.get("metadata")?;
    let user_id = metadata.get("discord_user_id")?.as_str()?.trim();
    if user_id.is_empty() {
        return None;
    }
    let plan = metadata.get("plan")?.as_str()?;
    let items = value.pointer("/items/data")?.as_array()?;
    if items.len() != 1 || items[0].get("quantity")?.as_i64()? != 1 {
        return None;
    }
    if !matches!(
        items[0].pointer("/price/recurring/interval")?.as_str()?,
        "month" | "year"
    ) {
        return None;
    }
    let price = items[0].pointer("/price/id")?.as_str()?;
    let (priced_plan, seats) = state.prices.plan_for_price(price)?;
    if priced_plan != plan || metadata.get("seats")?.as_str()?.parse::<i64>().ok()? != seats {
        return None;
    }
    let seconds = value
        .get("current_period_end")
        .and_then(Value::as_i64)
        .or_else(|| items[0].get("current_period_end").and_then(Value::as_i64))?;
    let period_end = stripe_period_end_ms(seconds).filter(|v| *v > 0)?;
    let status = value.get("status")?.as_str()?;
    if !matches!(
        status,
        "active"
            | "past_due"
            | "canceled"
            | "unpaid"
            | "trialing"
            | "incomplete"
            | "incomplete_expired"
            | "paused"
    ) {
        return None;
    }
    Some(StripeSubscriptionInput {
        subscription_id: id.into(),
        customer_id: customer.into(),
        user_id: user_id.into(),
        plan: plan.into(),
        seats,
        current_period_end: period_end,
        status: status.into(),
        updated_at: (state.now)(),
    })
}

fn stripe_event_input(event_type: &str, object: &Value) -> Result<StripeEventInput, String> {
    match event_type {
        "checkout.session.completed" => {
            let subscription_id = object
                .get("subscription")
                .and_then(Value::as_str)
                .ok_or("missing subscription id")?;
            let customer_id = object
                .get("customer")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let metadata = object
                .get("metadata")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            let user_id = metadata
                .get("discord_user_id")
                .and_then(Value::as_str)
                .or_else(|| object.get("client_reference_id").and_then(Value::as_str))
                .unwrap_or_default();
            let plan = metadata
                .get("plan")
                .and_then(Value::as_str)
                .unwrap_or("plus");
            let seats = metadata
                .get("seats")
                .and_then(Value::as_str)
                .and_then(|v| v.parse().ok())
                .unwrap_or(1);
            if customer_id.is_empty() || user_id.is_empty() {
                return Err("Stripe checkout missing identity metadata".into());
            }
            Ok(StripeEventInput::Checkout {
                subscription_id: subscription_id.into(),
                customer_id: customer_id.into(),
                user_id: user_id.into(),
                plan: plan.into(),
                seats,
            })
        }
        "invoice.paid" => Ok(StripeEventInput::InvoicePaid {
            subscription_id: invoice_subscription_id(object)?.into(),
            // A missing/invalid paid-through date must never invent a new access period.
            period_end: Some(
                object
                    .pointer("/lines/data/0/period/end")
                    .and_then(Value::as_i64)
                    .filter(|seconds| *seconds > 0)
                    .and_then(stripe_period_end_ms)
                    .ok_or("invoice missing valid paid period")?,
            ),
        }),
        "customer.subscription.updated" | "customer.subscription.deleted" => {
            Ok(StripeEventInput::SubscriptionUpdated {
                subscription_id: object
                    .get("id")
                    .and_then(Value::as_str)
                    .ok_or("missing subscription id")?
                    .into(),
                period_end: object
                    .get("current_period_end")
                    .and_then(Value::as_i64)
                    .or_else(|| {
                        // Vozen subscriptions contain one recurring price. Since Basil,
                        // its current period lives on the subscription item instead.
                        object
                            .pointer("/items/data/0/current_period_end")
                            .and_then(Value::as_i64)
                    })
                    .and_then(stripe_period_end_ms),
                // Never assume `active`: a missing status keeps the stored one.
                status: object
                    .get("status")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
            })
        }
        "invoice.payment_failed" => Ok(StripeEventInput::InvoiceFailed {
            subscription_id: invoice_subscription_id(object)?.into(),
        }),
        _ => Ok(StripeEventInput::Ignored),
    }
}

/// Stripe Basil and later moved invoice.subscription under a discriminated parent.
/// Keep legacy webhooks compatible, but reject ambiguous identities rather than guessing.
fn invoice_subscription_id(object: &Value) -> Result<&str, String> {
    let legacy = object
        .get("subscription")
        .filter(|value| !value.is_null())
        .map(|value| {
            value
                .as_str()
                .filter(|id| !id.is_empty())
                .ok_or("invalid invoice subscription")
        })
        .transpose()?;
    let current = object
        .get("parent")
        .filter(|value| !value.is_null())
        .map(|parent| {
            if parent.get("type").and_then(Value::as_str) != Some("subscription_details") {
                return Err("invoice parent is not a subscription");
            }
            parent
                .pointer("/subscription_details/subscription")
                .and_then(Value::as_str)
                .filter(|id| !id.is_empty())
                .ok_or("invoice parent missing subscription")
        })
        .transpose()?;
    if matches!((legacy, current), (Some(a), Some(b)) if a != b) {
        return Err("invoice has conflicting subscriptions".into());
    }
    legacy
        .or(current)
        .ok_or_else(|| "invoice missing subscription".into())
}

fn bearer_token(headers: &HeaderMap) -> Option<&str> {
    let raw = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
    let token = raw.strip_prefix("Bearer ")?.trim();
    (!token.is_empty()).then_some(token)
}

async fn identity(
    state: &StripeState,
    headers: &HeaderMap,
) -> Result<DiscordIdentity, IdentityError> {
    let bearer = bearer_token(headers).ok_or(IdentityError::Invalid)?;
    state.verifier.resolve_identity(bearer).await
}

/// A failed login check is not a refused login: the site deletes the saved login on 401.
fn identity_refused(error: IdentityError, state: &StripeState) -> Response {
    match error {
        IdentityError::Invalid => cors(StatusCode::UNAUTHORIZED, "unauthorized", state),
        IdentityError::Unavailable => json_no_store_response(
            StatusCode::SERVICE_UNAVAILABLE,
            json!({"error":"authorization_unavailable"}),
            state,
        ),
    }
}

fn verify_signature(body: &[u8], header: &str, secret: &str, now: i64) -> bool {
    let mut timestamp = None;
    let mut signatures = Vec::new();
    for part in header.split(',') {
        let mut pieces = part.splitn(2, '=');
        match (pieces.next(), pieces.next()) {
            (Some("t"), Some(value)) => timestamp = value.parse::<i64>().ok(),
            (Some("v1"), Some(value)) => signatures.push(value),
            _ => {}
        }
    }
    let Some(timestamp) = timestamp else {
        return false;
    };
    if (now - timestamp).abs() > SIGNATURE_TOLERANCE_SECONDS {
        return false;
    }
    let Ok(mut mac) = HmacSha256::new_from_slice(secret.as_bytes()) else {
        return false;
    };
    mac.update(format!("{timestamp}.").as_bytes());
    mac.update(body);
    let expected = mac.finalize().into_bytes();
    signatures.iter().any(|value| {
        let Ok(found) = hex_bytes(value) else {
            return false;
        };
        found.as_slice().ct_eq(expected.as_slice()).into()
    })
}

fn hex_bytes(value: &str) -> Result<Vec<u8>, ()> {
    if value.len() != 64 {
        return Err(());
    }
    let mut out = Vec::with_capacity(32);
    let bytes = value.as_bytes();
    for i in (0..64).step_by(2) {
        let hi = (bytes[i] as char).to_digit(16).ok_or(())?;
        let lo = (bytes[i + 1] as char).to_digit(16).ok_or(())?;
        out.push(((hi << 4) | lo) as u8);
    }
    Ok(out)
}

#[derive(Debug, PartialEq, Eq)]
struct StripeErrorFields {
    kind: String,
    code: String,
    param: String,
}

/// Extract only safe diagnostic fields from a Stripe error. The provider's message is omitted:
/// it can contain request-specific values, while type/code/param are enough to debug the
/// integration in server logs without copying payment or identity data into the log stream.
fn stripe_error_fields(body: &str) -> StripeErrorFields {
    let error = serde_json::from_str::<Value>(body)
        .ok()
        .and_then(|value| value.get("error").cloned())
        .unwrap_or(Value::Null);
    let field = |name: &str| {
        error
            .get(name)
            .and_then(Value::as_str)
            .unwrap_or("unknown")
            .to_owned()
    };
    StripeErrorFields {
        kind: field("type"),
        code: field("code"),
        param: field("param"),
    }
}

fn json_response(status: StatusCode, value: Value, state: &StripeState) -> Response {
    let mut response = (status, axum::Json(value)).into_response();
    add_cors(response.headers_mut(), state);
    response
}

fn purchases_paused(state: &StripeState) -> Option<Response> {
    (!state.purchases_enabled).then(|| {
        json_no_store_response(
            StatusCode::SERVICE_UNAVAILABLE,
            json!({"error": "payments_disabled"}),
            state,
        )
    })
}

fn json_no_store_response(status: StatusCode, value: Value, state: &StripeState) -> Response {
    let mut response = json_response(status, value, state);
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}
fn cors(status: StatusCode, message: &str, state: &StripeState) -> Response {
    let mut response = (status, message.to_owned()).into_response();
    add_cors(response.headers_mut(), state);
    response
}
fn add_cors(headers: &mut HeaderMap, state: &StripeState) {
    headers.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, state.origin.clone());
    headers.insert(
        header::ACCESS_CONTROL_ALLOW_HEADERS,
        HeaderValue::from_static("authorization,content-type"),
    );
    headers.insert(
        header::ACCESS_CONTROL_ALLOW_METHODS,
        HeaderValue::from_static("POST,OPTIONS"),
    );
    headers.insert(header::VARY, HeaderValue::from_static("Origin"));
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: i64 = 1_800_000_000_000;

    struct AnyIdentity;
    #[async_trait::async_trait]
    impl DiscordIdentityVerifier for AnyIdentity {
        async fn resolve_identity(&self, bearer: &str) -> Result<DiscordIdentity, IdentityError> {
            Ok(DiscordIdentity {
                id: bearer.to_owned(),
                username: "fixture".into(),
                avatar: None,
                avatar_decoration_asset: None,
            })
        }
    }

    fn checkout_state(plan: Option<&str>) -> StripeState {
        let store = SqliteStore::open_in_memory().unwrap();
        if let Some(plan) = plan {
            store
                .upsert_stripe_subscription(&StripeSubscriptionInput {
                    subscription_id: "sub_owned".into(),
                    customer_id: "cus_owned".into(),
                    user_id: "owner".into(),
                    plan: plan.into(),
                    seats: 1,
                    current_period_end: NOW + 60_000,
                    status: "active".into(),
                    updated_at: NOW,
                })
                .unwrap();
        }
        let client = reqwest::Client::new();
        StripeState {
            origin: HeaderValue::from_static("https://bot.example.com"),
            purchases_enabled: true,
            start_consent_required: false,
            secret_key: Arc::from("sk_test_fixture"),
            publishable_key: Arc::from("pk_test_fixture"),
            webhook_secret: Arc::from("whsec_fixture_not_real"),
            prices: Arc::new(StripePriceIds {
                plus_monthly: "price_plus_month".into(),
                plus_yearly: "price_plus_year".into(),
                premium_monthly: "price_premium_month".into(),
                premium_yearly: "price_premium_year".into(),
                max_monthly: "price_max_month".into(),
                max_yearly: "price_max_year".into(),
                retired: RetiredPriceIds {
                    premium: vec!["price_premium_old".into()],
                    ..Default::default()
                },
            }),
            store: Arc::new(Mutex::new(store)),
            verifier: Arc::new(AnyIdentity),
            now: Arc::new(|| NOW),
            client: client.clone(),
            subscription_lookup: Arc::new(ProviderSubscriptionLookup {
                client,
                secret: "sk_test_fixture".into(),
            }),
            change_gate: Arc::new(tokio::sync::Mutex::new(())),
            limits: Arc::new(BillingLimits::new()),
            open_checkouts: Arc::new(OpenCheckouts::default()),
        }
    }

    #[test]
    fn plus_and_premium_can_be_bought_together_but_not_two_premium_sizes() {
        for (owned, wanted, allowed) in [
            ("plus", "plus", false),
            ("plus", "premium", true),
            ("plus", "max", true),
            ("premium", "plus", true),
            ("premium", "max", false),
            ("max", "plus", true),
            ("max", "premium", false),
        ] {
            let state = checkout_state(Some(owned));
            assert_eq!(
                checkout_customer(&state, "owner", wanted).ok(),
                allowed.then(|| Some("cus_owned".to_owned())),
                "{owned} then {wanted}"
            );
        }
    }

    #[test]
    fn checkout_attempts_are_capped_per_burst_and_per_day() {
        let limits = BillingLimits::new();
        let mut now = NOW;
        for burst in 0..3 {
            for _ in 0..CHECKOUT_SESSIONS_PER_BURST {
                assert!(!limits.checkout_limited("owner", now), "burst {burst}");
            }
            assert!(limits.checkout_limited("owner", now), "burst {burst}");
            now += CHECKOUT_BURST_WINDOW_MS + 1;
        }
        // 3 bursts x 6 counted attempts leave 2 of the daily budget of 20 for a fresh window.
        for _ in 0..2 {
            assert!(!limits.checkout_limited("owner", now));
        }
        assert!(limits.checkout_limited("owner", now), "daily cap");
        assert!(!limits.checkout_limited("other", now));
    }

    #[test]
    fn a_stripe_outage_is_not_a_refused_checkout() {
        for status in [429, 500, 502, 503] {
            assert_eq!(
                checkout_failure(StatusCode::from_u16(status).unwrap()),
                StripeCheckoutError::Unavailable,
                "{status}"
            );
        }
        for status in [400, 401, 402, 404, 409] {
            assert_eq!(
                checkout_failure(StatusCode::from_u16(status).unwrap()),
                StripeCheckoutError::Rejected,
                "{status}"
            );
        }
    }

    #[tokio::test]
    async fn billing_portal_reports_a_failed_read_instead_of_no_subscription() {
        let state = checkout_state(None);
        let mut headers = HeaderMap::new();
        headers.insert("authorization", HeaderValue::from_static("Bearer owner"));
        let answer = portal(State(state.clone()), Method::POST, headers.clone()).await;
        assert_eq!(answer.status(), StatusCode::NOT_FOUND);

        let store = state.store.clone();
        let poisoned = std::thread::spawn(move || {
            let _held = store.lock().unwrap();
            panic!("fixture: the store stops while it is in use");
        });
        assert!(poisoned.join().is_err());
        let answer = portal(State(state), Method::POST, headers).await;
        assert_eq!(answer.status(), StatusCode::SERVICE_UNAVAILABLE);
    }

    #[tokio::test]
    async fn a_spent_checkout_budget_answers_before_stripe_is_called() {
        let state = checkout_state(None);
        for _ in 0..CHECKOUT_SESSIONS_PER_BURST {
            assert!(!state.limits.checkout_limited("owner", NOW));
        }
        let mut headers = HeaderMap::new();
        headers.insert(
            header::AUTHORIZATION,
            HeaderValue::from_static("Bearer owner"),
        );
        let body = Bytes::from_static(br#"{"plan":"plus","interval":"monthly"}"#);
        let hosted = checkout(
            State(state.clone()),
            Method::POST,
            headers.clone(),
            body.clone(),
        )
        .await;
        assert_eq!(hosted.status(), StatusCode::TOO_MANY_REQUESTS);
        let embedded = checkout_elements(State(state), Method::POST, headers, body).await;
        assert_eq!(embedded.status(), StatusCode::TOO_MANY_REQUESTS);
    }

    #[test]
    fn retired_prices_are_recognised_but_never_sold() {
        let prices = checkout_state(None).prices;
        assert_eq!(
            prices.plan_for_price("price_premium_old"),
            Some(("premium", 2))
        );
        assert_eq!(prices.plan_for_price("price_never_configured"), None);
        for interval in ["monthly", "yearly"] {
            let (sold, _) = prices.get("premium", interval).unwrap();
            assert_ne!(sold, "price_premium_old");
        }
    }

    #[test]
    fn webhook_refusals_name_the_event_and_the_reason_but_not_the_user() {
        let invoice = json!({"id":"evt_1","type":"invoice.paid","data":{"object":{
            "subscription":"sub_1","customer_email":"person@example.com",
            "metadata":{"discord_user_id":"123456789"}}}});
        let refusal = WebhookRefusal::invalid("unknown price price_x");
        let line = refusal.log_line(&invoice);
        assert_eq!(
            line,
            "[stripe] webhook rejected event_id=evt_1 type=invoice.paid subscription=sub_1 reason=\"unknown price price_x\" status=400"
        );
        let deleted = json!({"id":"evt_2","type":"customer.subscription.deleted",
            "data":{"object":{"id":"sub_2"}}});
        let refusal = WebhookRefusal::store("database is locked");
        assert_eq!(
            refusal.log_line(&deleted),
            "[stripe] webhook rejected event_id=evt_2 type=customer.subscription.deleted subscription=sub_2 reason=\"database is locked\" status=500"
        );
        assert!(
            WebhookRefusal::invalid("missing event id")
                .log_line(&Value::Null)
                .contains("event_id=unknown type=unknown subscription=unknown")
        );
    }

    #[test]
    fn signature_accepts_valid_payload_and_rejects_stale() {
        let body = br#"{"id":"evt_test"}"#;
        let timestamp = 1_000;
        let mut mac = HmacSha256::new_from_slice(b"whsec_test").unwrap();
        mac.update(format!("{timestamp}.").as_bytes());
        mac.update(body);
        let digest = mac.finalize().into_bytes();
        let signature = digest
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>();
        assert!(verify_signature(
            body,
            &format!("t={timestamp},v1={signature}"),
            "whsec_test",
            timestamp
        ));
        assert!(!verify_signature(
            body,
            &format!("t={timestamp},v1={signature}"),
            "whsec_test",
            timestamp + 301
        ));
    }

    #[test]
    fn stripe_error_fields_omit_provider_message_and_unknown_shape_is_safe() {
        let fields = stripe_error_fields(
            r#"{"error":{"type":"invalid_request_error","code":"parameter_unknown","param":"ui_mode","message":"do not copy this into logs"}}"#,
        );
        assert_eq!(
            fields,
            StripeErrorFields {
                kind: "invalid_request_error".into(),
                code: "parameter_unknown".into(),
                param: "ui_mode".into(),
            }
        );
        assert_eq!(stripe_error_fields("not json").kind, "unknown");
    }

    #[test]
    fn hosted_checkout_returns_to_the_account_and_to_the_plans() {
        for origin in ["https://vozen.org", "https://vozen.org/"] {
            assert_eq!(
                hosted_return_urls(origin),
                (
                    "https://vozen.org/account/?checkout=return&session_id={CHECKOUT_SESSION_ID}"
                        .to_owned(),
                    "https://vozen.org/premium#plans".to_owned(),
                )
            );
        }
    }

    #[test]
    fn checkout_status_only_accepts_safe_stripe_session_ids() {
        assert!(valid_stripe_session_id("cs_test_123"));
        assert!(!valid_stripe_session_id("pi_test_123"));
        assert!(!valid_stripe_session_id("cs_test/../other"));
        assert!(!valid_stripe_session_id("cs_test space"));
    }
}
