//! Local-only provider adapters: no credentials, purchases or production subscriptions.
use async_trait::async_trait;
use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Request, StatusCode},
};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicI64, Ordering},
    },
};
use tokio::sync::Notify;
use tower::ServiceExt;
use vozen_api::{
    premium_api::{DiscordIdentity, DiscordIdentityVerifier, IdentityError},
    stripe_api::{
        StripeApiConfig, StripeCheckoutError, StripeLookupError, StripePriceIds,
        StripeSubscriptionLookup, stripe_router_with_subscription_lookup,
    },
};
use vozen_store::{SqliteStore, StripeSubscriptionInput};
const NOW: i64 = 1_800_000_000_000;
const END: i64 = NOW / 1000 + 30 * 86_400;
type Posts = Vec<(String, Vec<(String, String)>, String)>;
struct Identity;
#[async_trait]
impl DiscordIdentityVerifier for Identity {
    async fn resolve_identity(&self, token: &str) -> Result<DiscordIdentity, IdentityError> {
        if token == "outage" {
            return Err(IdentityError::Unavailable);
        }
        if !["owner", "other"].contains(&token) {
            return Err(IdentityError::Invalid);
        }
        Ok(DiscordIdentity {
            id: token.into(),
            username: "Fixture".into(),
            avatar: None,
            avatar_decoration_asset: None,
        })
    }
}
struct Provider {
    subscription: Mutex<Value>,
    /// Subscription ids that Stripe does not answer for, and why.
    lookup_errors: Mutex<HashMap<String, StripeLookupError>>,
    posts: Mutex<Posts>,
    amount: AtomicI64,
    fail_schedule: Mutex<bool>,
    /// How many times a schedule is created without its reply arriving.
    lost_creates: Mutex<usize>,
    failed_releases: Mutex<usize>,
    /// While set, a created schedule is announced by `created` and answered after `resume`.
    hold_create: AtomicBool,
    created: Notify,
    resume: Notify,
    /// Checkout Sessions in the order they were created; session N has the id `cs_test_N`.
    sessions: Mutex<Vec<Value>>,
    fail_expire: Mutex<bool>,
}
impl Provider {
    fn session(&self, id: &str) -> Option<usize> {
        let index = id.strip_prefix("cs_test_")?.parse::<usize>().ok()?;
        (index < self.sessions.lock().unwrap().len()).then_some(index)
    }
    fn session_states(&self) -> Vec<String> {
        self.sessions
            .lock()
            .unwrap()
            .iter()
            .map(|session| session["status"].as_str().unwrap().to_owned())
            .collect()
    }
}
fn take(left: &Mutex<usize>) -> bool {
    let mut left = left.lock().unwrap();
    let taken = *left > 0;
    *left = left.saturating_sub(1);
    taken
}
#[async_trait]
impl StripeSubscriptionLookup for Provider {
    async fn schedule(&self, _: &str) -> Result<Value, ()> {
        self.subscription
            .lock()
            .unwrap()
            .get("qa_schedule")
            .cloned()
            .ok_or(())
    }
    async fn price(&self, id: &str) -> Result<Value, ()> {
        Ok(
            json!({"id":id,"active":true,"livemode":false,"currency":"eur","unit_amount":1499,
        "recurring":{"interval":if id.ends_with("year"){"year"}else{"month"},"interval_count":1}}),
        )
    }
    async fn retrieve(&self, id: &str) -> Result<Value, StripeLookupError> {
        match self.lookup_errors.lock().unwrap().get(id) {
            Some(error) => Err(*error),
            None => Ok(self.subscription.lock().unwrap().clone()),
        }
    }
    async fn post(&self, route: &str, form: &[(String, String)], key: &str) -> Result<Value, ()> {
        self.posts
            .lock()
            .unwrap()
            .push((route.into(), form.to_vec(), key.into()));
        if route == "invoices/create_preview" {
            return Ok(
                json!({"livemode":false,"amount_due":self.amount.load(Ordering::SeqCst),"currency":"eur"}),
            );
        }
        if route == "subscriptions/sub_owned" {
            self.subscription.lock().unwrap()["pending_update"] = json!({"expires_at":END});
            return Ok(
                json!({"id":"sub_owned","livemode":false,"pending_update":{"expires_at":END},"latest_invoice":{"hosted_invoice_url":"https://invoice.stripe.com/i/test_fixture"}}),
            );
        }
        if route == "subscription_schedules" {
            // Stripe refuses a second schedule but answers a repeated key with the first one.
            let calls = self
                .posts
                .lock()
                .unwrap()
                .iter()
                .filter(|(sent, _, used)| sent == route && used == key)
                .count();
            {
                let mut sub = self.subscription.lock().unwrap();
                if !sub["schedule"].is_null() && calls == 1 {
                    return Err(());
                }
                sub["schedule"] = json!("sub_sched_owned");
            }
            if take(&self.lost_creates) {
                return Err(());
            }
            if self.hold_create.load(Ordering::SeqCst) {
                self.created.notify_one();
                self.resume.notified().await;
            }
            return Ok(
                json!({"id":"sub_sched_owned","livemode":false,"subscription":"sub_owned","current_phase":{"start_date":NOW/1000}}),
            );
        }
        if route == "subscription_schedules/sub_sched_owned" {
            if *self.fail_schedule.lock().unwrap() {
                return Err(());
            }
            return Ok(json!({"id":"sub_sched_owned","livemode":false}));
        }
        if route == "subscription_schedules/sub_sched_owned/release" {
            if take(&self.failed_releases) {
                return Err(());
            }
            self.subscription.lock().unwrap()["schedule"] = Value::Null;
            return Ok(json!({"id":"sub_sched_owned","livemode":false,"status":"released"}));
        }
        if route == "checkout/sessions" {
            let mut sessions = self.sessions.lock().unwrap();
            let id = format!("cs_test_{}", sessions.len());
            let session = json!({"id":id,"status":"open","subscription":null,
                "url":format!("https://checkout.stripe.com/c/pay/{id}"),
                "client_secret":format!("{id}_secret_fixture")});
            sessions.push(session.clone());
            return Ok(session);
        }
        if let Some(index) = route
            .strip_prefix("checkout/sessions/")
            .and_then(|rest| rest.strip_suffix("/expire"))
            .and_then(|id| self.session(id))
        {
            let session = &mut self.sessions.lock().unwrap()[index];
            if session["status"] != "open" || *self.fail_expire.lock().unwrap() {
                return Err(());
            }
            session["status"] = json!("expired");
            return Ok(session.clone());
        }
        Err(())
    }
    async fn checkout_session(&self, id: &str) -> Result<Value, StripeCheckoutError> {
        let index = self.session(id).ok_or(StripeCheckoutError::Rejected)?;
        Ok(self.sessions.lock().unwrap()[index].clone())
    }
}
fn fixture() -> (
    Router,
    Arc<Mutex<SqliteStore>>,
    Arc<Provider>,
    Arc<AtomicI64>,
) {
    fixture_with_purchases(true)
}

fn fixture_with_purchases(
    purchases_enabled: bool,
) -> (
    Router,
    Arc<Mutex<SqliteStore>>,
    Arc<Provider>,
    Arc<AtomicI64>,
) {
    fixture_with_consent(purchases_enabled, false)
}

fn fixture_with_consent(
    purchases_enabled: bool,
    start_consent_required: bool,
) -> (
    Router,
    Arc<Mutex<SqliteStore>>,
    Arc<Provider>,
    Arc<AtomicI64>,
) {
    let db = Arc::new(Mutex::new(SqliteStore::open_in_memory().unwrap()));
    db.lock()
        .unwrap()
        .upsert_stripe_subscription(&StripeSubscriptionInput {
            subscription_id: "sub_owned".into(),
            customer_id: "cus_owned".into(),
            user_id: "owner".into(),
            plan: "plus".into(),
            seats: 1,
            current_period_end: END * 1000,
            status: "active".into(),
            updated_at: NOW,
        })
        .unwrap();
    let provider = Arc::new(Provider {
        subscription: Mutex::new(
            json!({"id":"sub_owned","customer":"cus_owned","livemode":false,"status":"active","collection_method":"charge_automatically","metadata":{"discord_user_id":"owner","plan":"plus","seats":"1"},"items":{"data":[{"id":"si_owned","quantity":1,"current_period_start":NOW/1000,"current_period_end":END,"price":{"id":"price_plus_month","recurring":{"interval":"month"}}}]}}),
        ),
        lookup_errors: Mutex::new(HashMap::new()),
        posts: Mutex::new(Vec::new()),
        amount: AtomicI64::new(400),
        fail_schedule: Mutex::new(false),
        lost_creates: Mutex::new(0),
        failed_releases: Mutex::new(0),
        hold_create: AtomicBool::new(false),
        created: Notify::new(),
        resume: Notify::new(),
        sessions: Mutex::new(Vec::new()),
        fail_expire: Mutex::new(false),
    });
    let clock = Arc::new(AtomicI64::new(NOW));
    let now = clock.clone();
    let app = stripe_router_with_subscription_lookup(
        StripeApiConfig {
            origin: "https://bot.example.com".into(),
            purchases_enabled,
            start_consent_required,
            secret_key: "sk_test_fixture".into(),
            publishable_key: "pk_test_fixture".into(),
            webhook_secret: "whsec_fixture_not_real".into(),
            prices: StripePriceIds {
                plus_monthly: "price_plus_month".into(),
                plus_yearly: "price_plus_year".into(),
                premium_monthly: "price_premium_month".into(),
                premium_yearly: "price_premium_year".into(),
                max_monthly: "price_max_month".into(),
                max_yearly: "price_max_year".into(),
                retired: Default::default(),
            },
            store: db.clone(),
            identity_verifier: Arc::new(Identity),
            now: Arc::new(move || now.load(Ordering::SeqCst)),
        },
        provider.clone(),
    )
    .unwrap();
    (app, db, provider, clock)
}
async fn request(app: &Router, path: &str, user: &str, body: Value) -> (StatusCode, Value) {
    let response = app
        .clone()
        .oneshot(
            Request::post(path)
                .header("authorization", format!("Bearer {user}"))
                .body(Body::from(serde_json::to_vec(&body).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let data = serde_json::from_slice(&to_bytes(response.into_body(), 64_000).await.unwrap())
        .unwrap_or(Value::Null);
    (status, data)
}
async fn preview(app: &Router, plan: &str, interval: &str) -> Value {
    let (status, value) = request(
        app,
        "/api/billing/change/preview",
        "owner",
        json!({"subscription_id":"sub_owned","plan":plan,"interval":interval}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{value}");
    value
}
fn has(form: &[(String, String)], key: &str, value: &str) -> bool {
    form.iter().any(|(k, v)| k == key && v == value)
}

#[tokio::test]
async fn paused_purchases_block_before_identity_and_keep_read_only_billing() {
    let (app, db, provider, _) = fixture_with_purchases(false);
    for path in [
        "/api/billing/checkout",
        "/api/billing/checkout/elements",
        "/api/billing/change/preview",
        "/api/billing/change/confirm",
    ] {
        for user in ["owner", "other", "invalid"] {
            let (status, value) = request(&app, path, user, json!({})).await;
            assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{path}");
            assert_eq!(value["error"], "payments_disabled");
        }
        let response = app
            .clone()
            .oneshot(Request::post(path).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(response.headers()["cache-control"], "no-store");
        assert_eq!(
            response.headers()["access-control-allow-origin"],
            "https://bot.example.com"
        );
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("OPTIONS")
                    .uri(path)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
    }
    assert!(provider.posts.lock().unwrap().is_empty());
    assert!(!db.lock().unwrap().is_user_premium("owner", NOW).unwrap());
    let (status, _) = request(&app, "/api/billing/plans", "owner", json!({})).await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test]
async fn preview_is_read_only_and_confirm_uses_paid_pending_upgrade() {
    let (app, db, provider, _) = fixture();
    let quote = preview(&app, "max", "monthly").await;
    assert_eq!(quote["amountDue"], 400);
    assert_eq!(quote["deferred"], false);
    assert_eq!(provider.posts.lock().unwrap().len(), 1);
    assert!(!db.lock().unwrap().is_user_premium("owner", NOW).unwrap());
    let (status, result) = request(
        &app,
        "/api/billing/change/confirm",
        "owner",
        json!({"token":quote["token"]}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(result["status"], "payment_required");
    {
        let posts = provider.posts.lock().unwrap();
        let (_, form, key) = posts
            .iter()
            .find(|(route, _, _)| route == "subscriptions/sub_owned")
            .unwrap();
        assert!(has(form, "payment_behavior", "pending_if_incomplete"));
        assert!(has(form, "proration_behavior", "always_invoice"));
        assert!(has(form, "items[0][quantity]", "1"));
        assert!(key.starts_with("vozen-change-"));
    }
    assert!(
        db.lock()
            .unwrap()
            .premium_status("owner", NOW)
            .unwrap()
            .pass
            .is_none()
    );
    let (duplicate, _) = request(
        &app,
        "/api/billing/change/confirm",
        "owner",
        json!({"token":quote["token"]}),
    )
    .await;
    assert_eq!(duplicate, StatusCode::CONFLICT);
    assert_eq!(
        provider
            .posts
            .lock()
            .unwrap()
            .iter()
            .filter(|(r, _, _)| r == "subscriptions/sub_owned")
            .count(),
        1
    );
}

#[tokio::test]
async fn downgrade_schedules_cross_product_at_exact_paid_boundary_without_charging() {
    let (app, _, provider, _) = fixture();
    provider.subscription.lock().unwrap()["items"]["data"][0]["price"]["id"] =
        json!("price_max_month");
    let quote = preview(&app, "premium", "monthly").await;
    assert_eq!(quote["amountDue"], 0);
    assert_eq!(quote["effectiveAt"], END);
    assert!(provider.posts.lock().unwrap().is_empty());
    let (status, result) = request(
        &app,
        "/api/billing/change/confirm",
        "owner",
        json!({"token":quote["token"]}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(result["status"], "scheduled");
    let posts = provider.posts.lock().unwrap();
    assert_eq!(posts.len(), 2);
    let (_, form, _) = posts.last().unwrap();
    assert!(has(form, "phases[0][items][0][price]", "price_max_month"));
    assert!(has(form, "phases[0][end_date]", &END.to_string()));
    assert!(has(form, "phases[1][start_date]", &END.to_string()));
    assert!(has(
        form,
        "phases[1][items][0][price]",
        "price_premium_month"
    ));
    assert!(has(form, "proration_behavior", "none"));
}

#[tokio::test]
async fn confirmation_rejects_tampering_other_user_expiry_changed_amount_and_stale_subscription() {
    for case in [
        "tampered",
        "other_user",
        "expired",
        "amount_changed",
        "stale",
    ] {
        let (app, _, provider, clock) = fixture();
        let quote = preview(&app, "max", "monthly").await;
        let mut token = quote["token"].as_str().unwrap().to_string();
        let mut user = "owner";
        match case {
            "tampered" => token.push('x'),
            "other_user" => user = "other",
            "expired" => clock.store(NOW + 301_000, Ordering::SeqCst),
            "amount_changed" => provider.amount.store(499, Ordering::SeqCst),
            "stale" => {
                provider.subscription.lock().unwrap()["items"]["data"][0]["price"]["id"] =
                    json!("price_premium_month")
            }
            _ => unreachable!(),
        }
        let (status, _) = request(
            &app,
            "/api/billing/change/confirm",
            user,
            json!({"token":token}),
        )
        .await;
        assert!(!status.is_success(), "{case}");
        assert!(
            provider
                .posts
                .lock()
                .unwrap()
                .iter()
                .all(|(route, _, _)| route == "invoices/create_preview")
        );
    }
}

#[tokio::test]
async fn foreign_subscription_and_complex_or_wrong_mode_records_are_not_modified() {
    for (pointer, value) in [
        ("/customer", json!("cus_other")),
        ("/livemode", json!(true)),
        ("/metadata/discord_user_id", json!("other")),
        ("/items/data/0/quantity", json!(2)),
        ("/status", json!("past_due")),
    ] {
        let (app, _, provider, _) = fixture();
        *provider
            .subscription
            .lock()
            .unwrap()
            .pointer_mut(pointer)
            .unwrap() = value;
        let (status, _) = request(
            &app,
            "/api/billing/change/preview",
            "owner",
            json!({"subscription_id":"sub_owned","plan":"max","interval":"monthly"}),
        )
        .await;
        assert!(!status.is_success(), "{pointer}");
        assert!(provider.posts.lock().unwrap().is_empty());
    }
    let (app, _, provider, _) = fixture();
    let (status, _) = request(
        &app,
        "/api/billing/change/preview",
        "other",
        json!({"subscription_id":"sub_owned","plan":"max","interval":"monthly"}),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert!(provider.posts.lock().unwrap().is_empty());
}

#[tokio::test]
async fn schedule_configuration_failure_releases_only_its_new_schedule() {
    let (app, _, provider, _) = fixture();
    provider.subscription.lock().unwrap()["items"]["data"][0]["price"]["id"] =
        json!("price_max_month");
    *provider.fail_schedule.lock().unwrap() = true;
    let quote = preview(&app, "premium", "monthly").await;
    let (status, result) = request(
        &app,
        "/api/billing/change/confirm",
        "owner",
        json!({"token":quote["token"]}),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_GATEWAY);
    assert_eq!(result["error"], "schedule_unavailable");
    let posts = provider.posts.lock().unwrap();
    assert_eq!(
        posts.last().unwrap().0,
        "subscription_schedules/sub_sched_owned/release"
    );
    assert!(
        !posts
            .iter()
            .any(|(r, _, _)| r.starts_with("subscriptions/"))
    );
}

/// A quote for a downgrade from the 5-server plan, which starts at the end of the paid period.
async fn downgrade_quote(app: &Router, provider: &Provider) -> Value {
    provider.subscription.lock().unwrap()["items"]["data"][0]["price"]["id"] =
        json!("price_max_month");
    preview(app, "premium", "monthly").await
}

#[tokio::test]
async fn downgrade_finishes_when_the_request_is_dropped() {
    let (app, _, provider, _) = fixture();
    let quote = downgrade_quote(&app, &provider).await;
    provider.hold_create.store(true, Ordering::SeqCst);
    let body = json!({"token":quote["token"]});
    tokio::select! {
        _ = request(&app, "/api/billing/change/confirm", "owner", body) => {
            panic!("the reply is still held back");
        }
        () = provider.created.notified() => {}
    }
    // The request is gone. Stripe now answers the first of the two calls.
    provider.resume.notify_one();
    let configured = || {
        provider
            .posts
            .lock()
            .unwrap()
            .iter()
            .any(|(route, form, _)| {
                route == "subscription_schedules/sub_sched_owned"
                    && has(form, "metadata[vozen_plan_change]", "v1")
            })
    };
    for _ in 0..100 {
        if configured() {
            break;
        }
        tokio::task::yield_now().await;
    }
    assert!(configured());
    let posts = provider.posts.lock().unwrap();
    assert!(
        !posts
            .iter()
            .any(|(route, _, _)| route.ends_with("/release"))
    );
}

#[tokio::test]
async fn lost_create_reply_does_not_leave_an_orphan_schedule() {
    let (app, _, provider, _) = fixture();
    let quote = downgrade_quote(&app, &provider).await;
    *provider.lost_creates.lock().unwrap() = 1;
    let (status, result) = request(
        &app,
        "/api/billing/change/confirm",
        "owner",
        json!({"token":quote["token"]}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{result}");
    assert_eq!(result["status"], "scheduled");
    let posts = provider.posts.lock().unwrap();
    let routes = posts
        .iter()
        .map(|(route, _, _)| route.as_str())
        .collect::<Vec<_>>();
    assert_eq!(
        routes,
        [
            "subscription_schedules",
            "subscription_schedules",
            "subscription_schedules/sub_sched_owned"
        ]
    );
    assert_eq!(posts[0].2, posts[1].2, "the retry keeps the key");
}

#[tokio::test]
async fn a_schedule_release_that_fails_is_tried_once_more() {
    for (failures, error, left) in [
        (1, "schedule_unavailable", Value::Null),
        (2, "schedule_needs_review", json!("sub_sched_owned")),
    ] {
        let (app, _, provider, _) = fixture();
        let quote = downgrade_quote(&app, &provider).await;
        *provider.fail_schedule.lock().unwrap() = true;
        *provider.failed_releases.lock().unwrap() = failures;
        let (status, result) = request(
            &app,
            "/api/billing/change/confirm",
            "owner",
            json!({"token":quote["token"]}),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_GATEWAY);
        assert_eq!(result["error"], error);
        assert_eq!(provider.subscription.lock().unwrap()["schedule"], left);
        let posts = provider.posts.lock().unwrap();
        let releases = posts
            .iter()
            .filter(|(route, _, _)| route.ends_with("/release"))
            .map(|(_, _, key)| key)
            .collect::<Vec<_>>();
        assert_eq!(releases.len(), 2);
        assert_eq!(releases[0], releases[1], "the retry keeps the key");
    }
}

#[tokio::test]
async fn completed_owned_schedule_does_not_lock_customer_out_of_a_paid_upgrade() {
    let (app, _, provider, _) = fixture();
    {
        let mut sub = provider.subscription.lock().unwrap();
        sub["items"]["data"][0]["price"]["id"] = json!("price_premium_month");
        sub["schedule"] = json!("sub_sched_owned");
        sub["qa_schedule"] = json!({"id":"sub_sched_owned","subscription":"sub_owned","livemode":false,
            "current_phase":{"start_date":NOW/1000},"metadata":{"vozen_plan_change":"v1","discord_user_id":"owner","target_price":"price_premium_month","effective_at":(NOW/1000).to_string()}});
    }
    let quote = preview(&app, "max", "monthly").await;
    let (status, _) = request(
        &app,
        "/api/billing/change/confirm",
        "owner",
        json!({"token":quote["token"]}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let posts = provider.posts.lock().unwrap();
    let release = posts
        .iter()
        .position(|(r, _, _)| r == "subscription_schedules/sub_sched_owned/release")
        .unwrap();
    let upgrade = posts
        .iter()
        .position(|(r, _, _)| r == "subscriptions/sub_owned")
        .unwrap();
    assert!(release < upgrade);
}

#[tokio::test]
async fn a_schedule_owned_by_another_integration_is_not_released_or_replaced() {
    let (app, _, provider, _) = fixture();
    {
        let mut sub = provider.subscription.lock().unwrap();
        sub["schedule"] = json!("sub_sched_owned");
        sub["qa_schedule"] = json!({"id":"sub_sched_owned","subscription":"sub_owned","livemode":false,"metadata":{}});
    }
    let (status, _) = request(
        &app,
        "/api/billing/change/preview",
        "owner",
        json!({"subscription_id":"sub_owned","plan":"max","interval":"monthly"}),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert!(provider.posts.lock().unwrap().is_empty());
}

fn pending_owned_schedule(provider: &Provider) {
    let mut sub = provider.subscription.lock().unwrap();
    sub["schedule"] = json!("sub_sched_owned");
    sub["qa_schedule"] = json!({"id":"sub_sched_owned","subscription":"sub_owned","customer":"cus_owned","livemode":false,"status":"active",
        "current_phase":{"start_date":NOW/1000,"end_date":END},
        "metadata":{"vozen_plan_change":"v1","discord_user_id":"owner","target_price":"price_premium_month","effective_at":END.to_string()},
        "phases":[{"start_date":NOW/1000,"end_date":END,"items":[{"price":"price_plus_month","quantity":1}]},
        {"start_date":END,"items":[{"price":"price_premium_month","quantity":1}]}]});
}

#[tokio::test]
async fn pending_owned_change_can_be_removed_without_canceling_or_changing_paid_rights() {
    let (app, db, provider, _) = fixture();
    pending_owned_schedule(&provider);
    let before = db.lock().unwrap().stripe_subscription("sub_owned").unwrap();
    let (status, listed) = request(&app, "/api/billing/plans", "owner", json!({})).await;
    assert_eq!(status, StatusCode::OK);
    let sub = &listed["subscriptions"][0];
    assert_eq!(sub["changeable"], false);
    let token = sub["cancelToken"]
        .as_str()
        .expect("owned pending-change token");
    assert!(provider.posts.lock().unwrap().is_empty());
    let (status, result) = request(
        &app,
        "/api/billing/change/cancel",
        "owner",
        json!({"token":token}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(result["status"], "schedule_canceled");
    assert_eq!(
        db.lock().unwrap().stripe_subscription("sub_owned").unwrap(),
        before
    );
    assert_eq!(
        provider.subscription.lock().unwrap()["items"]["data"][0]["price"]["id"],
        "price_plus_month"
    );
    assert_eq!(provider.posts.lock().unwrap().len(), 1);
    assert_eq!(
        provider.posts.lock().unwrap()[0].0,
        "subscription_schedules/sub_sched_owned/release"
    );
    let (status, _) = request(
        &app,
        "/api/billing/change/cancel",
        "owner",
        json!({"token":token}),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(provider.posts.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn removing_a_pending_change_rechecks_identity_time_schedule_and_mode() {
    for case in [
        "tampered",
        "other_user",
        "expired",
        "changed_schedule",
        "wrong_mode",
        "foreign_metadata",
        "boundary",
    ] {
        let (app, _, provider, clock) = fixture();
        pending_owned_schedule(&provider);
        let (_, listed) = request(&app, "/api/billing/plans", "owner", json!({})).await;
        let mut token = listed["subscriptions"][0]["cancelToken"]
            .as_str()
            .expect("cancel token")
            .to_string();
        let mut user = "owner";
        match case {
            "tampered" => token.push('x'),
            "other_user" => user = "other",
            "expired" => clock.store(NOW + 301_000, Ordering::SeqCst),
            "changed_schedule" => {
                provider.subscription.lock().unwrap()["schedule"] = json!("sub_sched_other")
            }
            "wrong_mode" => {
                provider.subscription.lock().unwrap()["qa_schedule"]["livemode"] = json!(true)
            }
            "foreign_metadata" => {
                provider.subscription.lock().unwrap()["qa_schedule"]["metadata"]["discord_user_id"] =
                    json!("other")
            }
            "boundary" => clock.store(END * 1000, Ordering::SeqCst),
            _ => unreachable!(),
        }
        let (status, _) = request(
            &app,
            "/api/billing/change/cancel",
            user,
            json!({"token":token}),
        )
        .await;
        assert!(!status.is_success(), "{case}");
        assert!(provider.posts.lock().unwrap().is_empty(), "{case}");
    }
}

#[tokio::test]
async fn plans_reports_an_outage_instead_of_an_empty_list() {
    let plans = "/api/billing/plans";
    let (app, db, provider, _) = fixture();
    let fail = |id: &str, error| {
        provider
            .lookup_errors
            .lock()
            .unwrap()
            .insert(id.into(), error)
    };
    fail("sub_owned", StripeLookupError::Unavailable);
    let (status, value) = request(&app, plans, "owner", json!({})).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(value, json!({"error":"billing_unavailable"}));
    // An account without subscriptions has nothing to look up.
    let (status, value) = request(&app, plans, "other", json!({})).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(value["subscriptions"], json!([]));
    // An id that Stripe does not have is no outage.
    fail("sub_owned", StripeLookupError::NotFound);
    let (status, value) = request(&app, plans, "owner", json!({})).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(value["subscriptions"], json!([]));

    provider.lookup_errors.lock().unwrap().clear();
    db.lock()
        .unwrap()
        .upsert_stripe_subscription(&StripeSubscriptionInput {
            subscription_id: "sub_silent".into(),
            customer_id: "cus_owned".into(),
            user_id: "owner".into(),
            plan: "premium".into(),
            seats: 2,
            current_period_end: END * 1000,
            status: "active".into(),
            updated_at: NOW,
        })
        .unwrap();
    fail("sub_silent", StripeLookupError::Unavailable);
    let (status, value) = request(&app, plans, "owner", json!({})).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(value["subscriptions"].as_array().unwrap().len(), 1);
    assert_eq!(value["subscriptions"][0]["id"], "sub_owned");
}

#[tokio::test]
async fn plans_says_why_a_subscription_cannot_be_changed() {
    for (changes, reason) in [
        (json!({}), Value::Null),
        (json!({"discounts":[]}), Value::Null),
        (json!({"discounts":["di_fixture"]}), json!("discount")),
        (json!({"cancel_at_period_end":true}), json!("cancelling")),
        (json!({"cancel_at":END}), json!("cancelling")),
        (
            json!({"cancel_at_period_end":true,"discounts":["di_fixture"]}),
            json!("cancelling"),
        ),
        (json!({"status":"past_due"}), json!("other")),
        (json!({"schedule":"sub_sched_other"}), json!("other")),
    ] {
        let (app, _, provider, _) = fixture();
        {
            let mut sub = provider.subscription.lock().unwrap();
            sub["qa_schedule"] = json!({"id":"sub_sched_other","metadata":{}});
            for (key, value) in changes.as_object().unwrap() {
                sub[key.as_str()] = value.clone();
            }
        }
        let (status, value) = request(&app, "/api/billing/plans", "owner", json!({})).await;
        assert_eq!(status, StatusCode::OK, "{changes}");
        let listed = &value["subscriptions"][0];
        assert_eq!(listed["plan"], "plus", "{changes}");
        assert_eq!(listed["interval"], "monthly", "{changes}");
        assert_eq!(listed["changeable"], reason.is_null(), "{changes}");
        assert_eq!(listed["reason"], reason, "{changes}");
        // The reason only explains the refusal; it does not relax it.
        let (status, value) = request(
            &app,
            "/api/billing/change/preview",
            "owner",
            json!({"subscription_id":"sub_owned","plan":"max","interval":"monthly"}),
        )
        .await;
        if reason.is_null() {
            assert_eq!(status, StatusCode::OK, "{changes}");
        } else {
            assert_eq!(status, StatusCode::CONFLICT, "{changes}");
            assert_eq!(value["error"], "subscription_not_changeable", "{changes}");
        }
    }
}

#[tokio::test]
async fn plans_leaves_out_subscriptions_that_have_ended() {
    let (app, _, provider, _) = fixture();
    for ended in ["canceled", "incomplete_expired"] {
        provider.subscription.lock().unwrap()["status"] = json!(ended);
        let (status, value) = request(&app, "/api/billing/plans", "owner", json!({})).await;
        assert_eq!(status, StatusCode::OK, "{ended}");
        assert_eq!(value["subscriptions"], json!([]), "{ended}");
    }
}

#[tokio::test]
async fn plans_answers_503_when_the_store_is_unavailable() {
    let (app, db, _, _) = fixture();
    let poisoned = std::thread::spawn(move || {
        let _held = db.lock().unwrap();
        panic!("fixture: the store lock is lost");
    })
    .join();
    assert!(poisoned.is_err());
    let (status, value) = request(&app, "/api/billing/plans", "owner", json!({})).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(value["error"], "billing_unavailable");
}

async fn status_from(app: &Router, path: &str, ip: &str) -> (StatusCode, Value, bool) {
    let response = app
        .clone()
        .oneshot(
            Request::post(path)
                .header("x-forwarded-for", ip)
                .header("authorization", "Bearer invalid")
                .body(Body::from("{}"))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let cors = response
        .headers()
        .contains_key("access-control-allow-origin");
    let data = serde_json::from_slice(&to_bytes(response.into_body(), 64_000).await.unwrap())
        .unwrap_or(Value::Null);
    (status, data, cors)
}

#[tokio::test]
async fn billing_routes_are_rate_limited_per_ip_but_the_stripe_webhook_is_not() {
    let (app, _, _, clock) = fixture();
    for _ in 0..30 {
        let (status, _, _) = status_from(&app, "/api/billing/plans", "198.51.100.7").await;
        assert_ne!(status, StatusCode::TOO_MANY_REQUESTS);
    }
    for path in [
        "/api/billing/plans",
        "/api/billing/checkout",
        "/api/billing/checkout/status",
        "/api/billing/change/preview",
        "/api/billing/portal",
    ] {
        let (status, value, cors) = status_from(&app, path, "198.51.100.7").await;
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{path}");
        assert_eq!(value["error"], "rate_limited");
        assert!(cors, "the browser must be able to read the 429");
    }
    let (status, _, _) = status_from(&app, "/api/billing/plans", "198.51.100.8").await;
    assert_ne!(
        status,
        StatusCode::TOO_MANY_REQUESTS,
        "other clients keep access"
    );
    let (status, _, _) = status_from(&app, "/webhook/stripe", "198.51.100.7").await;
    assert_ne!(
        status,
        StatusCode::TOO_MANY_REQUESTS,
        "Stripe webhooks are never limited"
    );
    clock.fetch_add(10_000, Ordering::SeqCst);
    let (status, _, _) = status_from(&app, "/api/billing/plans", "198.51.100.7").await;
    assert_ne!(status, StatusCode::TOO_MANY_REQUESTS, "the window resets");
}

#[tokio::test]
async fn billing_answers_503_when_identity_is_unavailable() {
    let (app, _, provider, _) = fixture();
    for path in [
        "/api/billing/checkout",
        "/api/billing/checkout/elements",
        "/api/billing/checkout/status",
        "/api/billing/portal",
        "/api/billing/plans",
        "/api/billing/change/preview",
        "/api/billing/change/confirm",
        "/api/billing/change/cancel",
    ] {
        let (status, value) = request(&app, path, "outage", json!({})).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{path}");
        assert_eq!(value["error"], "authorization_unavailable", "{path}");
        let (status, _) = request(&app, path, "expired", json!({})).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{path}");
    }
    assert!(provider.posts.lock().unwrap().is_empty());
}

const CHECKOUT_ROUTES: [&str; 2] = ["/api/billing/checkout", "/api/billing/checkout/elements"];

#[tokio::test]
async fn checkout_refuses_a_second_premium_family_subscription() {
    for (owned, wanted) in [("premium", "max"), ("max", "premium")] {
        let (app, db, provider, _) = fixture();
        db.lock()
            .unwrap()
            .upsert_stripe_subscription(&StripeSubscriptionInput {
                subscription_id: "sub_owned".into(),
                customer_id: "cus_owned".into(),
                user_id: "owner".into(),
                plan: owned.into(),
                seats: if owned == "max" { 5 } else { 2 },
                current_period_end: END * 1000,
                status: "active".into(),
                updated_at: NOW,
            })
            .unwrap();
        for path in CHECKOUT_ROUTES {
            for interval in ["monthly", "yearly"] {
                let body = json!({"plan":wanted,"interval":interval});
                let (status, value) = request(&app, path, "owner", body).await;
                assert_eq!(status, StatusCode::CONFLICT, "{owned} then {wanted} {path}");
                assert_eq!(value["error"], "subscription_exists");
            }
        }
        assert!(provider.posts.lock().unwrap().is_empty());
    }
}

#[tokio::test]
async fn refused_checkouts_do_not_use_up_the_attempts() {
    let (app, _, provider, _) = fixture();
    // `owner` already pays for Plus. More refusals than one burst allows must keep the same answer.
    for attempt in 0..6 {
        for path in CHECKOUT_ROUTES {
            let body = json!({"plan":"plus","interval":"monthly"});
            let (status, value) = request(&app, path, "owner", body).await;
            assert_eq!(
                status,
                StatusCode::CONFLICT,
                "attempt {attempt} {path}: {value}"
            );
        }
    }
    assert!(provider.posts.lock().unwrap().is_empty());
}

/// `other` has no subscription, so it can buy anything.
async fn buy(app: &Router, path: &str, plan: &str, interval: &str) -> (StatusCode, Value) {
    let body = json!({"plan":plan,"interval":interval});
    request(app, path, "other", body).await
}

#[tokio::test]
async fn opening_a_second_checkout_expires_the_first() {
    for first in CHECKOUT_ROUTES {
        for second in CHECKOUT_ROUTES {
            let (app, _, provider, _) = fixture();
            let (status, _) = buy(&app, first, "premium", "monthly").await;
            assert_eq!(status, StatusCode::OK, "{first}");
            let (status, value) = buy(&app, second, "max", "yearly").await;
            assert_eq!(status, StatusCode::OK, "{first} then {second}: {value}");
            assert_eq!(provider.session_states(), ["expired", "open"]);
            // Plus can be bought next to Premium, so its checkout leaves the other one open.
            let (status, _) = buy(&app, second, "plus", "monthly").await;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(provider.session_states(), ["expired", "open", "open"]);
        }
    }
}

#[tokio::test]
async fn a_checkout_of_another_user_or_one_that_ran_out_is_left_alone() {
    let (app, _, provider, _) = fixture();
    let [hosted, _] = CHECKOUT_ROUTES;
    let body = json!({"plan":"premium","interval":"monthly"});
    let (status, _) = request(&app, hosted, "owner", body).await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = buy(&app, hosted, "premium", "monthly").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(provider.session_states(), ["open", "open"]);
    provider.sessions.lock().unwrap()[1]["status"] = json!("expired");
    let (status, _) = buy(&app, hosted, "premium", "monthly").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(provider.session_states(), ["open", "expired", "open"]);
    assert!(
        !provider
            .posts
            .lock()
            .unwrap()
            .iter()
            .any(|(route, _, _)| route.ends_with("/expire"))
    );
}

#[tokio::test]
async fn a_paid_checkout_blocks_a_new_one_before_its_webhook_arrives() {
    let (app, db, provider, _) = fixture();
    let (status, _) = buy(&app, CHECKOUT_ROUTES[1], "premium", "monthly").await;
    assert_eq!(status, StatusCode::OK);
    {
        let mut sessions = provider.sessions.lock().unwrap();
        sessions[0]["status"] = json!("complete");
        sessions[0]["subscription"] = json!("sub_new");
    }
    // More refusals than one burst allows must keep the same answer.
    for attempt in 0..6 {
        for path in CHECKOUT_ROUTES {
            let (status, value) = buy(&app, path, "max", "monthly").await;
            assert_eq!(status, StatusCode::CONFLICT, "attempt {attempt} {path}");
            assert_eq!(value["error"], "subscription_exists");
        }
    }
    let saved = |status: &str| StripeSubscriptionInput {
        subscription_id: "sub_new".into(),
        customer_id: "cus_new".into(),
        user_id: "other".into(),
        plan: "premium".into(),
        seats: 2,
        current_period_end: 0,
        status: status.into(),
        updated_at: NOW,
    };
    db.lock()
        .unwrap()
        .upsert_stripe_subscription(&saved("active"))
        .unwrap();
    let (status, _) = buy(&app, CHECKOUT_ROUTES[0], "max", "monthly").await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(provider.session_states(), ["complete"]);
    // Once that subscription has ended, the same user can buy again.
    db.lock()
        .unwrap()
        .upsert_stripe_subscription(&saved("canceled"))
        .unwrap();
    let (status, _) = buy(&app, CHECKOUT_ROUTES[0], "max", "monthly").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(provider.session_states(), ["complete", "open"]);
}

#[tokio::test]
async fn no_new_checkout_while_the_earlier_one_cannot_be_closed() {
    let (app, _, provider, _) = fixture();
    let (status, _) = buy(&app, CHECKOUT_ROUTES[0], "plus", "monthly").await;
    assert_eq!(status, StatusCode::OK);
    *provider.fail_expire.lock().unwrap() = true;
    for path in CHECKOUT_ROUTES {
        let (status, value) = buy(&app, path, "plus", "yearly").await;
        assert_eq!(status, StatusCode::BAD_GATEWAY, "{path}");
        assert_eq!(value["error"], "stripe_unavailable");
    }
    assert_eq!(provider.session_states(), ["open"]);
}

#[tokio::test]
async fn checkout_fails_closed_when_the_store_is_unavailable() {
    let (app, db, provider, _) = fixture();
    let poisoned = std::thread::spawn(move || {
        let _held = db.lock().unwrap();
        panic!("fixture: the store lock is lost");
    })
    .join();
    assert!(poisoned.is_err());
    for path in CHECKOUT_ROUTES {
        let (status, value) = buy(&app, path, "premium", "monthly").await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{path}");
        assert_eq!(value["error"], "billing_unavailable");
    }
    assert!(provider.posts.lock().unwrap().is_empty());
}

#[tokio::test]
async fn only_the_hosted_checkout_sends_return_addresses() {
    let (app, _, provider, _) = fixture();
    for path in CHECKOUT_ROUTES {
        let (status, _) = buy(&app, path, "plus", "monthly").await;
        assert_eq!(status, StatusCode::OK, "{path}");
    }
    let posts = provider.posts.lock().unwrap();
    let forms = posts
        .iter()
        .filter(|(route, _, _)| route == "checkout/sessions")
        .map(|(_, form, _)| form)
        .collect::<Vec<_>>();
    assert!(has(
        forms[0],
        "success_url",
        "https://bot.example.com/account/?checkout=return&session_id={CHECKOUT_SESSION_ID}"
    ));
    assert!(has(
        forms[0],
        "cancel_url",
        "https://bot.example.com/premium#plans"
    ));
    assert!(!forms[1].iter().any(|(key, _)| key.ends_with("_url")));
}

#[tokio::test]
async fn the_payment_form_uses_the_site_language_when_stripe_has_it() {
    for (sent, expected) in [
        (json!("en"), Some("en")),
        (json!("pt"), Some("pt")),
        (json!("fr"), Some("fr")),
        (json!("es"), Some("es")),
        (json!("de"), Some("de")),
        (json!("tr"), Some("tr")),
        (json!("ar"), None),
        (json!("zh"), Some("zh-TW")),
        (json!("ru"), Some("ru")),
        (json!("ko"), Some("ko")),
        (json!("xx"), None),
        (json!("fr&mode=payment"), None),
        (Value::Null, None),
    ] {
        let (app, _, provider, _) = fixture();
        for path in CHECKOUT_ROUTES {
            let body = json!({"plan":"plus","interval":"monthly","locale":sent});
            let (status, value) = request(&app, path, "other", body).await;
            assert_eq!(status, StatusCode::OK, "{path} {sent}: {value}");
        }
        let posts = provider.posts.lock().unwrap();
        let forms = posts
            .iter()
            .filter(|(route, _, _)| route == "checkout/sessions")
            .map(|(_, form, _)| form);
        for form in forms {
            let locale = form
                .iter()
                .find(|(key, _)| key == "locale")
                .map(|(_, value)| value.as_str());
            assert_eq!(locale, expected, "{sent}");
        }
    }
}

const START_CONSENT_KEYS: [&str; 6] = [
    "metadata[start_consent]",
    "metadata[start_consent_version]",
    "metadata[start_consent_at]",
    "subscription_data[metadata][start_consent]",
    "subscription_data[metadata][start_consent_version]",
    "subscription_data[metadata][start_consent_at]",
];

/// The body of a refusal is plain text, which `request` does not return.
async fn buy_with_consent(
    app: &Router,
    path: &str,
    consent: Option<Value>,
) -> (StatusCode, String) {
    let mut body = json!({"plan":"plus","interval":"monthly"});
    if let Some(consent) = consent {
        body["start_consent"] = consent;
    }
    let response = app
        .clone()
        .oneshot(
            Request::post(path)
                .header("authorization", "Bearer other")
                .body(Body::from(serde_json::to_vec(&body).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let text = to_bytes(response.into_body(), 64_000).await.unwrap();
    (status, String::from_utf8(text.to_vec()).unwrap())
}

#[tokio::test]
async fn a_checkout_without_the_start_consent_goes_on_while_it_is_not_required() {
    for path in CHECKOUT_ROUTES {
        let (app, _, provider, _) = fixture();
        let (status, text) = buy_with_consent(&app, path, None).await;
        assert_eq!(status, StatusCode::OK, "{path}: {text}");
        let posts = provider.posts.lock().unwrap();
        assert_eq!(posts.len(), 1, "{path}");
        let (_, form, _) = &posts[0];
        assert!(
            !form.iter().any(|(key, _)| key.contains("start_consent")),
            "{path}"
        );
    }
}

#[tokio::test]
async fn a_checkout_without_the_start_consent_is_refused_once_it_is_required() {
    for path in CHECKOUT_ROUTES {
        let (app, _, provider, _) = fixture_with_consent(true, true);
        let (status, text) = buy_with_consent(&app, path, None).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{path}");
        assert_eq!(text, "start consent required", "{path}");
        assert!(provider.posts.lock().unwrap().is_empty(), "{path}");
    }
}

#[tokio::test]
async fn a_start_consent_that_was_not_given_is_refused_even_when_not_required() {
    for required in [false, true] {
        for path in CHECKOUT_ROUTES {
            let (app, _, provider, _) = fixture_with_consent(true, required);
            for consent in [
                json!({"accepted":false,"version":"2026-12-23"}),
                json!({"accepted":"true","version":"2026-12-23"}),
                json!({"version":"2026-12-23"}),
                json!({}),
                json!(true),
                json!(null),
            ] {
                let (status, text) = buy_with_consent(&app, path, Some(consent.clone())).await;
                assert_eq!(status, StatusCode::BAD_REQUEST, "{path} {consent}");
                assert_eq!(text, "start consent required", "{path} {consent}");
            }
            assert!(provider.posts.lock().unwrap().is_empty(), "{path}");
        }
    }
}

#[tokio::test]
async fn a_start_consent_for_another_wording_is_refused_and_leaves_the_open_checkout_alone() {
    for path in CHECKOUT_ROUTES {
        let (app, _, provider, _) = fixture();
        let (status, _) = buy_with_consent(&app, path, None).await;
        assert_eq!(status, StatusCode::OK, "{path}");
        for consent in [
            json!({"accepted":true,"version":"2026-12-22"}),
            json!({"accepted":true,"version":""}),
            json!({"accepted":true}),
        ] {
            let (status, text) = buy_with_consent(&app, path, Some(consent.clone())).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{path} {consent}");
            assert_eq!(text, "start consent required", "{path} {consent}");
        }
        assert_eq!(provider.session_states(), ["open"], "{path}");
        assert_eq!(provider.posts.lock().unwrap().len(), 1, "{path}");
    }
}

#[tokio::test]
async fn an_accepted_start_consent_is_kept_on_the_checkout_and_on_the_subscription() {
    for required in [false, true] {
        for path in CHECKOUT_ROUTES {
            let (app, _, provider, _) = fixture_with_consent(true, required);
            // The time is the server's: the one the browser sends here is not used.
            let consent =
                json!({"accepted":true,"version":"2026-12-23","at":"2020-01-01T00:00:00Z"});
            let (status, text) = buy_with_consent(&app, path, Some(consent)).await;
            assert_eq!(status, StatusCode::OK, "{path}: {text}");
            let posts = provider.posts.lock().unwrap();
            let (_, form, _) = &posts[0];
            let sent = form
                .iter()
                .filter(|(key, _)| key.contains("start_consent"))
                .map(|(key, value)| (key.as_str(), value.as_str()))
                .collect::<Vec<_>>();
            let values = ["accepted", "2026-12-23", "2027-01-15T08:00:00Z"];
            let expected = START_CONSENT_KEYS
                .into_iter()
                .zip(values.into_iter().chain(values))
                .collect::<Vec<_>>();
            assert_eq!(sent, expected, "{path}");
        }
    }
}
