//! Isolated QA fixtures: no Stripe calls, real credentials, or production database.
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicI64, AtomicUsize, Ordering},
};

use async_trait::async_trait;
use axum::{
    Router,
    body::Body,
    http::{Request, StatusCode},
};
use hmac::{Hmac, Mac};
use serde_json::{Value, json};
use sha2::Sha256;
use tower::ServiceExt;
use vozen_api::{
    premium_api::{DiscordIdentity, DiscordIdentityVerifier, IdentityError},
    stripe_api::{
        RetiredPriceIds, StripeApiConfig, StripeLookupError, StripePriceIds,
        StripeSubscriptionLookup, stripe_router_with_subscription_lookup,
    },
};
use vozen_store::{STRIPE_RENEWAL_GRACE_MS, SqliteStore};

const NOW: i64 = 1_800_000_000_000;
const DAY: i64 = 86_400_000;
const SECRET: &str = "whsec_isolated_qa_fixture_only";

struct NoIdentity;
#[async_trait]
impl DiscordIdentityVerifier for NoIdentity {
    async fn resolve_identity(&self, _: &str) -> Result<DiscordIdentity, IdentityError> {
        Err(IdentityError::Invalid)
    }
}

struct Lookup {
    value: Option<Value>,
    calls: Arc<AtomicUsize>,
}
#[async_trait]
impl StripeSubscriptionLookup for Lookup {
    async fn retrieve(&self, _: &str) -> Result<Value, StripeLookupError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        tokio::task::yield_now().await;
        self.value.clone().ok_or(StripeLookupError::Unavailable)
    }
}

fn provider_subscription() -> Value {
    json!({"id":"sub_qa","customer":"cus_qa","livemode":false,"status":"active",
        "metadata":{"discord_user_id":"user_qa","plan":"plus","seats":"1"},
        "items":{"data":[{"quantity":1,"current_period_end":(NOW+30*DAY)/1000,
            "price":{"id":"price_isolated_fixture","recurring":{"interval":"month"}}}]}})
}

fn fixture() -> (Router, Arc<Mutex<SqliteStore>>) {
    let (app, store, _) = fixture_with_lookup(Some(provider_subscription()));
    (app, store)
}

fn fixture_with_lookup(
    value: Option<Value>,
) -> (Router, Arc<Mutex<SqliteStore>>, Arc<AtomicUsize>) {
    fixture_with_clock(value, Arc::new(AtomicI64::new(NOW)))
}

fn fixture_with_clock(
    value: Option<Value>,
    clock: Arc<AtomicI64>,
) -> (Router, Arc<Mutex<SqliteStore>>, Arc<AtomicUsize>) {
    let calls = Arc::new(AtomicUsize::new(0));
    let lookup = Lookup {
        value,
        calls: calls.clone(),
    };
    let (app, store) = fixture_with_provider(Arc::new(lookup), clock);
    (app, store, calls)
}

fn fixture_with_provider(
    provider: Arc<dyn StripeSubscriptionLookup>,
    clock: Arc<AtomicI64>,
) -> (Router, Arc<Mutex<SqliteStore>>) {
    let store = Arc::new(Mutex::new(SqliteStore::open_in_memory().unwrap()));
    let price = "price_isolated_fixture".to_string();
    let app = stripe_router_with_subscription_lookup(
        StripeApiConfig {
            origin: "https://bot.example.com".into(),
            purchases_enabled: false,
            start_consent_required: false,
            secret_key: "sk_test_fake_not_a_credential".into(),
            publishable_key: "pk_test_fake_not_a_credential".into(),
            webhook_secret: SECRET.into(),
            prices: StripePriceIds {
                plus_monthly: price.clone(),
                plus_yearly: "price_plus_yearly".into(),
                premium_monthly: "price_premium_monthly".into(),
                premium_yearly: "price_premium_yearly".into(),
                max_monthly: "price_max_monthly".into(),
                max_yearly: "price_max_yearly".into(),
                retired: RetiredPriceIds {
                    premium: vec!["price_premium_old".into()],
                    ..Default::default()
                },
            },
            store: store.clone(),
            identity_verifier: Arc::new(NoIdentity),
            now: Arc::new(move || clock.load(Ordering::SeqCst)),
        },
        provider,
    )
    .unwrap();
    (app, store)
}

fn event(id: &str, kind: &str, object: Value) -> Value {
    json!({"id":id,"type":kind,"livemode":false,"data":{"object":object}})
}

fn checkout() -> Value {
    event(
        "evt_checkout_qa",
        "checkout.session.completed",
        json!({"id":"cs_test_fixture", "subscription":"sub_qa", "customer":"cus_qa",
        "metadata":{"discord_user_id":"user_qa","plan":"plus","seats":"1"}}),
    )
}

fn invoice(id: &str, end: i64) -> Value {
    event(
        id,
        "invoice.paid",
        json!({"id":"in_qa_same_invoice", "subscription":"sub_qa", "customer":"cus_qa",
        "lines":{"data":[{"period":{"end":end / 1000}}]}}),
    )
}

fn signature(body: &[u8]) -> String {
    signature_at(body, NOW)
}

fn signature_at(body: &[u8], now: i64) -> String {
    let timestamp = now / 1000;
    let mut mac = Hmac::<Sha256>::new_from_slice(SECRET.as_bytes()).unwrap();
    mac.update(format!("{timestamp}.").as_bytes());
    mac.update(body);
    let digest = mac
        .finalize()
        .into_bytes()
        .iter()
        .map(|x| format!("{x:02x}"))
        .collect::<String>();
    format!("t={timestamp},v1={digest}")
}

async fn send(app: &Router, value: Value) -> StatusCode {
    send_at(app, value, NOW).await
}

async fn send_at(app: &Router, value: Value, now: i64) -> StatusCode {
    let body = serde_json::to_vec(&value).unwrap();
    app.clone()
        .oneshot(
            Request::post("/webhook/stripe")
                .header("stripe-signature", signature_at(&body, now))
                .body(Body::from(body))
                .unwrap(),
        )
        .await
        .unwrap()
        .status()
}

fn priced_invoice(id: &str, plan: &str, start: i64, end: i64) -> Value {
    let price = match plan {
        "plus" => "price_isolated_fixture",
        "premium" => "price_premium_monthly",
        "max" => "price_max_monthly",
        _ => panic!("test plan"),
    };
    event(
        &format!("evt_{id}"),
        "invoice.paid",
        json!({"id":id,"subscription":"sub_qa","customer":"cus_qa",
        "status":"paid","paid":true,"created":start/1000,
        "lines":{"has_more":false,"data":[{"amount":699,"quantity":1,
            "parent":{"type":"subscription_item_details","subscription_item_details":{"subscription":"sub_qa"}},
            "pricing":{"type":"price_details","price_details":{"price":price}},
            "period":{"start":start/1000,"end":end/1000}}]}}),
    )
}

#[tokio::test]
async fn all_paid_upgrades_and_period_end_downgrades_reconcile_exact_seats() {
    for (before, after) in [
        ("plus", "premium"),
        ("plus", "max"),
        ("premium", "max"),
        ("max", "premium"),
        ("premium", "plus"),
        ("max", "plus"),
    ] {
        let clock = Arc::new(AtomicI64::new(NOW));
        let (app, store, _) = fixture_with_clock(Some(provider_subscription()), clock.clone());
        assert_eq!(send(&app, checkout()).await, StatusCode::OK);
        assert_eq!(
            send(
                &app,
                priced_invoice("in_initial", before, NOW, NOW + 30 * DAY)
            )
            .await,
            StatusCode::OK
        );
        if before != "plus" {
            for index in 0..if before == "max" { 5 } else { 2 } {
                store
                    .lock()
                    .unwrap()
                    .activate_seat("user_qa", &format!("guild_{index}"), NOW)
                    .unwrap();
            }
        }
        let downgrade = (if before == "max" {
            5
        } else if before == "premium" {
            2
        } else {
            1
        }) > (if after == "max" {
            5
        } else if after == "premium" {
            2
        } else {
            1
        });
        let unpaid = event(
            "evt_unpaid_change",
            "customer.subscription.updated",
            json!({"id":"sub_qa","status":"active","current_period_end":(NOW+30*DAY)/1000,
            "items":{"data":[{"quantity":1,"price":{"id":"price_max_monthly"}}]}}),
        );
        assert_eq!(send(&app, unpaid).await, StatusCode::OK);
        assert_eq!(
            store
                .lock()
                .unwrap()
                .stripe_subscription("sub_qa")
                .unwrap()
                .unwrap()
                .plan,
            before
        );
        let change_at = if downgrade { NOW + 30 * DAY } else { NOW + DAY };
        clock.store(change_at, Ordering::SeqCst);
        let end = if downgrade {
            NOW + 60 * DAY
        } else {
            NOW + 30 * DAY
        };
        let changed = priced_invoice("in_changed", after, change_at, end);
        assert_eq!(
            send_at(&app, changed.clone(), change_at).await,
            StatusCode::OK,
            "{before}->{after}"
        );
        assert_eq!(send_at(&app, changed, change_at).await, StatusCode::OK);
        let db = store.lock().unwrap();
        let status = db.premium_status("user_qa", change_at).unwrap();
        assert_eq!(status.plus_active, after == "plus", "{before}->{after}");
        assert_eq!(
            status.pass.as_ref().map(|pass| pass.seats),
            match after {
                "max" => Some(5),
                "premium" => Some(2),
                _ => None,
            }
        );
        if before == "max" && after == "premium" {
            assert_eq!(
                status.pass.as_ref().unwrap().used,
                2,
                "only licensed associations count as used"
            );
            assert_eq!(status.pass.as_ref().unwrap().guilds.len(), 2);
            assert_eq!(status.pass.as_ref().unwrap().inactive_guilds.len(), 3);
            assert!(db.is_guild_premium("guild_0", change_at).unwrap());
            assert!(db.is_guild_premium("guild_1", change_at).unwrap());
            assert!(!db.is_guild_premium("guild_2", change_at).unwrap());
            assert!(
                db.resolve_guild_pass_owner("guild_2", change_at)
                    .unwrap()
                    .is_none()
            );
            assert_eq!(
                db.activate_seat("user_qa", "guild_2", change_at)
                    .unwrap()
                    .status,
                vozen_store::ActivateStatus::NoSeats,
                "a saved over-limit association is not active"
            );
            assert_eq!(
                db.pass_activations("user_qa").unwrap().len(),
                5,
                "associations are preserved"
            );
        }
        if after == "plus" {
            assert!(!db.is_guild_premium("guild_0", change_at).unwrap());
        }
    }
}

/// One paid month of `plan` with a server on it, and then the given subscription status.
async fn paid_month(plan: &str, status: &str) -> Arc<Mutex<SqliteStore>> {
    let (app, store) = fixture();
    assert_eq!(send(&app, checkout()).await, StatusCode::OK);
    let paid = priced_invoice("in_month", plan, NOW, NOW + 30 * DAY);
    assert_eq!(send(&app, paid).await, StatusCode::OK);
    if plan != "plus" {
        store
            .lock()
            .unwrap()
            .activate_seat("user_qa", "guild_qa", NOW)
            .unwrap();
    }
    if status != "active" {
        let kind = if status == "canceled" {
            "customer.subscription.deleted"
        } else {
            "customer.subscription.updated"
        };
        let changed = event(
            "evt_status",
            kind,
            json!({"id":"sub_qa","status":status,"current_period_end":(NOW+30*DAY)/1000}),
        );
        assert_eq!(send(&app, changed).await, StatusCode::OK);
        let db = store.lock().unwrap();
        let subscription = db.stripe_subscription("sub_qa").unwrap().unwrap();
        assert_eq!(subscription.status, status);
    }
    store
}

fn has_access(store: &Mutex<SqliteStore>, plan: &str, now: i64) -> bool {
    let db = store.lock().unwrap();
    let status = db.premium_status("user_qa", now).unwrap();
    if plan == "plus" {
        assert_eq!(
            status.plus_active,
            db.is_user_premium("user_qa", now).unwrap()
        );
        assert_eq!(status.plus_expires_at, Some(NOW + 30 * DAY));
        return status.plus_active;
    }
    let pass = status.pass.unwrap();
    assert_eq!(pass.active, db.is_guild_premium("guild_qa", now).unwrap());
    assert_eq!(
        pass.active,
        db.resolve_guild_pass_owner("guild_qa", now)
            .unwrap()
            .is_some()
    );
    assert_eq!(pass.used, i64::from(pass.active));
    assert_eq!(pass.expires_at, NOW + 30 * DAY);
    if pass.active {
        let subscription = db.stripe_subscription("sub_qa").unwrap().unwrap();
        let grace = match subscription.status.as_str() {
            "active" | "trialing" | "past_due" => STRIPE_RENEWAL_GRACE_MS,
            _ => 0,
        };
        assert_eq!(
            db.guild_premium_paid_until("guild_qa", now).unwrap(),
            Some(NOW + 30 * DAY)
        );
        assert_eq!(
            db.effective_guild_premium_expiry("guild_qa", now).unwrap(),
            Some(NOW + 30 * DAY + grace)
        );
    }
    pass.active
}

#[tokio::test]
async fn live_subscription_keeps_access_until_the_renewal_is_charged() {
    let end = NOW + 30 * DAY;
    for plan in ["plus", "premium", "max"] {
        for status in ["active", "trialing", "past_due"] {
            let store = paid_month(plan, status).await;
            assert!(has_access(&store, plan, NOW), "{plan} {status}");
            assert!(
                has_access(&store, plan, end + 30 * 60 * 1_000),
                "{plan} {status} renewing"
            );
            assert!(
                has_access(&store, plan, end + STRIPE_RENEWAL_GRACE_MS - 1),
                "{plan} {status} last moment"
            );
            assert!(
                !has_access(&store, plan, end + STRIPE_RENEWAL_GRACE_MS),
                "{plan} {status} after the grace"
            );
        }
    }
}

#[tokio::test]
async fn subscription_that_is_not_live_ends_exactly_at_the_paid_period() {
    let end = NOW + 30 * DAY;
    for plan in ["plus", "premium", "max"] {
        for status in ["canceled", "unpaid", "paused"] {
            let store = paid_month(plan, status).await;
            assert!(has_access(&store, plan, end - 1), "{plan} {status}");
            assert!(!has_access(&store, plan, end), "{plan} {status} at the end");
        }
    }
}

#[tokio::test]
async fn owner_revocation_is_not_revived_by_the_renewal_grace() {
    let store = paid_month("plus", "active").await;
    {
        let db = store.lock().unwrap();
        assert!(db.revoke_user_premium("user_qa").unwrap());
        assert!(!db.is_user_premium("user_qa", 1).unwrap());
    }
    let store = paid_month("max", "active").await;
    let db = store.lock().unwrap();
    assert!(db.revoke_guild_pass("user_qa").unwrap());
    assert_eq!(db.premium_pass("user_qa").unwrap().unwrap().expires_at, 0);
}

#[tokio::test]
async fn renewal_invoice_after_the_period_end_continues_from_the_stored_date() {
    let clock = Arc::new(AtomicI64::new(NOW));
    let (app, store, _) = fixture_with_clock(Some(provider_subscription()), clock.clone());
    assert_eq!(send(&app, checkout()).await, StatusCode::OK);
    let end = NOW + 30 * DAY;
    let first = priced_invoice("in_first", "max", NOW, end);
    assert_eq!(send(&app, first).await, StatusCode::OK);
    let charged_at = end + 60 * 60 * 1_000;
    clock.store(charged_at, Ordering::SeqCst);
    // A smaller plan starts with the renewal, so it must not be refused as an early downgrade.
    let renewal = priced_invoice("in_renewal", "premium", end, end + 30 * DAY);
    assert_eq!(send_at(&app, renewal, charged_at).await, StatusCode::OK);
    let pass = store
        .lock()
        .unwrap()
        .premium_pass_at("user_qa", charged_at)
        .unwrap()
        .unwrap();
    assert_eq!(pass.seats, 2);
    assert_eq!(pass.paid_until, end + 30 * DAY);
    assert_eq!(pass.expires_at, end + 30 * DAY + STRIPE_RENEWAL_GRACE_MS);
}

#[tokio::test]
async fn failed_upgrade_and_early_paid_downgrade_do_not_change_access() {
    let (app, store) = fixture();
    assert_eq!(send(&app, checkout()).await, StatusCode::OK);
    assert_eq!(
        send(
            &app,
            priced_invoice("in_max", "max", NOW - DAY, NOW + 30 * DAY)
        )
        .await,
        StatusCode::OK
    );
    let failed = event(
        "evt_failed_upgrade",
        "invoice.payment_failed",
        json!({"subscription":"sub_qa"}),
    );
    assert_eq!(send(&app, failed).await, StatusCode::OK);
    assert_eq!(
        send(
            &app,
            priced_invoice("in_early_downgrade", "premium", NOW, NOW + 30 * DAY)
        )
        .await,
        StatusCode::INTERNAL_SERVER_ERROR
    );
    let db = store.lock().unwrap();
    assert_eq!(
        db.premium_status("user_qa", NOW)
            .unwrap()
            .pass
            .unwrap()
            .seats,
        5
    );
    assert!(!db.stripe_event_processed("evt_in_early_downgrade").unwrap());
}

#[tokio::test]
async fn renewal_on_a_retired_price_still_grants_its_plan() {
    let mut subscription = provider_subscription();
    subscription["metadata"]["plan"] = json!("premium");
    subscription["metadata"]["seats"] = json!("2");
    subscription["items"]["data"][0]["price"]["id"] = json!("price_premium_old");
    for checkout_first in [true, false] {
        let (app, store, _) = fixture_with_lookup(Some(subscription.clone()));
        if checkout_first {
            assert_eq!(send(&app, checkout()).await, StatusCode::OK);
        }
        let mut renewal = priced_invoice("in_renewal", "premium", NOW, NOW + 30 * DAY);
        renewal["data"]["object"]["lines"]["data"][0]["pricing"]["price_details"]["price"] =
            json!("price_premium_old");
        assert_eq!(send(&app, renewal).await, StatusCode::OK);
        let db = store.lock().unwrap();
        let pass = db.premium_status("user_qa", NOW).unwrap().pass.unwrap();
        assert!(pass.active, "checkout first: {checkout_first}");
        assert_eq!(pass.seats, 2);
    }
}

#[tokio::test]
async fn invoice_with_proration_and_next_period_selects_the_next_period() {
    let renewal = priced_invoice("in_renewal", "premium", NOW, NOW + 30 * DAY);
    let next = renewal["data"]["object"]["lines"]["data"][0].clone();
    let mut proration = next.clone();
    proration["amount"] = json!(230);
    proration["pricing"]["price_details"]["price"] = json!("price_max_monthly");
    proration["period"] = json!({"start":(NOW - 10 * DAY) / 1000,"end":NOW / 1000});
    for lines in [
        json!([proration.clone(), next.clone()]),
        json!([next.clone(), proration.clone()]),
    ] {
        let (app, store) = fixture();
        assert_eq!(send(&app, checkout()).await, StatusCode::OK);
        let mut paid = renewal.clone();
        paid["data"]["object"]["lines"]["data"] = lines;
        assert_eq!(send(&app, paid).await, StatusCode::OK);
        let db = store.lock().unwrap();
        let subscription = db.stripe_subscription("sub_qa").unwrap().unwrap();
        assert_eq!(subscription.plan, "premium");
        assert_eq!(subscription.current_period_end, NOW + 30 * DAY);
        assert_eq!(
            db.premium_status("user_qa", NOW)
                .unwrap()
                .pass
                .unwrap()
                .seats,
            2
        );
    }
    // Two plans for the same period do not say which one was bought.
    proration["period"] = next["period"].clone();
    let (app, store) = fixture();
    assert_eq!(send(&app, checkout()).await, StatusCode::OK);
    let mut paid = renewal.clone();
    paid["data"]["object"]["lines"]["data"] = json!([proration, next]);
    assert_eq!(send(&app, paid).await, StatusCode::BAD_REQUEST);
    assert!(
        !store
            .lock()
            .unwrap()
            .stripe_event_processed("evt_in_renewal")
            .unwrap()
    );
}

#[tokio::test]
async fn delayed_invoice_cannot_undo_upgrade_and_negative_proration_is_not_new_plan() {
    let (app, store) = fixture();
    assert_eq!(send(&app, checkout()).await, StatusCode::OK);
    let old = priced_invoice("in_old", "plus", NOW - DAY, NOW + 30 * DAY);
    assert_eq!(send(&app, old.clone()).await, StatusCode::OK);
    let mut upgraded = priced_invoice("in_upgrade", "max", NOW, NOW + 30 * DAY);
    let mut credit = old["data"]["object"]["lines"]["data"][0].clone();
    credit["amount"] = json!(-399);
    upgraded["data"]["object"]["lines"]["data"]
        .as_array_mut()
        .unwrap()
        .insert(0, credit);
    assert_eq!(send(&app, upgraded).await, StatusCode::OK);
    let mut replay = old;
    replay["id"] = json!("evt_old_new_delivery");
    assert_eq!(send(&app, replay).await, StatusCode::OK);
    let db = store.lock().unwrap();
    assert!(!db.is_user_premium("user_qa", NOW).unwrap());
    assert_eq!(
        db.premium_status("user_qa", NOW)
            .unwrap()
            .pass
            .unwrap()
            .seats,
        5
    );
}

#[tokio::test]
async fn independent_grants_survive_plan_changes_without_lending_expired_seats() {
    let (app, store) = fixture();
    store
        .lock()
        .unwrap()
        .grant_user_premium("user_qa", 90, "manual", NOW)
        .unwrap();
    store
        .lock()
        .unwrap()
        .grant_guild_pass("user_qa", 2, 90, "kofi", NOW)
        .unwrap();
    assert_eq!(send(&app, checkout()).await, StatusCode::OK);
    assert_eq!(
        send(
            &app,
            priced_invoice("in_paid_max", "max", NOW, NOW + 30 * DAY)
        )
        .await,
        StatusCode::OK
    );
    let db = store.lock().unwrap();
    assert!(db.is_user_premium("user_qa", NOW).unwrap());
    assert_eq!(
        db.premium_status("user_qa", NOW)
            .unwrap()
            .pass
            .unwrap()
            .seats,
        5
    );
    assert_eq!(
        db.premium_status("user_qa", NOW + 30 * DAY + STRIPE_RENEWAL_GRACE_MS)
            .unwrap()
            .pass
            .unwrap()
            .seats,
        2
    );
    assert_eq!(
        db.user_premium_expiry("user_qa").unwrap(),
        Some(NOW + 90 * DAY)
    );
}

#[tokio::test]
async fn new_paid_projection_preserves_unattributed_legacy_stripe_rights_until_expiry() {
    let (app, store) = fixture();
    // Legacy aggregates cannot identify which of several subscriptions paid for a grant.
    store
        .lock()
        .unwrap()
        .grant_guild_pass("user_qa", 5, 10, "stripe", NOW)
        .unwrap();
    assert_eq!(send(&app, checkout()).await, StatusCode::OK);
    assert_eq!(
        send(
            &app,
            priced_invoice("in_new_subscription", "premium", NOW, NOW + 30 * DAY)
        )
        .await,
        StatusCode::OK
    );
    assert_eq!(
        store
            .lock()
            .unwrap()
            .premium_status("user_qa", NOW)
            .unwrap()
            .pass
            .unwrap()
            .seats,
        5
    );
    assert_eq!(
        store
            .lock()
            .unwrap()
            .premium_status("user_qa", NOW + 11 * DAY)
            .unwrap()
            .pass
            .unwrap()
            .seats,
        2
    );
}

#[tokio::test]
async fn malformed_or_wrong_mode_plan_invoice_does_not_consume_event_or_grant() {
    let cases = [
        (
            "/data/object/lines/data/0/pricing/price_details/price",
            json!("price_unknown"),
        ),
        ("/data/object/lines/data/0/quantity", json!(2)),
        ("/data/object/lines/has_more", json!(true)),
        ("/data/object/status", json!("open")),
        ("/data/object/customer", json!("cus_other")),
        (
            "/data/object/lines/data/0/parent/subscription_item_details/subscription",
            json!("sub_other"),
        ),
        ("/livemode", json!(true)),
    ];
    for (pointer, value) in cases {
        let (app, store) = fixture();
        assert_eq!(send(&app, checkout()).await, StatusCode::OK);
        let mut paid = priced_invoice("in_bad", "max", NOW, NOW + 30 * DAY);
        *paid.pointer_mut(pointer).unwrap() = value;
        assert_eq!(send(&app, paid).await, StatusCode::BAD_REQUEST, "{pointer}");
        let db = store.lock().unwrap();
        assert!(!db.stripe_event_processed("evt_in_bad").unwrap());
        assert!(db.premium_status("user_qa", NOW).unwrap().pass.is_none());
    }
}

#[tokio::test]
async fn paid_price_change_replaces_checkout_plan_without_granting_on_update() {
    let (app, store) = fixture();
    assert_eq!(send(&app, checkout()).await, StatusCode::OK);
    let mut paid = invoice("evt_paid_plan_change", NOW + 30 * DAY);
    paid["data"]["object"]["created"] = json!(NOW / 1000);
    paid["data"]["object"]["status"] = json!("paid");
    paid["data"]["object"]["lines"]["data"][0]["type"] = json!("subscription");
    paid["data"]["object"]["lines"]["data"][0]["price"] = json!({"id":"price_premium_monthly"});
    paid["data"]["object"]["lines"]["data"][0]["amount"] = json!(699);
    paid["data"]["object"]["lines"]["data"][0]["quantity"] = json!(1);
    paid["data"]["object"]["lines"]["data"][0]["period"]["start"] = json!(NOW / 1000);
    assert_eq!(send(&app, paid).await, StatusCode::OK);
    let db = store.lock().unwrap();
    let pass = db
        .premium_status("user_qa", NOW)
        .unwrap()
        .pass
        .expect("paid Premium pass");
    assert_eq!(pass.seats, 2);
    assert!(!db.is_user_premium("user_qa", NOW).unwrap());
    assert_eq!(
        db.stripe_subscription("sub_qa").unwrap().unwrap().plan,
        "premium"
    );
}

#[tokio::test]
async fn valid_signed_payment_grants_only_its_user_and_replay_is_idempotent() {
    let (app, store) = fixture();
    assert_eq!(send(&app, checkout()).await, StatusCode::OK);
    assert!(
        !store
            .lock()
            .unwrap()
            .is_user_premium("user_qa", NOW)
            .unwrap(),
        "Opening checkout must not grant paid access"
    );
    let paid = invoice("evt_invoice_qa", NOW + 30 * DAY);
    assert_eq!(send(&app, paid.clone()).await, StatusCode::OK);
    assert_eq!(send(&app, paid).await, StatusCode::OK);
    let store = store.lock().unwrap();
    assert_eq!(
        store.user_premium_expiry("user_qa").unwrap(),
        Some(NOW + 30 * DAY)
    );
    assert!(!store.is_user_premium("unrelated_user_qa", NOW).unwrap());
}

#[tokio::test]
async fn altered_signed_body_is_rejected_without_subscription_or_event_write() {
    let (app, store) = fixture();
    let original = serde_json::to_vec(&checkout()).unwrap();
    let mut altered = checkout();
    altered["data"]["object"]["metadata"]["discord_user_id"] = json!("attacker_qa");
    let response = app
        .oneshot(
            Request::post("/webhook/stripe")
                .header("stripe-signature", signature(&original))
                .body(Body::from(serde_json::to_vec(&altered).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    let store = store.lock().unwrap();
    assert!(!store.stripe_event_processed("evt_checkout_qa").unwrap());
    assert!(store.stripe_subscription("sub_qa").unwrap().is_none());
}

#[tokio::test]
async fn invoice_before_checkout_recovers_without_event_redelivery() {
    let (app, store) = fixture();
    let paid = invoice("evt_invoice_early_qa", NOW + 30 * DAY);
    assert_eq!(send(&app, paid.clone()).await, StatusCode::OK);
    assert!(
        store
            .lock()
            .unwrap()
            .stripe_event_processed("evt_invoice_early_qa")
            .unwrap()
    );
    assert!(
        store
            .lock()
            .unwrap()
            .is_user_premium("user_qa", NOW)
            .unwrap()
    );
    assert_eq!(send(&app, checkout()).await, StatusCode::OK);
    assert_eq!(send(&app, paid).await, StatusCode::OK);
    assert_eq!(
        store
            .lock()
            .unwrap()
            .user_premium_expiry("user_qa")
            .unwrap(),
        Some(NOW + 30 * DAY)
    );
}

#[tokio::test]
async fn early_invoice_provider_failure_is_retryable_without_partial_writes() {
    let (app, store, calls) = fixture_with_lookup(None);
    assert_eq!(
        send(&app, invoice("evt_unavailable", NOW + DAY)).await,
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    let db = store.lock().unwrap();
    assert!(!db.stripe_event_processed("evt_unavailable").unwrap());
    assert!(db.stripe_subscription("sub_qa").unwrap().is_none());
    assert!(db.user_premium_expiry("user_qa").unwrap().is_none());
}

#[tokio::test]
async fn early_invoice_rejects_untrusted_provider_context_without_writes() {
    for (path, value) in [
        ("/id", json!("sub_other")),
        ("/customer", json!("cus_other")),
        ("/livemode", json!(true)),
        ("/metadata/discord_user_id", json!("")),
        ("/metadata/plan", json!("unknown")),
        ("/metadata/seats", json!("5")),
        ("/items/data/0/quantity", json!(2)),
        ("/items/data/0/price/id", json!("price_other")),
        ("/items/data/0/price/recurring/interval", json!("week")),
        ("/items/data/0/current_period_end", json!(i64::MAX)),
    ] {
        let mut subscription = provider_subscription();
        *subscription.pointer_mut(path).unwrap() = value;
        let (app, store, _) = fixture_with_lookup(Some(subscription));
        assert_eq!(
            send(&app, invoice("evt_bad_context", NOW + DAY)).await,
            StatusCode::BAD_REQUEST,
            "{path}"
        );
        let db = store.lock().unwrap();
        assert!(!db.stripe_event_processed("evt_bad_context").unwrap());
        assert!(db.stripe_subscription("sub_qa").unwrap().is_none());
        assert!(db.user_premium_expiry("user_qa").unwrap().is_none());
    }
}

#[tokio::test]
async fn invalid_signature_does_not_trigger_provider_lookup() {
    let (app, _, calls) = fixture_with_lookup(Some(provider_subscription()));
    let body = serde_json::to_vec(&invoice("evt_bad_sig", NOW + DAY)).unwrap();
    let response = app
        .oneshot(
            Request::post("/webhook/stripe")
                .header("stripe-signature", "t=1,v1=bad")
                .body(Body::from(body))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn processed_invoice_does_not_lookup_or_recreate_deleted_identity() {
    let (app, store, calls) = fixture_with_lookup(None);
    store
        .lock()
        .unwrap()
        .record_stripe_event_once("evt_already_processed", NOW)
        .unwrap();
    assert_eq!(
        send(&app, invoice("evt_already_processed", NOW + DAY)).await,
        StatusCode::OK
    );
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    assert!(
        store
            .lock()
            .unwrap()
            .stripe_subscription("sub_qa")
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn simultaneous_early_invoices_converge_on_paid_time() {
    let (app, store, calls) = fixture_with_lookup(Some(provider_subscription()));
    let (first, second) = tokio::join!(
        send(&app, invoice("evt_early_a", NOW + DAY)),
        send(&app, invoice("evt_early_b", NOW + 2 * DAY))
    );
    assert_eq!(first, StatusCode::OK);
    assert_eq!(second, StatusCode::OK);
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    let db = store.lock().unwrap();
    assert_eq!(
        db.user_premium_expiry("user_qa").unwrap(),
        Some(NOW + 2 * DAY)
    );
    assert!(!db.is_user_premium("other_user", NOW).unwrap());
}

#[tokio::test]
async fn recovered_cancellation_survives_late_checkout() {
    let mut subscription = provider_subscription();
    subscription["status"] = json!("canceled");
    let (app, store, _) = fixture_with_lookup(Some(subscription));
    assert_eq!(
        send(&app, invoice("evt_early_paid", NOW + DAY)).await,
        StatusCode::OK
    );
    assert_eq!(send(&app, checkout()).await, StatusCode::OK);
    assert_eq!(
        store
            .lock()
            .unwrap()
            .stripe_subscription("sub_qa")
            .unwrap()
            .unwrap()
            .status,
        "canceled"
    );
}

#[tokio::test]
async fn unauthenticated_checkout_paths_do_not_create_provider_sessions() {
    let (app, _) = fixture();
    for path in [
        "/api/billing/plans",
        "/api/billing/change/preview",
        "/api/billing/change/confirm",
        "/api/billing/checkout",
        "/api/billing/checkout/elements",
        "/api/billing/portal",
    ] {
        let response = app
            .clone()
            .oneshot(
                Request::post(path)
                    .body(Body::from(r#"{"plan":"plus","interval":"monthly"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        let expected = if path == "/api/billing/plans" || path == "/api/billing/portal" {
            StatusCode::UNAUTHORIZED
        } else {
            StatusCode::SERVICE_UNAVAILABLE
        };
        assert_eq!(response.status(), expected);
    }
}

#[tokio::test]
async fn separate_events_for_same_paid_invoice_must_not_double_paid_time() {
    let (app, store) = fixture();
    assert_eq!(send(&app, checkout()).await, StatusCode::OK);
    assert_eq!(
        send(&app, invoice("evt_invoice_a_qa", NOW + 30 * DAY)).await,
        StatusCode::OK
    );
    let first = store
        .lock()
        .unwrap()
        .user_premium_expiry("user_qa")
        .unwrap();
    assert_eq!(
        send(&app, invoice("evt_invoice_b_qa", NOW + 30 * DAY)).await,
        StatusCode::OK
    );
    let second = store
        .lock()
        .unwrap()
        .user_premium_expiry("user_qa")
        .unwrap();
    assert_eq!(
        second, first,
        "Same invoice and paid period must not extend access twice"
    );
}

#[tokio::test]
async fn historical_invoice_must_not_create_new_access_after_paid_period() {
    let (app, store) = fixture();
    assert_eq!(send(&app, checkout()).await, StatusCode::OK);
    assert_eq!(
        send(&app, invoice("evt_expired_invoice_qa", NOW - 30 * DAY)).await,
        StatusCode::OK
    );
    assert!(
        !store
            .lock()
            .unwrap()
            .is_user_premium("user_qa", NOW)
            .unwrap(),
        "Expired paid period must not grant a fresh day"
    );
}

#[tokio::test]
async fn current_invoice_parent_shape_must_activate_paid_subscription() {
    let (app, store) = fixture();
    assert_eq!(send(&app, checkout()).await, StatusCode::OK);
    let mut paid = invoice("evt_current_invoice_qa", NOW + 30 * DAY);
    paid["data"]["object"]
        .as_object_mut()
        .unwrap()
        .remove("subscription");
    paid["data"]["object"]["parent"] =
        json!({"type":"subscription_details","subscription_details":{"subscription":"sub_qa"}});
    paid["api_version"] = json!("2026-06-24.dahlia");
    assert_eq!(
        send(&app, paid).await,
        StatusCode::OK,
        "Current invoice parent schema must be parsed"
    );
    assert!(
        store
            .lock()
            .unwrap()
            .is_user_premium("user_qa", NOW)
            .unwrap()
    );
}

#[tokio::test]
async fn paid_through_is_exact_and_renewals_do_not_stack_or_regress() {
    let (app, store) = fixture();
    assert_eq!(send(&app, checkout()).await, StatusCode::OK);
    for (id, end, expected) in [
        ("evt_short", NOW + 3_600_000, NOW + 3_600_000),
        ("evt_month", NOW + 30 * DAY, NOW + 30 * DAY),
        ("evt_renewal", NOW + 60 * DAY, NOW + 60 * DAY),
        ("evt_delayed", NOW + 15 * DAY, NOW + 60 * DAY),
    ] {
        let mut paid = invoice(id, end);
        paid["data"]["object"]["id"] = json!(format!("in_{id}"));
        assert_eq!(send(&app, paid).await, StatusCode::OK);
        let store = store.lock().unwrap();
        assert_eq!(
            store.user_premium_expiry("user_qa").unwrap(),
            Some(expected)
        );
        assert_eq!(
            store
                .stripe_subscription("sub_qa")
                .unwrap()
                .unwrap()
                .current_period_end,
            expected
        );
    }
}

#[tokio::test]
async fn longer_existing_benefits_are_preserved_for_users_and_guild_passes() {
    for plan in ["plus", "premium", "max"] {
        let (app, store) = fixture();
        {
            let store = store.lock().unwrap();
            store
                .grant_user_premium("user_qa", 90, "kofi", NOW)
                .unwrap();
            store
                .grant_guild_pass("user_qa", 5, 90, "kofi", NOW)
                .unwrap();
        }
        let mut session = checkout();
        session["data"]["object"]["metadata"]["plan"] = json!(plan);
        session["data"]["object"]["metadata"]["seats"] = json!("2");
        assert_eq!(send(&app, session).await, StatusCode::OK);
        assert_eq!(
            send(&app, invoice("evt_paid", NOW + 30 * DAY)).await,
            StatusCode::OK
        );
        let store = store.lock().unwrap();
        assert_eq!(
            store.user_premium_expiry("user_qa").unwrap(),
            Some(NOW + 90 * DAY)
        );
        let pass = store.premium_pass("user_qa").unwrap().unwrap();
        assert_eq!(pass.expires_at, NOW + 90 * DAY);
        assert_eq!(pass.seats, 5);
        assert_eq!(pass.source, "kofi");
    }
}

#[tokio::test]
async fn guild_pass_repeated_and_renewed_invoices_use_absolute_paid_time() {
    for (plan, seats) in [("premium", 2), ("max", 5)] {
        let (app, store) = fixture();
        let mut session = checkout();
        session["data"]["object"]["metadata"]["plan"] = json!(plan);
        session["data"]["object"]["metadata"]["seats"] = json!(seats.to_string());
        assert_eq!(send(&app, session).await, StatusCode::OK);
        for (id, end) in [
            ("evt_a", NOW + 30 * DAY),
            ("evt_b", NOW + 30 * DAY),
            ("evt_c", NOW + 60 * DAY),
        ] {
            assert_eq!(send(&app, invoice(id, end)).await, StatusCode::OK);
            let store = store.lock().unwrap();
            let pass = store.premium_pass("user_qa").unwrap().unwrap();
            assert_eq!(pass.expires_at, end);
            assert_eq!(pass.seats, seats);
            assert_eq!(pass.source, "stripe");
            assert!(!store.is_user_premium("unrelated_user_qa", NOW).unwrap());
        }
    }
}

#[tokio::test]
async fn expired_invoice_does_not_reactivate_cancelled_subscription_or_pass() {
    let (app, store) = fixture();
    let mut session = checkout();
    session["data"]["object"]["metadata"]["plan"] = json!("premium");
    assert_eq!(send(&app, session).await, StatusCode::OK);
    assert_eq!(
        send(
            &app,
            event(
                "evt_cancel",
                "customer.subscription.deleted",
                json!({"id":"sub_qa","status":"canceled","current_period_end":(NOW-DAY)/1000})
            )
        )
        .await,
        StatusCode::OK
    );
    assert_eq!(
        send(&app, invoice("evt_expired", NOW - DAY)).await,
        StatusCode::OK
    );
    let store = store.lock().unwrap();
    assert!(store.premium_pass("user_qa").unwrap().is_none());
    assert_eq!(
        store.stripe_subscription("sub_qa").unwrap().unwrap().status,
        "canceled"
    );
    assert!(store.stripe_event_processed("evt_expired").unwrap());
}

#[tokio::test]
async fn invalid_paid_periods_are_rejected_without_consuming_event() {
    let (app, store) = fixture();
    assert_eq!(send(&app, checkout()).await, StatusCode::OK);
    for invalid in [
        Value::Null,
        json!(-1),
        json!(0),
        json!(i64::MAX),
        json!("tomorrow"),
    ] {
        let mut paid = invoice("evt_invalid_period", NOW + DAY);
        paid["data"]["object"]["lines"]["data"][0]["period"]["end"] = invalid;
        assert_eq!(send(&app, paid).await, StatusCode::BAD_REQUEST);
        let store = store.lock().unwrap();
        assert!(!store.stripe_event_processed("evt_invalid_period").unwrap());
        assert!(store.user_premium_expiry("user_qa").unwrap().is_none());
    }
    assert_eq!(
        send(&app, invoice("evt_invalid_period", NOW + DAY)).await,
        StatusCode::OK
    );
}

#[tokio::test]
async fn modern_failed_invoice_preserves_already_paid_access() {
    let (app, store) = fixture();
    assert_eq!(send(&app, checkout()).await, StatusCode::OK);
    assert_eq!(
        send(&app, invoice("evt_paid", NOW + 30 * DAY)).await,
        StatusCode::OK
    );
    let failed = event(
        "evt_failed",
        "invoice.payment_failed",
        json!({"id":"in_failed",
        "parent":{"type":"subscription_details","subscription_details":{"subscription":"sub_qa"}}}),
    );
    assert_eq!(send(&app, failed).await, StatusCode::OK);
    let store = store.lock().unwrap();
    assert_eq!(
        store.stripe_subscription("sub_qa").unwrap().unwrap().status,
        "past_due"
    );
    assert_eq!(
        store.user_premium_expiry("user_qa").unwrap(),
        Some(NOW + 30 * DAY)
    );
}

#[tokio::test]
async fn invoice_parent_discriminator_and_conflicting_identities_are_rejected() {
    let (app, store) = fixture();
    assert_eq!(send(&app, checkout()).await, StatusCode::OK);
    for (kind, subscription) in [
        ("quote_details", "sub_qa"),
        ("subscription_details", "sub_other"),
    ] {
        let mut paid = invoice("evt_bad_parent", NOW + DAY);
        paid["data"]["object"]["parent"] = json!({"type":kind,
            "subscription_details":{"subscription":subscription}});
        assert_eq!(send(&app, paid).await, StatusCode::BAD_REQUEST);
        let store = store.lock().unwrap();
        assert!(!store.stripe_event_processed("evt_bad_parent").unwrap());
        assert!(store.user_premium_expiry("user_qa").unwrap().is_none());
    }
}

#[tokio::test]
async fn modern_subscription_items_update_period_without_granting_unpaid_access() {
    let (app, store) = fixture();
    assert_eq!(send(&app, checkout()).await, StatusCode::OK);
    let updated = event(
        "evt_modern_subscription",
        "customer.subscription.updated",
        json!({
            "id":"sub_qa", "status":"past_due",
            "items":{"data":[{"id":"si_qa", "current_period_end":(NOW + 30 * DAY)/1000}]}
        }),
    );
    assert_eq!(send(&app, updated).await, StatusCode::OK);
    let store = store.lock().unwrap();
    let subscription = store.stripe_subscription("sub_qa").unwrap().unwrap();
    assert_eq!(subscription.current_period_end, NOW + 30 * DAY);
    assert_eq!(subscription.status, "past_due");
    assert!(!store.is_user_premium("user_qa", NOW).unwrap());
}

#[tokio::test]
async fn paid_period_ending_now_grants_neither_plus_nor_guild_pass() {
    for plan in ["plus", "premium"] {
        let (app, store) = fixture();
        let mut session = checkout();
        session["data"]["object"]["metadata"]["plan"] = json!(plan);
        assert_eq!(send(&app, session).await, StatusCode::OK);
        assert_eq!(
            send(&app, invoice("evt_boundary", NOW)).await,
            StatusCode::OK
        );
        let store = store.lock().unwrap();
        assert!(store.user_premium_expiry("user_qa").unwrap().is_none());
        assert!(store.premium_pass("user_qa").unwrap().is_none());
    }
}

#[tokio::test]
async fn matching_legacy_and_current_invoice_ids_are_accepted() {
    let (app, store) = fixture();
    assert_eq!(send(&app, checkout()).await, StatusCode::OK);
    let mut paid = invoice("evt_both_shapes", NOW + DAY);
    paid["data"]["object"]["parent"] = json!({"type":"subscription_details",
        "subscription_details":{"subscription":"sub_qa"}});
    assert_eq!(send(&app, paid).await, StatusCode::OK);
    assert_eq!(
        store
            .lock()
            .unwrap()
            .user_premium_expiry("user_qa")
            .unwrap(),
        Some(NOW + DAY)
    );
}

/// Stripe as the refund and dispute events need it: `in_x` was paid by `pi_x`.
#[derive(Default)]
struct Billing {
    subscription: Option<Value>,
    invoices: Vec<Value>,
    outage: AtomicBool,
    refuse_cancel: AtomicBool,
    shared_payment: AtomicBool,
    cancelled: Mutex<Vec<String>>,
}

#[async_trait]
impl StripeSubscriptionLookup for Billing {
    async fn retrieve(&self, _: &str) -> Result<Value, StripeLookupError> {
        self.subscription
            .clone()
            .ok_or(StripeLookupError::Unavailable)
    }
    async fn get(&self, route: &str) -> Result<Value, StripeLookupError> {
        if self.outage.load(Ordering::SeqCst) {
            return Err(StripeLookupError::Unavailable);
        }
        let invoice = |id: &str| self.invoices.iter().find(|invoice| invoice["id"] == id);
        if let Some(id) = route.strip_prefix("invoices/") {
            return invoice(id).cloned().ok_or(StripeLookupError::NotFound);
        }
        if route == "charges/ch_qa" {
            return Ok(json!({"id":"ch_qa","payment_intent":"pi_month"}));
        }
        let payment = route
            .strip_prefix(
                "invoice_payments?status=paid&payment[type]=payment_intent&payment[payment_intent]=pi_",
            )
            .expect("a known route");
        let mut payments: Vec<_> = invoice(&format!("in_{payment}"))
            .map(|invoice| json!({"id":"inpay_qa","status":"paid","invoice":invoice["id"]}))
            .into_iter()
            .collect();
        if self.shared_payment.load(Ordering::SeqCst) {
            payments.push(json!({"id":"inpay_shared","status":"paid","invoice":"in_shared"}));
        }
        Ok(json!({"object":"list","data":payments}))
    }
    async fn cancel(&self, id: &str) -> Result<(), StripeLookupError> {
        if self.refuse_cancel.load(Ordering::SeqCst) {
            return Err(StripeLookupError::Unavailable);
        }
        self.cancelled.lock().unwrap().push(id.into());
        Ok(())
    }
}

/// The invoice of an `invoice.paid` event as the pinned API version returns it.
fn stored_invoice(paid: &Value) -> Value {
    let mut invoice = paid["data"]["object"].clone();
    let fields = invoice.as_object_mut().unwrap();
    fields.remove("paid");
    let subscription = fields.remove("subscription").unwrap();
    invoice["parent"] = json!({"type":"subscription_details",
        "subscription_details":{"subscription":subscription}});
    invoice
}

fn refund(id: &str, payment: &str, amount: i64) -> Value {
    event(
        id,
        "charge.refunded",
        json!({"id":"ch_qa","customer":"cus_qa","payment_intent":payment,"amount":699,
        "amount_captured":699,"amount_refunded":amount,"refunded":amount == 699}),
    )
}

fn dispute(id: &str, kind: &str, status: &str) -> Value {
    event(
        id,
        kind,
        json!({"id":"du_qa","charge":"ch_qa","payment_intent":"pi_month","amount":699,
        "status":status}),
    )
}

/// One month of `plan` paid by `pi_month`, with a server on it. `others` are more invoices that
/// Stripe knows.
async fn billed_month(
    plan: &str,
    others: &[Value],
    clock: Arc<AtomicI64>,
) -> (Router, Arc<Mutex<SqliteStore>>, Arc<Billing>) {
    let paid = priced_invoice("in_month", plan, NOW, NOW + 30 * DAY);
    let billing = Arc::new(Billing {
        invoices: std::iter::once(&paid)
            .chain(others)
            .map(stored_invoice)
            .collect(),
        ..Default::default()
    });
    let (app, store) = fixture_with_provider(billing.clone(), clock);
    assert_eq!(send(&app, checkout()).await, StatusCode::OK);
    assert_eq!(send(&app, paid).await, StatusCode::OK);
    if plan != "plus" {
        store
            .lock()
            .unwrap()
            .activate_seat("user_qa", "guild_qa", NOW)
            .unwrap();
    }
    assert!(plan_active(&store, NOW), "{plan}");
    (app, store, billing)
}

fn plan_active(store: &Mutex<SqliteStore>, now: i64) -> bool {
    let db = store.lock().unwrap();
    db.is_user_premium("user_qa", now).unwrap() || db.is_guild_premium("guild_qa", now).unwrap()
}

fn subscription_status(store: &Mutex<SqliteStore>) -> String {
    let db = store.lock().unwrap();
    db.stripe_subscription("sub_qa").unwrap().unwrap().status
}

fn processed(store: &Mutex<SqliteStore>, event_id: &str) -> bool {
    let db = store.lock().unwrap();
    db.stripe_event_processed(event_id).unwrap()
}

fn fixed_clock() -> Arc<AtomicI64> {
    Arc::new(AtomicI64::new(NOW))
}

#[tokio::test]
async fn full_refund_or_lost_dispute_ends_the_plan_at_once_and_for_good() {
    let refunded = refund("evt_refund", "pi_month", 699);
    let lost = dispute("evt_lost", "charge.dispute.closed", "lost");
    // Nobody can answer this one, so it is lost from the start.
    let opened_lost = dispute("evt_opened_lost", "charge.dispute.created", "lost");
    for plan in ["plus", "premium", "max"] {
        for (first, second) in [
            (&refunded, &lost),
            (&lost, &refunded),
            (&opened_lost, &lost),
        ] {
            let (app, store, billing) = billed_month(plan, &[], fixed_clock()).await;
            // The same event can come twice, and a refund can follow a dispute.
            for sent in [first, first, second] {
                assert_eq!(send(&app, sent.clone()).await, StatusCode::OK);
                assert!(!plan_active(&store, NOW), "{plan} {}", sent["type"]);
                assert_eq!(subscription_status(&store), "canceled");
                assert_eq!(*billing.cancelled.lock().unwrap(), ["sub_qa"]);
            }
            let updated = event(
                "evt_updated",
                "customer.subscription.updated",
                json!({"id":"sub_qa","status":"active","current_period_end":(NOW+30*DAY)/1000}),
            );
            let mut paid_again = priced_invoice("in_month", plan, NOW, NOW + 30 * DAY);
            paid_again["id"] = json!("evt_paid_again");
            for late in [updated, paid_again] {
                assert_eq!(send(&app, late.clone()).await, StatusCode::OK);
                for now in [NOW, NOW + 15 * DAY] {
                    assert!(!plan_active(&store, now), "{plan} {}", late["type"]);
                }
            }
        }
    }
}

#[tokio::test]
async fn lost_dispute_without_a_payment_intent_is_found_by_its_charge() {
    let (app, store, billing) = billed_month("premium", &[], fixed_clock()).await;
    let mut lost = dispute("evt_lost", "charge.dispute.closed", "lost");
    lost["data"]["object"]["payment_intent"] = Value::Null;
    assert_eq!(send(&app, lost).await, StatusCode::OK);
    assert!(!plan_active(&store, NOW));
    assert_eq!(*billing.cancelled.lock().unwrap(), ["sub_qa"]);
}

#[tokio::test]
async fn refund_of_a_payment_for_several_invoices_is_refused_and_changes_nothing() {
    let (app, store, billing) = billed_month("premium", &[], fixed_clock()).await;
    billing.shared_payment.store(true, Ordering::SeqCst);
    let refunded = refund("evt_refund", "pi_month", 699);
    assert_eq!(send(&app, refunded).await, StatusCode::BAD_REQUEST);
    assert!(plan_active(&store, NOW));
    assert!(!processed(&store, "evt_refund"));
    assert!(billing.cancelled.lock().unwrap().is_empty());
}

#[tokio::test]
async fn partial_refund_and_open_or_won_dispute_change_nothing() {
    let (app, store, billing) = billed_month("premium", &[], fixed_clock()).await;
    // None of these needs an answer from Stripe.
    billing.outage.store(true, Ordering::SeqCst);
    for sent in [
        refund("evt_partial", "pi_month", 698),
        dispute("evt_opened", "charge.dispute.created", "needs_response"),
        dispute("evt_review", "charge.dispute.updated", "under_review"),
        dispute("evt_won", "charge.dispute.closed", "won"),
        dispute("evt_inquiry", "charge.dispute.closed", "warning_closed"),
    ] {
        assert_eq!(send(&app, sent.clone()).await, StatusCode::OK, "{sent}");
        assert!(plan_active(&store, NOW), "{sent}");
    }
    assert_eq!(subscription_status(&store), "active");
    assert!(billing.cancelled.lock().unwrap().is_empty());
}

#[tokio::test]
async fn refund_of_an_earlier_period_changes_nothing() {
    let end = NOW + 30 * DAY;
    let renewal = priced_invoice("in_renewal", "premium", end, end + 30 * DAY);
    let clock = fixed_clock();
    let (app, store, billing) =
        billed_month("premium", std::slice::from_ref(&renewal), clock.clone()).await;
    let charged_at = end + 60 * 60 * 1_000;
    clock.store(charged_at, Ordering::SeqCst);
    // Before the renewal is charged and after it.
    let early = refund("evt_early", "pi_month", 699);
    let late = refund("evt_late", "pi_month", 699);
    for sent in [early, renewal, late] {
        assert_eq!(send_at(&app, sent, charged_at).await, StatusCode::OK);
        assert!(plan_active(&store, charged_at));
        assert_eq!(subscription_status(&store), "active");
        assert!(billing.cancelled.lock().unwrap().is_empty());
    }
    let current = refund("evt_current", "pi_renewal", 699);
    assert_eq!(send_at(&app, current, charged_at).await, StatusCode::OK);
    assert!(!plan_active(&store, charged_at));
    assert_eq!(*billing.cancelled.lock().unwrap(), ["sub_qa"]);
}

#[tokio::test]
async fn refund_before_the_payment_event_never_opens_access() {
    for checkout_first in [true, false] {
        let paid = priced_invoice("in_month", "plus", NOW, NOW + 30 * DAY);
        let billing = Arc::new(Billing {
            subscription: Some(provider_subscription()),
            invoices: vec![stored_invoice(&paid)],
            ..Default::default()
        });
        let (app, store) = fixture_with_provider(billing.clone(), fixed_clock());
        let refunded = refund("evt_refund", "pi_month", 699);
        let events = if checkout_first {
            [checkout(), refunded, paid]
        } else {
            [refunded, checkout(), paid]
        };
        for sent in events {
            assert_eq!(send(&app, sent.clone()).await, StatusCode::OK, "{sent}");
            assert!(!plan_active(&store, NOW), "{checkout_first} {sent}");
        }
        assert_eq!(subscription_status(&store), "canceled");
        assert_eq!(*billing.cancelled.lock().unwrap(), ["sub_qa"]);
    }
}

#[tokio::test]
async fn refund_that_is_not_of_a_vozen_plan_is_accepted_and_changes_nothing() {
    let mut other_product = priced_invoice("in_other", "plus", NOW, NOW + 30 * DAY);
    other_product["data"]["object"]["subscription"] = json!("sub_other");
    other_product["data"]["object"]["customer"] = json!("cus_other");
    let mut single = stored_invoice(&other_product);
    single["id"] = json!("in_single");
    single["parent"] = Value::Null;
    let mut subscription = provider_subscription();
    subscription["id"] = json!("sub_other");
    subscription["customer"] = json!("cus_other");
    subscription["items"]["data"][0]["price"]["id"] = json!("price_of_another_product");
    let billing = Arc::new(Billing {
        subscription: Some(subscription),
        invoices: vec![stored_invoice(&other_product), single],
        ..Default::default()
    });
    let (app, store) = fixture_with_provider(billing.clone(), fixed_clock());
    let mut without_payment = refund("evt_without_payment", "", 699);
    without_payment["data"]["object"]["payment_intent"] = Value::Null;
    for sent in [
        refund("evt_other", "pi_other", 699),
        refund("evt_single", "pi_single", 699),
        refund("evt_no_invoice", "pi_shop", 699),
        without_payment,
    ] {
        assert_eq!(send(&app, sent.clone()).await, StatusCode::OK, "{sent}");
        assert!(processed(&store, sent["id"].as_str().unwrap()), "{sent}");
    }
    let db = store.lock().unwrap();
    assert!(db.stripe_subscription("sub_other").unwrap().is_none());
    assert!(db.stripe_paid_invoice_stamp("sub_other").unwrap().is_none());
    assert!(billing.cancelled.lock().unwrap().is_empty());
}

#[tokio::test]
async fn failed_cancellation_ends_access_and_is_tried_again() {
    // Stripe may only confirm it after the next period was announced.
    let renewing = NOW + 30 * DAY + 60 * 60 * 1_000;
    for confirmed_at in [NOW, renewing] {
        let clock = fixed_clock();
        let (app, store, billing) = billed_month("max", &[], clock.clone()).await;
        billing.refuse_cancel.store(true, Ordering::SeqCst);
        let refunded = refund("evt_refund", "pi_month", 699);
        for _ in 0..2 {
            assert_eq!(
                send(&app, refunded.clone()).await,
                StatusCode::SERVICE_UNAVAILABLE
            );
            assert!(!plan_active(&store, NOW));
            assert!(!processed(&store, "evt_refund"));
            // The account still shows the subscription that Stripe would renew.
            assert_eq!(subscription_status(&store), "active");
        }
        clock.store(confirmed_at, Ordering::SeqCst);
        if confirmed_at == renewing {
            let announced = event(
                "evt_renewing",
                "customer.subscription.updated",
                json!({"id":"sub_qa","status":"active","current_period_end":(NOW+60*DAY)/1000}),
            );
            let answer = send_at(&app, announced, confirmed_at).await;
            assert_eq!(answer, StatusCode::OK);
        }
        billing.refuse_cancel.store(false, Ordering::SeqCst);
        let answer = send_at(&app, refunded, confirmed_at).await;
        assert_eq!(answer, StatusCode::OK);
        assert!(processed(&store, "evt_refund"));
        assert!(!plan_active(&store, confirmed_at));
        assert_eq!(subscription_status(&store), "canceled");
        assert_eq!(*billing.cancelled.lock().unwrap(), ["sub_qa"]);
    }
}

#[tokio::test]
async fn refund_after_the_subscription_was_cancelled_at_stripe_still_ends_access() {
    for plan in ["plus", "premium", "max"] {
        let (app, store, billing) = billed_month(plan, &[], fixed_clock()).await;
        let deleted = event(
            "evt_deleted",
            "customer.subscription.deleted",
            json!({"id":"sub_qa","status":"canceled","current_period_end":(NOW+30*DAY)/1000}),
        );
        assert_eq!(send(&app, deleted).await, StatusCode::OK);
        assert!(plan_active(&store, NOW), "{plan} is paid until the end");
        let refunded = refund("evt_refund", "pi_month", 699);
        assert_eq!(send(&app, refunded).await, StatusCode::OK);
        assert!(!plan_active(&store, NOW), "{plan}");
        assert!(billing.cancelled.lock().unwrap().is_empty());
    }
}

#[tokio::test]
async fn refund_during_a_stripe_outage_is_kept_for_later() {
    let (app, store, billing) = billed_month("plus", &[], fixed_clock()).await;
    billing.outage.store(true, Ordering::SeqCst);
    let refunded = refund("evt_refund", "pi_month", 699);
    assert_eq!(
        send(&app, refunded.clone()).await,
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert!(plan_active(&store, NOW));
    assert!(!processed(&store, "evt_refund"));
    billing.outage.store(false, Ordering::SeqCst);
    assert_eq!(send(&app, refunded).await, StatusCode::OK);
    assert!(!plan_active(&store, NOW));
}

#[tokio::test]
async fn refund_keeps_the_other_plans_of_the_same_person() {
    let mut second = priced_invoice("in_second", "plus", NOW, NOW + 30 * DAY);
    let object = &mut second["data"]["object"];
    object["subscription"] = json!("sub_second");
    object["lines"]["data"][0]["parent"]["subscription_item_details"]["subscription"] =
        json!("sub_second");
    let (app, store, billing) =
        billed_month("max", std::slice::from_ref(&second), fixed_clock()).await;
    let mut session = checkout();
    session["id"] = json!("evt_second_checkout");
    session["data"]["object"]["subscription"] = json!("sub_second");
    assert_eq!(send(&app, session).await, StatusCode::OK);
    assert_eq!(send(&app, second).await, StatusCode::OK);
    store
        .lock()
        .unwrap()
        .grant_guild_pass("user_qa", 2, 30, "giveaway", NOW)
        .unwrap();
    let refunded = refund("evt_refund", "pi_month", 699);
    assert_eq!(send(&app, refunded).await, StatusCode::OK);
    let db = store.lock().unwrap();
    assert!(db.is_user_premium("user_qa", NOW).unwrap());
    let pass = db.premium_pass_at("user_qa", NOW).unwrap().unwrap();
    assert_eq!((pass.seats, pass.source.as_str()), (2, "giveaway"));
    assert_eq!(pass.expires_at, NOW + 30 * DAY);
    let other = db.stripe_subscription("sub_second").unwrap().unwrap();
    assert_eq!(other.status, "active");
    assert_eq!(*billing.cancelled.lock().unwrap(), ["sub_qa"]);
}

#[tokio::test]
async fn refund_from_an_api_version_that_names_the_invoice_ends_the_plan() {
    for invoice in [json!("in_month"), json!({"id":"in_month"})] {
        let (app, store, _) = billed_month("plus", &[], fixed_clock()).await;
        let mut refunded = refund("evt_refund", "", 699);
        refunded["data"]["object"]["payment_intent"] = Value::Null;
        refunded["data"]["object"]["invoice"] = invoice;
        assert_eq!(send(&app, refunded).await, StatusCode::OK);
        assert!(!plan_active(&store, NOW));
    }
}
