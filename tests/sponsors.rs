use std::collections::HashSet;
use std::time::Duration;

use laravel::cache;
use laravel::db;
use laravel::foundation::ApplicationBuilder;
use laravel::http::client;
use laravel::testing::prelude::*;
use laravel::time::Timestamp;
use laravel_rust_sponsors::{
    CreateSponsorBooking, HouseSponsor, SponsorDuration, SponsorPlacement, SponsorService,
    SponsorStatus, SponsorsConfig, SponsorsError, SponsorsServiceProvider, daily_weighted_score,
    validate_house_logo_url, validate_house_url, validate_https_url, validate_logo_url,
    with_ref_param,
};
use serde_json::json;
use sha2::{Digest, Sha256};

const BASE_TS: i64 = 1_764_720_000; // 2025-12-03T00:00:00Z
const DAY_SECS: i64 = 86_400;

fn configure(remote_feed_url: Option<&str>, max_grid_slots: usize) -> ApplicationBuilder {
    let max_slots = max_grid_slots.to_string();
    let mut envs = vec![
        ("CACHE_STORE".to_owned(), "memory".to_owned()),
        ("DB_CONNECTION".to_owned(), "sqlite".to_owned()),
        ("DATABASE_URL".to_owned(), "sqlite::memory:".to_owned()),
        ("SPONSORS_REF_TAG".to_owned(), "example.dev".to_owned()),
        (
            "SPONSORS_REMOTE_CACHE_TTL_SECS".to_owned(),
            "300".to_owned(),
        ),
        ("SPONSORS_MAX_GRID_SLOTS".to_owned(), max_slots),
    ];
    if let Some(feed) = remote_feed_url {
        envs.push(("SPONSORS_REMOTE_FEED_URL".to_owned(), feed.to_owned()));
    }

    Application::configure()
        .for_testing(env!("CARGO_MANIFEST_DIR"))
        .with_envs(envs)
        .with_providers(|providers| {
            providers.add(SponsorsServiceProvider);
        })
        .refresh_database()
}

fn create() -> Application {
    configure(None, 4).create()
}

fn create_two_grid_slots() -> Application {
    configure(None, 2).create()
}

fn create_with_remote_feed() -> Application {
    configure(Some("https://www.kitze.io/api/sponsors"), 6).create()
}

fn create_with_insecure_feed() -> Application {
    configure(Some("http://www.kitze.io/api/sponsors"), 6).create()
}

fn create_with_oversize_grid_slots() -> Application {
    configure(None, 101).create()
}

#[test]
fn validates_urls_logos_house_paths_and_ref_param() {
    // Valid HTTPS URLs pass.
    assert!(validate_https_url("https://acme.dev/path?a=1").is_ok());

    // Non-HTTPS, javascript:, data:, and embedded credentials are rejected.
    assert!(validate_https_url("http://acme.dev").is_err());
    assert!(validate_https_url("javascript:alert(1)").is_err());
    assert!(validate_https_url("data:text/html,<script>alert(1)</script>").is_err());
    assert!(validate_https_url("https://user:pass@acme.dev").is_err());
    assert!(validate_https_url("").is_err());

    // Untrusted logo_url (paid bookings & remote feed) MUST be strictly https:// (H6).
    assert!(validate_logo_url("https://cdn.acme.dev/logo.webp").is_ok());
    assert!(validate_logo_url("/logout").is_err());
    assert!(validate_logo_url("/sponsors/tinkerer.png").is_err());
    assert!(validate_logo_url("/a/%2e%2e/b").is_err());
    assert!(validate_logo_url("//evil.com/logo.png").is_err());
    assert!(validate_logo_url("http://cdn.acme.dev/logo.png").is_err());
    assert!(validate_logo_url("javascript:alert(1)").is_err());

    // Trusted HouseSponsor logo URLs allow https:// OR safe root-relative asset paths without ?, #, .., %2e.
    assert!(validate_house_logo_url("https://cdn.acme.dev/logo.webp").is_ok());
    assert_eq!(
        validate_house_logo_url(" /sponsors/house.png ").unwrap(),
        "/sponsors/house.png"
    );
    assert!(validate_house_logo_url("//evil.com/logo.png").is_err());
    assert!(validate_house_logo_url("/sponsors/../secret.png").is_err());
    assert!(validate_house_logo_url("/a/%2e%2e/b").is_err());
    assert!(validate_house_logo_url("/a/%2E%2E/b").is_err());
    assert!(validate_house_logo_url("/sponsors/logo.png?confirm=1").is_err());
    assert!(validate_house_logo_url("/sponsors/logo.png#frag").is_err());
    assert!(validate_house_logo_url("/sponsors\\evil.png").is_err());

    // Trusted HouseSponsor link URLs allow https:// OR safe root-relative internal links like /advertise.
    assert_eq!(validate_house_url("/advertise").unwrap(), "/advertise");
    assert_eq!(
        validate_house_url("/advertise#pricing").unwrap(),
        "/advertise#pricing"
    );
    assert!(validate_house_url("//evil.com").is_err());
    assert!(validate_house_url("/a/../b").is_err());
    assert!(validate_house_url("/a/%2e%2e/b").is_err());
    assert!(validate_house_url("http://acme.dev").is_err());
    assert!(validate_house_url("javascript:alert(1)").is_err());

    // with_ref_param appends cleanly without clobbering existing query parameters or fragments,
    // preserves an existing ref parameter, and leaves root-relative links untouched.
    assert_eq!(
        with_ref_param("https://acme.dev/launch", "example.dev"),
        "https://acme.dev/launch?ref=example.dev"
    );
    assert_eq!(
        with_ref_param(
            "https://acme.dev/launch?utm_source=x&plan=pro#pricing",
            "example.dev"
        ),
        "https://acme.dev/launch?utm_source=x&plan=pro&ref=example.dev#pricing"
    );
    assert_eq!(
        with_ref_param("https://acme.dev/?ref=existing&foo=bar", "example.dev"),
        "https://acme.dev/?ref=existing&foo=bar"
    );
    assert_eq!(with_ref_param("/advertise", "example.dev"), "/advertise");
    assert_eq!(
        with_ref_param("http://insecure.example.com", "example.dev"),
        "http://insecure.example.com"
    );
}

#[test]
fn daily_weighted_score_stays_strictly_negative_and_finite() {
    // Verify extreme IEEE-754 edge cases of the 52-bit mapping used by daily_weighted_score.
    for raw in [0u64, 1, (1u64 << 63), u64::MAX - 1, u64::MAX] {
        let u = (((raw >> 12) as f64) + 0.5) / ((1u64 << 52) as f64);
        assert!(
            u > 0.0 && u < 1.0,
            "u={u} must be strictly in (0, 1) for raw={raw}"
        );
        let ln_u = u.ln();
        assert!(ln_u.is_finite() && ln_u < 0.0);
    }

    for day in 20_000..20_050 {
        for weight in [1, 5, 50, 100] {
            let (score, _raw) = daily_weighted_score(day, "sponsor:alpha", weight);
            assert!(score.is_finite() && score < 0.0);
        }
    }

    // SponsorsConfig::new() constructs a valid default config and rejects invalid direct values.
    let mut cfg = SponsorsConfig::new();
    assert!(SponsorService::new(cfg.clone()).is_ok());
    cfg.max_grid_slots = 101;
    assert!(matches!(
        SponsorService::new(cfg),
        Err(SponsorsError::InvalidConfig(_))
    ));
}

#[laravel::test(app = create)]
async fn spotlight_fifo_queue_order_binding_replay_and_readonly_active_slots(
    app: Application,
) -> laravel::Result<()> {
    app.travel_to(Timestamp::from_second(BASE_TS).unwrap());
    let sponsors = app.resolve::<SponsorService>().await;

    let initial_avail = sponsors.spotlight_availability().await?;
    assert!(!initial_avail.lifetime_taken);
    assert_eq!(initial_avail.next_free_at, None);
    assert_eq!(initial_avail.queued_count, 0);

    // Book two 30-day spotlight runs with expected_amount_cents and https:// logos.
    let mut b1_req = CreateSponsorBooking::new(
        SponsorPlacement::Spotlight,
        SponsorDuration::Month,
        "First Spotlight",
        "Ships fast in Rust",
        "https://first.example.com?campaign=spring",
    );
    b1_req.logo_url = Some("https://cdn.first.example.com/logo.png".into());
    b1_req.owner_user_id = Some("user_1".into());
    b1_req.owner_email = Some("founder@first.example.com".into());
    b1_req.expected_amount_cents = Some(24_900);
    let b1 = sponsors.create_pending_booking(b1_req).await?;
    assert_eq!(b1.status, "pending");
    assert_eq!(b1.expected_amount_cents, Some(24_900));
    assert_eq!(b1.paid_amount_cents, None);

    // attach_checkout_id is idempotent for the same ID, rejects overwriting with a different ID.
    sponsors
        .attach_checkout_id(&b1.external_id, "chk_spot_1")
        .await?;
    sponsors
        .attach_checkout_id(&b1.external_id, "chk_spot_1")
        .await?;
    assert!(matches!(
        sponsors
            .attach_checkout_id(&b1.external_id, "chk_spot_overwrite")
            .await,
        Err(SponsorsError::Conflict(_))
    ));
    assert_eq!(
        sponsors
            .find_by_checkout_id("chk_spot_1")
            .await?
            .unwrap()
            .external_id,
        b1.external_id
    );

    let mut b2_req = CreateSponsorBooking::new(
        SponsorPlacement::Spotlight,
        SponsorDuration::Month,
        "Second Spotlight",
        "Queued right behind First",
        "https://second.example.com",
    );
    b2_req.expected_amount_cents = Some(24_900);
    let b2 = sponsors.create_pending_booking(b2_req).await?;

    // Underpayment MUST be rejected (H3).
    assert!(matches!(
        sponsors
            .activate_paid(&b1.external_id, "ord_underpaid", 100)
            .await,
        Err(SponsorsError::Underpayment {
            expected_cents: 24_900,
            paid_cents: 100
        })
    ));

    // Activate first spotlight -> runs [BASE_TS, BASE_TS + 30d).
    let a1 = sponsors
        .activate_paid(&b1.external_id, "ord_spot_1", 24_900)
        .await?;
    assert_eq!(a1.status, "active");
    assert_eq!(a1.starts_at, Some(BASE_TS));
    assert_eq!(a1.ends_at, Some(BASE_TS + 30 * DAY_SECS));
    assert_eq!(a1.polar_order_id.as_deref(), Some("ord_spot_1"));
    assert_eq!(a1.paid_amount_cents, Some(24_900));
    assert_eq!(a1.parsed_duration(), Ok(SponsorDuration::Month));

    // attach_checkout_id MUST reject already-active bookings.
    assert!(matches!(
        sponsors
            .attach_checkout_id(&b1.external_id, "chk_spot_1")
            .await,
        Err(SponsorsError::Conflict(_))
    ));

    // Replaying exact (b1, ord_spot_1, 24_900) after time moves is strictly idempotent.
    app.travel_to(Timestamp::from_second(BASE_TS + 3 * DAY_SECS).unwrap());
    let replay_exact = sponsors
        .activate_paid(&b1.external_id, "ord_spot_1", 24_900)
        .await?;
    assert_eq!(replay_exact.external_id, a1.external_id);
    assert_eq!(replay_exact.starts_at, Some(BASE_TS));
    assert_eq!(replay_exact.ends_at, Some(BASE_TS + 30 * DAY_SECS));

    // Replaying ord_spot_1 against a DIFFERENT booking (b2) MUST fail with Conflict (H3)!
    assert!(matches!(
        sponsors
            .activate_paid(&b2.external_id, "ord_spot_1", 24_900)
            .await,
        Err(SponsorsError::Conflict(_))
    ));

    // Replaying b1 with a DIFFERENT order ID MUST fail with Conflict (H3)!
    assert!(matches!(
        sponsors
            .activate_paid(&b1.external_id, "ord_different", 24_900)
            .await,
        Err(SponsorsError::Conflict(_))
    ));

    // Replaying b1 with the same order ID but mismatched amount MUST fail with Conflict (H3)!
    assert!(matches!(
        sponsors
            .activate_paid(&b1.external_id, "ord_spot_1", 99_999)
            .await,
        Err(SponsorsError::Conflict(_))
    ));

    // Activate second spotlight -> queues FIFO at [BASE_TS + 30d, BASE_TS + 60d).
    let a2 = sponsors
        .activate_paid(&b2.external_id, "ord_spot_2", 24_900)
        .await?;
    assert_eq!(a2.starts_at, Some(BASE_TS + 30 * DAY_SECS));
    assert_eq!(a2.ends_at, Some(BASE_TS + 60 * DAY_SECS));

    let avail = sponsors.spotlight_availability().await?;
    assert!(!avail.lifetime_taken);
    assert_eq!(avail.next_free_at, Some(BASE_TS + 60 * DAY_SECS));
    assert_eq!(avail.queued_count, 2);

    // At day +3, only First Spotlight is live.
    let slots_day3 = sponsors.active_slots(&[]).await?;
    let live_spot = slots_day3.spotlight.expect("first spotlight active");
    assert_eq!(live_spot.id, b1.external_id);
    assert_eq!(
        live_spot.url,
        "https://first.example.com/?campaign=spring&ref=example.dev"
    );
    assert!(!live_spot.is_house);

    // Travel to day +31: active_slots is strictly READ-ONLY! It switches cleanly to b2
    // without mutating b1's status in the DB.
    app.travel_to(Timestamp::from_second(BASE_TS + 31 * DAY_SECS).unwrap());
    let slots_day31 = sponsors.active_slots(&[]).await?;
    let next_spot = slots_day31.spotlight.expect("second spotlight active");
    assert_eq!(next_spot.id, b2.external_id);

    let first_before_job = sponsors
        .find_by_external_id(&b1.external_id)
        .await?
        .unwrap();
    assert_eq!(
        first_before_job.parsed_status(),
        Some(SponsorStatus::Active),
        "active_slots must be strictly read-only and never write to DB"
    );

    // Explicit scheduled job expire_ended retires b1.
    assert_eq!(sponsors.expire_ended().await?, 1);
    let first_after_job = sponsors
        .find_by_external_id(&b1.external_id)
        .await?
        .unwrap();
    assert_eq!(
        first_after_job.parsed_status(),
        Some(SponsorStatus::Expired)
    );

    // Replaying (b1, ord_spot_1, 24_900) after expiry returns the expired row without reopening it.
    let replay_expired = sponsors
        .activate_paid(&b1.external_id, "ord_spot_1", 24_900)
        .await?;
    assert_eq!(replay_expired.parsed_status(), Some(SponsorStatus::Expired));

    // Travel to day +61: expire_ended retires Second.
    app.travel_to(Timestamp::from_second(BASE_TS + 61 * DAY_SECS).unwrap());
    assert_eq!(sponsors.expire_ended().await?, 1);
    assert_eq!(sponsors.active_slots(&[]).await?.spotlight, None);

    Ok(())
}

#[laravel::test(app = create)]
async fn concurrent_activations_serialize_spotlights_and_dedup_webhooks(
    app: Application,
) -> laravel::Result<()> {
    app.travel_to(Timestamp::from_second(BASE_TS).unwrap());
    let sponsors = app.resolve::<SponsorService>().await;

    let s1 = sponsors
        .create_pending_booking(CreateSponsorBooking::new(
            SponsorPlacement::Spotlight,
            SponsorDuration::Month,
            "Concurrent Spot 1",
            "First concurrent",
            "https://c1.example.com",
        ))
        .await?;
    let s2 = sponsors
        .create_pending_booking(CreateSponsorBooking::new(
            SponsorPlacement::Spotlight,
            SponsorDuration::Month,
            "Concurrent Spot 2",
            "Second concurrent",
            "https://c2.example.com",
        ))
        .await?;

    // Concurrently activate two distinct spotlights.
    let (r1, r2) = tokio::join!(
        sponsors.activate_paid(&s1.external_id, "ord_conc_1", 24_900),
        sponsors.activate_paid(&s2.external_id, "ord_conc_2", 24_900),
    );
    let a1 = r1?;
    let a2 = r2?;
    let mut windows = [
        (a1.starts_at.unwrap(), a1.ends_at.unwrap()),
        (a2.starts_at.unwrap(), a2.ends_at.unwrap()),
    ];
    windows.sort_by_key(|w| w.0);
    assert_eq!(windows[0], (BASE_TS, BASE_TS + 30 * DAY_SECS));
    assert_eq!(
        windows[1],
        (BASE_TS + 30 * DAY_SECS, BASE_TS + 60 * DAY_SECS),
        "concurrent spotlights must never overlap"
    );

    // Concurrent identical webhook deliveries for the same booking MUST both return Ok.
    let dup = sponsors
        .create_pending_booking(CreateSponsorBooking::new(
            SponsorPlacement::Grid,
            SponsorDuration::Month,
            "Webhook Race",
            "Delivered twice concurrently",
            "https://dup.example.com",
        ))
        .await?;
    let (d1, d2) = tokio::join!(
        sponsors.activate_paid(&dup.external_id, "ord_dup_race", 9_900),
        sponsors.activate_paid(&dup.external_id, "ord_dup_race", 9_900),
    );
    let d1 = d1?;
    let d2 = d2?;
    assert_eq!(d1.external_id, d2.external_id);
    assert_eq!(d1.starts_at, d2.starts_at);
    assert_eq!(d1.ends_at, d2.ends_at);
    assert_eq!(d1.polar_order_id.as_deref(), Some("ord_dup_race"));

    // Concurrent lifetime spotlight activations: exactly one wins, the other gets RefundRequired.
    let l1 = sponsors
        .create_pending_booking(CreateSponsorBooking::new(
            SponsorPlacement::Spotlight,
            SponsorDuration::Lifetime,
            "Lifetime Race A",
            "Race A",
            "https://la.example.com",
        ))
        .await?;
    let l2 = sponsors
        .create_pending_booking(CreateSponsorBooking::new(
            SponsorPlacement::Spotlight,
            SponsorDuration::Lifetime,
            "Lifetime Race B",
            "Race B",
            "https://lb.example.com",
        ))
        .await?;
    let (lr1, lr2) = tokio::join!(
        sponsors.activate_paid(&l1.external_id, "ord_life_a", 349_900),
        sponsors.activate_paid(&l2.external_id, "ord_life_b", 349_900),
    );
    let (winner, loser_id) = match (lr1, lr2) {
        (Ok(w), Err(SponsorsError::RefundRequired(_))) => (w, l2.external_id),
        (Err(SponsorsError::RefundRequired(_)), Ok(w)) => (w, l1.external_id),
        other => panic!("expected one winner and one RefundRequired, got: {other:?}"),
    };
    assert_eq!(winner.parsed_status(), Some(SponsorStatus::Active));
    assert!(winner.is_lifetime());
    assert_eq!(winner.starts_at, Some(BASE_TS + 60 * DAY_SECS));
    assert_eq!(winner.ends_at, None);

    let loser = sponsors.find_by_external_id(&loser_id).await?.unwrap();
    assert_eq!(loser.parsed_status(), Some(SponsorStatus::RefundRequired));

    Ok(())
}

#[laravel::test(app = create)]
async fn lifetime_spotlight_blocks_creation_and_marks_post_payment_race_refund_required(
    app: Application,
) -> laravel::Result<()> {
    app.travel_to(Timestamp::from_second(BASE_TS).unwrap());
    let sponsors = app.resolve::<SponsorService>().await;

    // Three pending bookings created before the lifetime completes checkout.
    let lifetime = sponsors
        .create_pending_booking(CreateSponsorBooking::new(
            SponsorPlacement::Spotlight,
            SponsorDuration::Lifetime,
            "Forever Co",
            "Owns the header forever",
            "https://forever.example.com",
        ))
        .await?;
    let late_paid = sponsors
        .create_pending_booking(CreateSponsorBooking::new(
            SponsorPlacement::Spotlight,
            SponsorDuration::Month,
            "Latecomer Paid",
            "Paid during race",
            "https://latecomer.example.com",
        ))
        .await?;
    let late_comp = sponsors
        .create_pending_booking(CreateSponsorBooking::new(
            SponsorPlacement::Spotlight,
            SponsorDuration::Month,
            "Latecomer Comp",
            "Complimentary attempt",
            "https://comp.example.com",
        ))
        .await?;

    let active_lifetime = sponsors
        .activate_paid(&lifetime.external_id, "ord_life_1", 349_900)
        .await?;
    assert_eq!(active_lifetime.starts_at, Some(BASE_TS));
    assert_eq!(active_lifetime.ends_at, None);
    assert!(active_lifetime.is_lifetime());

    let avail = sponsors.spotlight_availability().await?;
    assert!(avail.lifetime_taken);
    assert_eq!(avail.next_free_at, None);
    assert_eq!(avail.queued_count, 1);

    // Creating a NEW pending spotlight fails immediately before checkout (H4).
    let create_err = sponsors
        .create_pending_booking(CreateSponsorBooking::new(
            SponsorPlacement::Spotlight,
            SponsorDuration::Month,
            "Blocked At Creation",
            "Should fail before payment",
            "https://blocked.example.com",
        ))
        .await
        .expect_err("lifetime taken should fail at create_pending_booking");
    assert!(matches!(create_err, SponsorsError::SpotlightLifetimeTaken));

    // Activating the pre-existing paid booking marks it refund_required and returns RefundRequired!
    let paid_err = sponsors
        .activate_paid(&late_paid.external_id, "ord_late_1", 24_900)
        .await
        .expect_err("post-payment lifetime conflict must return RefundRequired");
    assert!(matches!(paid_err, SponsorsError::RefundRequired(_)));
    let late_row = sponsors
        .find_by_external_id(&late_paid.external_id)
        .await?
        .unwrap();
    assert_eq!(
        late_row.parsed_status(),
        Some(SponsorStatus::RefundRequired)
    );
    assert_eq!(late_row.polar_order_id.as_deref(), Some("ord_late_1"));
    assert_eq!(late_row.paid_amount_cents, Some(24_900));

    // Replaying the same webhook for the refund_required booking continues returning RefundRequired.
    assert!(matches!(
        sponsors
            .activate_paid(&late_paid.external_id, "ord_late_1", 24_900)
            .await,
        Err(SponsorsError::RefundRequired(_))
    ));

    // Complimentary spotlight activation fails with SpotlightLifetimeTaken (stays pending).
    assert!(matches!(
        sponsors
            .activate_complimentary(&late_comp.external_id)
            .await,
        Err(SponsorsError::SpotlightLifetimeTaken)
    ));

    // Grid bookings are unaffected by spotlight lifetime lock.
    let grid = sponsors
        .create_pending_booking(CreateSponsorBooking::new(
            SponsorPlacement::Grid,
            SponsorDuration::Quarter,
            "Grid Co",
            "Runs in the grid",
            "https://grid.example.com",
        ))
        .await?;
    let active_grid = sponsors
        .activate_paid(&grid.external_id, "ord_grid_1", 29_900)
        .await?;
    assert_eq!(active_grid.starts_at, Some(BASE_TS));
    assert_eq!(active_grid.ends_at, Some(BASE_TS + 90 * DAY_SECS));

    // Years later, the lifetime spotlight is never expired by expire_ended.
    app.travel_to(Timestamp::from_second(BASE_TS + 1000 * DAY_SECS).unwrap());
    assert_eq!(sponsors.expire_ended().await?, 1);
    let still_live = sponsors.active_slots(&[]).await?;
    assert_eq!(still_live.spotlight.unwrap().id, lifetime.external_id);

    Ok(())
}

#[laravel::test(app = create_two_grid_slots)]
async fn grid_capacity_enforced_on_create_and_activation_with_refund_required(
    app: Application,
) -> laravel::Result<()> {
    app.travel_to(Timestamp::from_second(BASE_TS).unwrap());
    let sponsors = app.resolve::<SponsorService>().await;

    let avail0 = sponsors.grid_availability().await?;
    assert_eq!(avail0.active_count, 0);
    assert_eq!(avail0.max_slots, 2);
    assert_eq!(avail0.remaining_slots, 2);
    assert!(!avail0.is_full);

    // Three pending grid checkouts created while capacity is open.
    let g1 = sponsors
        .create_pending_booking(CreateSponsorBooking::new(
            SponsorPlacement::Grid,
            SponsorDuration::Month,
            "Grid 1",
            "First grid",
            "https://g1.example.com",
        ))
        .await?;
    let g2 = sponsors
        .create_pending_booking(CreateSponsorBooking::new(
            SponsorPlacement::Grid,
            SponsorDuration::Month,
            "Grid 2",
            "Second grid",
            "https://g2.example.com",
        ))
        .await?;
    let g3 = sponsors
        .create_pending_booking(CreateSponsorBooking::new(
            SponsorPlacement::Grid,
            SponsorDuration::Month,
            "Grid 3",
            "Overflow grid",
            "https://g3.example.com",
        ))
        .await?;

    sponsors
        .activate_paid(&g1.external_id, "ord_g1", 9_900)
        .await?;
    sponsors
        .activate_paid(&g2.external_id, "ord_g2", 9_900)
        .await?;

    let avail_full = sponsors.grid_availability().await?;
    assert_eq!(avail_full.active_count, 2);
    assert_eq!(avail_full.remaining_slots, 0);
    assert!(avail_full.is_full);

    // Creating a new grid booking while full is rejected immediately (H5).
    assert!(matches!(
        sponsors
            .create_pending_booking(CreateSponsorBooking::new(
                SponsorPlacement::Grid,
                SponsorDuration::Month,
                "Grid 4",
                "Rejected at create",
                "https://g4.example.com",
            ))
            .await,
        Err(SponsorsError::GridCapacityFull)
    ));

    // Post-payment activation of g3 marks it refund_required and returns RefundRequired!
    assert!(matches!(
        sponsors
            .activate_paid(&g3.external_id, "ord_g3", 9_900)
            .await,
        Err(SponsorsError::RefundRequired(_))
    ));
    let g3_after = sponsors
        .find_by_external_id(&g3.external_id)
        .await?
        .unwrap();
    assert_eq!(
        g3_after.parsed_status(),
        Some(SponsorStatus::RefundRequired)
    );

    // Canceling g1 frees a slot so a new grid booking can proceed.
    sponsors.cancel_booking(&g1.external_id).await?;
    let avail_freed = sponsors.grid_availability().await?;
    assert_eq!(avail_freed.active_count, 1);
    assert_eq!(avail_freed.remaining_slots, 1);
    assert!(!avail_freed.is_full);

    Ok(())
}

#[laravel::test(app = create)]
async fn explicit_lifecycle_transitions_and_stale_pending_pruning(
    app: Application,
) -> laravel::Result<()> {
    app.travel_to(Timestamp::from_second(BASE_TS).unwrap());
    let sponsors = app.resolve::<SponsorService>().await;

    let b_reject = sponsors
        .create_pending_booking(CreateSponsorBooking::new(
            SponsorPlacement::Grid,
            SponsorDuration::Month,
            "Reject Me",
            "Moderation reject",
            "https://reject.example.com",
        ))
        .await?;
    let rejected = sponsors.reject_pending(&b_reject.external_id).await?;
    assert_eq!(rejected.parsed_status(), Some(SponsorStatus::Rejected));

    // Rejected booking cannot be activated, canceled, or rejected again.
    assert!(matches!(
        sponsors.activate_complimentary(&b_reject.external_id).await,
        Err(SponsorsError::Conflict(_))
    ));
    assert!(matches!(
        sponsors.cancel_booking(&b_reject.external_id).await,
        Err(SponsorsError::Conflict(_))
    ));
    assert!(matches!(
        sponsors.reject_pending(&b_reject.external_id).await,
        Err(SponsorsError::Conflict(_))
    ));

    // Active booking cannot be rejected, CAN be canceled, then cannot be reactivated.
    let b_active = sponsors
        .create_pending_booking(CreateSponsorBooking::new(
            SponsorPlacement::Grid,
            SponsorDuration::Month,
            "Active Cancel",
            "Canceled mid-run",
            "https://cancel.example.com",
        ))
        .await?;
    sponsors
        .activate_complimentary(&b_active.external_id)
        .await?;
    assert!(matches!(
        sponsors.reject_pending(&b_active.external_id).await,
        Err(SponsorsError::Conflict(_))
    ));
    let canceled = sponsors.cancel_booking(&b_active.external_id).await?;
    assert_eq!(canceled.parsed_status(), Some(SponsorStatus::Canceled));
    assert!(matches!(
        sponsors
            .activate_paid(&b_active.external_id, "ord_late", 9_900)
            .await,
        Err(SponsorsError::Conflict(_))
    ));

    // mark_refund_required works on pending/active and is idempotent on refund_required.
    let b_refund = sponsors
        .create_pending_booking(CreateSponsorBooking::new(
            SponsorPlacement::Grid,
            SponsorDuration::Month,
            "Manual Refund",
            "Ops refund flag",
            "https://refund.example.com",
        ))
        .await?;
    let rr1 = sponsors.mark_refund_required(&b_refund.external_id).await?;
    assert_eq!(rr1.parsed_status(), Some(SponsorStatus::RefundRequired));
    let rr2 = sponsors.mark_refund_required(&b_refund.external_id).await?;
    assert_eq!(rr2.parsed_status(), Some(SponsorStatus::RefundRequired));

    // prune_stale_pending expires abandoned checkouts older than cutoff while keeping fresh ones.
    let b_stale = sponsors
        .create_pending_booking(CreateSponsorBooking::new(
            SponsorPlacement::Grid,
            SponsorDuration::Month,
            "Abandoned Checkout",
            "Never paid",
            "https://stale.example.com",
        ))
        .await?;

    app.travel_to(Timestamp::from_second(BASE_TS + 7200).unwrap());
    let b_fresh = sponsors
        .create_pending_booking(CreateSponsorBooking::new(
            SponsorPlacement::Grid,
            SponsorDuration::Month,
            "Fresh Checkout",
            "Just created",
            "https://fresh.example.com",
        ))
        .await?;

    let pruned = sponsors.prune_stale_pending(3600).await?;
    assert_eq!(pruned, 1);
    assert_eq!(
        sponsors
            .find_by_external_id(&b_stale.external_id)
            .await?
            .unwrap()
            .parsed_status(),
        Some(SponsorStatus::Expired)
    );
    assert_eq!(
        sponsors
            .find_by_external_id(&b_fresh.external_id)
            .await?
            .unwrap()
            .parsed_status(),
        Some(SponsorStatus::Pending)
    );

    Ok(())
}

#[laravel::test(app = create)]
async fn activate_paid_in_joins_caller_transaction(app: Application) -> laravel::Result<()> {
    app.travel_to(Timestamp::from_second(BASE_TS).unwrap());
    let sponsors = app.resolve::<SponsorService>().await;

    let b = sponsors
        .create_pending_booking(CreateSponsorBooking::new(
            SponsorPlacement::Spotlight,
            SponsorDuration::Week,
            "Tx Joined",
            "Joins caller transaction",
            "https://tx.example.com",
        ))
        .await?;

    // If the caller's transaction rolls back, activation is rolled back too.
    let ext = b.external_id.clone();
    let rollback_res: laravel::Result<()> = db::transaction(async |tx| {
        let activated = sponsors
            .activate_paid_in(tx, &ext, "ord_tx_1", 9_900)
            .await
            .map_err(laravel::Error::from)?;
        assert_eq!(activated.parsed_status(), Some(SponsorStatus::Active));
        Err(laravel::Error::msg("intentional rollback"))
    })
    .await;
    assert!(rollback_res.is_err());

    let after_rollback = sponsors.find_by_external_id(&b.external_id).await?.unwrap();
    assert_eq!(after_rollback.parsed_status(), Some(SponsorStatus::Pending));

    // When the caller's transaction commits, activation commits cleanly.
    let ext = b.external_id.clone();
    db::transaction(async |tx| {
        sponsors
            .activate_paid_in(tx, &ext, "ord_tx_1", 9_900)
            .await
            .map_err(laravel::Error::from)?;
        Ok(())
    })
    .await?;

    let after_commit = sponsors.find_by_external_id(&b.external_id).await?.unwrap();
    assert_eq!(after_commit.parsed_status(), Some(SponsorStatus::Active));
    Ok(())
}

#[laravel::test(app = create)]
async fn deterministic_daily_grid_shuffle_fixed_set_and_house_canonicalization(
    app: Application,
) -> laravel::Result<()> {
    // Activate 4 paid grid sponsors at BASE_TS for 60 days so the active set is 100% FIXED
    // across all 30 test days (day_offset 1..=30).
    app.travel_to(Timestamp::from_second(BASE_TS).unwrap());
    let sponsors = app.resolve::<SponsorService>().await;

    for (idx, weight) in [(1, 1), (2, 1), (3, 1), (4, 20)] {
        let mut req = CreateSponsorBooking::new(
            SponsorPlacement::Grid,
            SponsorDuration::Custom(60),
            format!("Paid Grid {idx}"),
            "Paid placement",
            format!("https://paid-{idx}.example.com"),
        );
        req.external_id = Some(format!("paid_grid_{idx}"));
        req.weight = weight;
        let pending = sponsors.create_pending_booking(req).await?;
        sponsors
            .activate_complimentary(&pending.external_id)
            .await?;
    }

    // Same UTC day (different hours) produces the EXACT same ordering.
    app.travel_to(Timestamp::from_second(BASE_TS + DAY_SECS + 3600).unwrap());
    let morning = sponsors.active_slots(&[]).await?;
    app.travel_to(Timestamp::from_second(BASE_TS + DAY_SECS + 14 * 3600).unwrap());
    let evening = sponsors.active_slots(&[]).await?;
    assert_eq!(morning, evening);
    assert_eq!(morning.grid.len(), 4);

    // Across 30 UTC days with a FIXED set of 4 active sponsors, order rotates AND higher weight wins #1 most often.
    let mut seen_orders: HashSet<Vec<String>> = HashSet::new();
    let mut heavy_first_days = 0usize;
    let mut light_first_days = 0usize;
    for day_offset in 1..=30 {
        app.travel_to(Timestamp::from_second(BASE_TS + day_offset * DAY_SECS + 60).unwrap());
        let snapshot = sponsors.active_slots(&[]).await?;
        let ids: Vec<String> = snapshot.grid.into_iter().map(|s| s.id).collect();
        assert_eq!(ids.len(), 4, "fixed active set must stay 4 on every day");
        if ids[0] == "paid_grid_4" {
            heavy_first_days += 1;
        }
        if ids[0] == "paid_grid_1" {
            light_first_days += 1;
        }
        seen_orders.insert(ids);
    }
    assert!(
        seen_orders.len() > 1,
        "daily shuffle should rotate order across UTC days for a fixed sponsor set"
    );
    assert!(
        heavy_first_days > light_first_days,
        "weight-20 sponsor ({heavy_first_days}) should rank #1 more often than weight-1 ({light_first_days})"
    );

    // Cancel paid grid sponsors to test house fallback canonicalization, internal links, and deduplication.
    for idx in 1..=4 {
        sponsors.cancel_booking(&format!("paid_grid_{idx}")).await?;
    }

    let mut internal_house = HouseSponsor::spotlight(
        "house:advertise",
        "  Advertise Here  ",
        "Promote your product",
        "  /advertise  ",
    );
    internal_house.logo_url = Some("  /sponsors/house.png  ".into());

    let mut canonical_house = HouseSponsor::grid(
        "house:canonical",
        "Canonical Co",
        "Untrimmed URL",
        "  https://CANONICAL.example.com  ",
    );
    canonical_house.logo_url = Some("  https://CDN.example.com/logo.png  ".into());

    let duplicate_house = HouseSponsor::grid(
        "house:canonical",
        "Duplicate Should Be Ignored",
        "Dup",
        "https://dup.example.com",
    );

    let mut bad_logo_house = HouseSponsor::grid(
        "house:badlogo",
        "Bad Logo",
        "Traversal logo",
        "https://bad.example.com",
    );
    bad_logo_house.logo_url = Some("/a/%2e%2e/logout".into());

    let slots = sponsors
        .active_slots(&[
            internal_house,
            canonical_house,
            duplicate_house,
            bad_logo_house,
        ])
        .await?;

    let spot = slots.spotlight.expect("internal house spotlight");
    assert_eq!(spot.id, "house:advertise");
    assert_eq!(spot.name, "Advertise Here");
    assert_eq!(spot.url, "/advertise"); // root-relative internal link preserved cleanly without ?ref=
    assert_eq!(spot.logo_url.as_deref(), Some("/sponsors/house.png"));

    assert_eq!(
        slots.grid.len(),
        1,
        "duplicate and bad-logo house entries must be filtered"
    );
    assert_eq!(slots.grid[0].id, "house:canonical");
    assert_eq!(
        slots.grid[0].url,
        "https://canonical.example.com/?ref=example.dev"
    );
    assert_eq!(
        slots.grid[0].logo_url.as_deref(),
        Some("https://cdn.example.com/logo.png")
    );

    Ok(())
}

#[laravel::test(app = create)]
async fn rejects_unsafe_booking_inputs_and_invalid_external_ids(
    app: Application,
) -> laravel::Result<()> {
    let sponsors = app.resolve::<SponsorService>().await;

    // javascript: URL
    assert!(matches!(
        sponsors
            .create_pending_booking(CreateSponsorBooking::new(
                SponsorPlacement::Grid,
                SponsorDuration::Month,
                "Evil",
                "Bad link",
                "javascript:alert(1)",
            ))
            .await,
        Err(SponsorsError::InvalidInput(_))
    ));

    // http:// URL
    assert!(matches!(
        sponsors
            .create_pending_booking(CreateSponsorBooking::new(
                SponsorPlacement::Grid,
                SponsorDuration::Month,
                "Insecure",
                "No TLS",
                "http://example.com",
            ))
            .await,
        Err(SponsorsError::InvalidInput(_))
    ));

    // Relative logo_url (/logout and /a/%2e%2e/b) MUST be rejected on paid bookings (H6).
    for unsafe_logo in [
        "/logout",
        "/sponsors/first.png",
        "/a/%2e%2e/b",
        "//evil.com/x.png",
    ] {
        let mut req = CreateSponsorBooking::new(
            SponsorPlacement::Grid,
            SponsorDuration::Month,
            "Bad Logo",
            "Same-origin CSRF attempt",
            "https://example.com",
        );
        req.logo_url = Some(unsafe_logo.into());
        assert!(
            matches!(
                sponsors.create_pending_booking(req).await,
                Err(SponsorsError::InvalidInput(_))
            ),
            "expected InvalidInput for paid booking logo_url '{unsafe_logo}'"
        );
    }

    // Invalid external_id characters (strict [A-Za-z0-9_.:-], no whitespace or HTML/path chars).
    for bad_ext in ["bad/id", "<script>", " spaced ", "id'quote", "id%20"] {
        let mut req = CreateSponsorBooking::new(
            SponsorPlacement::Grid,
            SponsorDuration::Month,
            "Bad Ext",
            "Invalid ID",
            "https://example.com",
        );
        req.external_id = Some(bad_ext.into());
        assert!(
            matches!(
                sponsors.create_pending_booking(req).await,
                Err(SponsorsError::InvalidInput(_))
            ),
            "expected InvalidInput for external_id '{bad_ext}'"
        );
    }

    // Bidi / zero-width chars rejected in name.
    assert!(matches!(
        sponsors
            .create_pending_booking(CreateSponsorBooking::new(
                SponsorPlacement::Grid,
                SponsorDuration::Month,
                "Sneaky\u{202E}Name",
                "Bidi override",
                "https://example.com",
            ))
            .await,
        Err(SponsorsError::InvalidInput(_))
    ));

    // Weight out of 1..=100
    let mut bad_weight = CreateSponsorBooking::new(
        SponsorPlacement::Grid,
        SponsorDuration::Month,
        "Heavy",
        "Out of bounds",
        "https://example.com",
    );
    bad_weight.weight = 101;
    assert!(matches!(
        sponsors.create_pending_booking(bad_weight).await,
        Err(SponsorsError::InvalidInput(_))
    ));

    // Negative expected_amount_cents
    let mut bad_amount = CreateSponsorBooking::new(
        SponsorPlacement::Grid,
        SponsorDuration::Month,
        "Negative",
        "Bad price",
        "https://example.com",
    );
    bad_amount.expected_amount_cents = Some(-1);
    assert!(matches!(
        sponsors.create_pending_booking(bad_amount).await,
        Err(SponsorsError::InvalidInput(_))
    ));

    Ok(())
}

#[laravel::test(app = create_with_remote_feed)]
async fn remote_feed_recovers_per_item_caches_untagged_and_handles_cache_errors(
    app: Application,
) -> laravel::Result<()> {
    let sponsors = app.resolve::<SponsorService>().await;

    // Seed a corrupt value under the cache key to verify cache decode failure falls back cleanly!
    let cache_key = format!(
        "sponsors:remote_feed:v2:{}",
        hex::encode(Sha256::digest(b"https://www.kitze.io/api/sponsors"))
    );
    cache::put(
        &cache_key,
        &"not-a-vec-of-sponsors",
        Duration::from_secs(60),
    )
    .await?;

    let http = client::fake().with(
        "https://www.kitze.io/api/sponsors",
        client::response().json(json!({
            "sponsors": [
                {
                    "id": "kitze:sotto",
                    "name": "Sotto",
                    "description": "Local AI dictation for macOS",
                    "href": "https://sotto.to?utm_source=kitze",
                    "imageUrl": "https://www.kitze.io/sotto.png",
                    "weight": 5
                },
                {
                    "malformed": 12345,
                    "missing_name_and_url": true
                },
                "totally-not-an-object",
                {
                    "id": "kitze:relative-logo",
                    "name": "Relative Logo Dropped",
                    "description": "Valid URL but unsafe relative logo must be dropped",
                    "href": "https://safe.example.com",
                    "imageUrl": "/logout"
                },
                {
                    "id": "kitze:unknown-placement",
                    "name": "Bad Placement",
                    "description": "Unknown placement must not broaden to spotlight",
                    "href": "https://bad-place.example.com",
                    "placement": "sidebar"
                },
                {
                    "id": "evil:xss",
                    "name": "XSS",
                    "description": "Should be filtered out",
                    "href": "javascript:alert(1)"
                }
            ]
        })),
    );

    let first = sponsors.fetch_remote_feed().await?;
    assert_eq!(
        first.len(),
        2,
        "valid items survive alongside malformed entries"
    );

    assert_eq!(first[0].id, "kitze:sotto");
    // Feed items are cached & returned UNTAGGED; ref_tag is applied at render time in active_slots.
    assert_eq!(first[0].url, "https://sotto.to/?utm_source=kitze");
    assert_eq!(
        first[0].logo_url.as_deref(),
        Some("https://www.kitze.io/sotto.png")
    );
    assert_eq!(first[0].weight, 5);

    assert_eq!(first[1].id, "kitze:relative-logo");
    assert_eq!(
        first[1].logo_url, None,
        "relative /logout logo must be dropped"
    );

    // Second call serves from cache without hitting the HTTP client again.
    let second = sponsors.fetch_remote_feed().await?;
    assert_eq!(first, second);
    http.assert_sent_count(1);

    // Converting to HouseSponsor and rendering via active_slots applies SPONSORS_REF_TAG at view time!
    let house: Vec<HouseSponsor> = first.iter().map(|r| r.to_house_sponsor()).collect();
    let slots = sponsors.active_slots(&house).await?;
    let all_urls: Vec<String> = slots
        .spotlight
        .iter()
        .chain(slots.grid.iter())
        .map(|v| v.url.clone())
        .collect();
    assert!(
        all_urls
            .iter()
            .any(|u| u == "https://sotto.to/?utm_source=kitze&ref=example.dev")
    );

    Ok(())
}

#[laravel::test(app = create_with_remote_feed)]
async fn remote_feed_enforces_body_and_item_caps(app: Application) -> laravel::Result<()> {
    let sponsors = app.resolve::<SponsorService>().await;

    // 1. Feed with 120 items is capped to 100.
    let items: Vec<_> = (0..120)
        .map(|i| {
            json!({
                "id": format!("item:{i}"),
                "name": format!("Item {i}"),
                "description": "Bulk feed item",
                "href": format!("https://item-{i}.example.com")
            })
        })
        .collect();
    {
        let _http = client::fake().with(
            "https://www.kitze.io/api/sponsors",
            client::response().json(json!({ "sponsors": items })),
        );
        let fetched = sponsors.fetch_remote_feed().await?;
        assert_eq!(fetched.len(), 100);
    }

    // 2. Oversize response body (> 512 KiB) is rejected.
    let cache_key = format!(
        "sponsors:remote_feed:v2:{}",
        hex::encode(Sha256::digest(b"https://www.kitze.io/api/sponsors"))
    );
    let _ = cache::forget(&cache_key).await;

    let huge_body = format!("[{}]", " ".repeat(600 * 1024));
    let _http = client::fake().with(
        "https://www.kitze.io/api/sponsors",
        client::response().body(huge_body),
    );
    let err = sponsors
        .fetch_remote_feed()
        .await
        .expect_err("oversize body must be rejected");
    assert!(
        matches!(err, SponsorsError::RemoteFeedError(ref reason) if reason.contains("byte limit")),
        "expected byte limit error, got: {err:?}"
    );

    Ok(())
}

#[laravel::test(app = create_with_insecure_feed)]
async fn invalid_insecure_feed_config_fails_singleton_resolution(
    _app: Application,
) -> laravel::Result<()> {
    let err = laravel::container::resolve::<SponsorService>()
        .await
        .expect_err("invalid http:// SPONSORS_REMOTE_FEED_URL must fail service resolution");
    assert!(err.to_string().contains("https://"));
    Ok(())
}

#[laravel::test(app = create_with_oversize_grid_slots)]
async fn invalid_max_grid_slots_fails_singleton_resolution(
    _app: Application,
) -> laravel::Result<()> {
    let err = laravel::container::resolve::<SponsorService>()
        .await
        .expect_err("SPONSORS_MAX_GRID_SLOTS > 100 must fail service resolution");
    assert!(err.to_string().contains("SPONSORS_MAX_GRID_SLOTS"));
    Ok(())
}

#[laravel::test(app = create)]
async fn owner_listing_pagination_and_db_check_constraints(
    app: Application,
) -> laravel::Result<()> {
    app.travel_to(Timestamp::from_second(BASE_TS).unwrap());
    let sponsors = app.resolve::<SponsorService>().await;

    for i in 1..=3 {
        let mut req = CreateSponsorBooking::new(
            SponsorPlacement::Grid,
            SponsorDuration::Month,
            format!("Owner Booking {i}"),
            "Paginated listing test",
            format!("https://owner-{i}.example.com"),
        );
        req.owner_user_id = Some("owner_42".into());
        sponsors.create_pending_booking(req).await?;
    }

    let all = sponsors.list_for_owner("owner_42").await?;
    assert_eq!(all.len(), 3);
    let page1 = sponsors.list_for_owner_paginated("owner_42", 2, 0).await?;
    let page2 = sponsors.list_for_owner_paginated("owner_42", 2, 2).await?;
    assert_eq!(page1.len(), 2);
    assert_eq!(page2.len(), 1);
    assert_ne!(page1[0].external_id, page2[0].external_id);

    // Direct malformed write violating CHECK constraints (invalid status) MUST be rejected by DB.
    let now = Timestamp::from_second(BASE_TS).unwrap();
    let bad_status_res = db::query!(
        "INSERT INTO sponsors (external_id, placement, duration, status, name, tagline, url, weight, created_at, updated_at)
         VALUES ('corrupt_1', 'grid', 'month', 'bogus_status', 'Bad', 'Bad', 'https://bad.example.com', 1, {now}, {now})"
    )
    .insert()
    .await;
    assert!(
        bad_status_res.is_err(),
        "DB CHECK constraint must reject invalid status"
    );

    // Partial unique index MUST block two active lifetime spotlights even on direct SQL writes.
    db::query!(
        "INSERT INTO sponsors (external_id, placement, duration, status, name, tagline, url, weight, starts_at, created_at, updated_at)
         VALUES ('life_sql_1', 'spotlight', 'lifetime', 'active', 'L1', 'L1', 'https://l1.example.com', 1, {BASE_TS}, {now}, {now})"
    )
    .insert()
    .await?;
    let second_life = db::query!(
        "INSERT INTO sponsors (external_id, placement, duration, status, name, tagline, url, weight, starts_at, created_at, updated_at)
         VALUES ('life_sql_2', 'spotlight', 'lifetime', 'active', 'L2', 'L2', 'https://l2.example.com', 1, {BASE_TS}, {now}, {now})"
    )
    .insert()
    .await;
    assert!(
        second_life.is_err(),
        "partial unique index must block duplicate active lifetime spotlights"
    );

    Ok(())
}

#[laravel::test(app = create_with_remote_feed)]
async fn hub_public_sponsor_feed_json_is_consumable_by_remote_feed_client(
    app: Application,
) -> laravel::Result<()> {
    use laravel_rust_sponsors::{
        DEFAULT_SPONSOR_CHECKOUT_URL, PublicSponsorFeed, PublicSponsorItem, validate_sponsor_site,
    };

    let site = validate_sponsor_site("WWW.Gifs.SO")?;
    assert_eq!(site, "gifs.so");

    let feed = PublicSponsorFeed::new(
        DEFAULT_SPONSOR_CHECKOUT_URL,
        vec![
            PublicSponsorItem::new(
                "postiz",
                "Postiz",
                "Agentic social scheduler for GIFs!",
                "https://postiz.com/",
                Some("https://postiz.com/logo.png".into()),
            ),
            PublicSponsorItem::new(
                "matte",
                "Matte",
                "3D mockups and screen recordings",
                "https://matte.app/",
                None,
            ),
        ],
        Some(site),
    );
    let body = serde_json::to_string(&feed).unwrap();

    let _http = client::fake().with(
        "https://www.kitze.io/api/sponsors",
        client::response()
            .status(200)
            .header("content-type", "application/json")
            .body(body),
    );

    let sponsors = app.resolve::<SponsorService>().await;
    let fetched = sponsors.fetch_remote_feed().await?;
    assert_eq!(fetched.len(), 2);
    assert_eq!(fetched[0].id, "postiz");
    assert_eq!(fetched[0].tagline, "Agentic social scheduler for GIFs!");
    assert_eq!(
        fetched[0].logo_url.as_deref(),
        Some("https://postiz.com/logo.png")
    );
    assert_eq!(fetched[1].id, "matte");
    assert_eq!(fetched[1].logo_url, None);

    Ok(())
}

#[laravel::test(app = create)]
async fn pruned_pending_booking_paid_late_records_refund_required(
    app: Application,
) -> laravel::Result<()> {
    app.travel_to(Timestamp::from_second(BASE_TS).unwrap());
    let sponsors = app.resolve::<SponsorService>().await;

    let stale = sponsors
        .create_pending_booking(CreateSponsorBooking::new(
            SponsorPlacement::Grid,
            SponsorDuration::Month,
            "Late Checkout",
            "Paid after stale pending prune",
            "https://late.example.com",
        ))
        .await?;

    // Prune stale pending booking -> status becomes 'expired' with starts_at = NULL.
    app.travel_to(Timestamp::from_second(BASE_TS + 7200).unwrap());
    assert_eq!(sponsors.prune_stale_pending(3600).await?, 1);

    // Late paid webhook arrives -> MUST record refund_required + order metadata, not drop it!
    let err = sponsors
        .activate_paid(&stale.external_id, "ord_late_pruned", 14_900)
        .await
        .expect_err("paid pruned booking must return RefundRequired");
    assert!(matches!(err, SponsorsError::RefundRequired(_)));

    let row = sponsors
        .find_by_external_id(&stale.external_id)
        .await?
        .unwrap();
    assert_eq!(row.parsed_status(), Some(SponsorStatus::RefundRequired));
    assert_eq!(row.polar_order_id.as_deref(), Some("ord_late_pruned"));
    assert_eq!(row.paid_amount_cents, Some(14_900));

    // Replaying the exact same webhook stays idempotently RefundRequired.
    assert!(matches!(
        sponsors
            .activate_paid(&stale.external_id, "ord_late_pruned", 14_900)
            .await,
        Err(SponsorsError::RefundRequired(_))
    ));

    // Contrast: a booking that actually ran and then expired (starts_at IS NOT NULL)
    // MUST still reject a different order with Conflict, NOT overwrite with refund_required.
    let ran = sponsors
        .create_pending_booking(CreateSponsorBooking::new(
            SponsorPlacement::Grid,
            SponsorDuration::Day,
            "Completed Run",
            "Ran and expired normally",
            "https://completed.example.com",
        ))
        .await?;
    sponsors
        .activate_paid(&ran.external_id, "ord_completed", 5_000)
        .await?;
    app.travel_to(Timestamp::from_second(BASE_TS + 7200 + 2 * DAY_SECS).unwrap());
    assert_eq!(sponsors.expire_ended().await?, 1);

    assert!(matches!(
        sponsors
            .activate_paid(&ran.external_id, "ord_other_on_expired", 5_000)
            .await,
        Err(SponsorsError::Conflict(_))
    ));

    Ok(())
}

#[laravel::test(app = create_with_remote_feed)]
async fn remote_feed_streaming_rejects_oversize_content_length_and_chunked_bodies(
    app: Application,
) -> laravel::Result<()> {
    let sponsors = app.resolve::<SponsorService>().await;
    let cache_key = format!(
        "sponsors:remote_feed:v2:{}",
        hex::encode(Sha256::digest(b"https://www.kitze.io/api/sponsors"))
    );

    // 1. Oversize Content-Length header rejected immediately even when body is a valid feed `[]`.
    {
        let _ = cache::forget(&cache_key).await;
        let _http = client::fake().with(
            "https://www.kitze.io/api/sponsors",
            client::response()
                .status(200)
                .header("content-length", "999999999")
                .body("[]"),
        );
        let err = sponsors
            .fetch_remote_feed()
            .await
            .expect_err("oversize Content-Length must be rejected");
        assert!(
            matches!(err, SponsorsError::RemoteFeedError(ref reason) if reason.contains("byte limit")),
            "expected byte limit error, got: {err:?}"
        );
    }

    // 2. Multi-chunk valid JSON array exceeding 512 KiB without Content-Length rejected while streaming.
    {
        let _ = cache::forget(&cache_key).await;
        // Valid JSON array padded with newline-delimited whitespace chunks totaling > 512 KiB.
        let chunk_line = format!("{}\n", " ".repeat(4096));
        let multi_chunk_body = format!("[{}]", chunk_line.repeat(140));
        let _http = client::fake().with(
            "https://www.kitze.io/api/sponsors",
            client::response().status(200).body(multi_chunk_body),
        );
        let err = sponsors
            .fetch_remote_feed()
            .await
            .expect_err("oversize streamed body must be rejected");
        assert!(
            matches!(err, SponsorsError::RemoteFeedError(ref reason) if reason.contains("byte limit")),
            "expected byte limit error, got: {err:?}"
        );
    }

    // 3. Exact 512 KiB boundary: 524,288 bytes succeeds, 524,289 bytes fails with byte limit error.
    {
        let _ = cache::forget(&cache_key).await;
        let exact_body = format!("[{}]", " ".repeat(512 * 1024 - 2));
        assert_eq!(exact_body.len(), 512 * 1024);
        let _http = client::fake().with(
            "https://www.kitze.io/api/sponsors",
            client::response().status(200).body(exact_body),
        );
        let items = sponsors.fetch_remote_feed().await?;
        assert!(items.is_empty());
    }
    {
        let _ = cache::forget(&cache_key).await;
        let over_by_one = format!("[{}]", " ".repeat(512 * 1024 - 1));
        assert_eq!(over_by_one.len(), 512 * 1024 + 1);
        let _http = client::fake().with(
            "https://www.kitze.io/api/sponsors",
            client::response().status(200).body(over_by_one),
        );
        let err = sponsors
            .fetch_remote_feed()
            .await
            .expect_err("512 KiB + 1 byte must be rejected");
        assert!(
            matches!(err, SponsorsError::RemoteFeedError(ref reason) if reason.contains("byte limit")),
            "expected byte limit error, got: {err:?}"
        );
    }

    Ok(())
}

#[laravel::test(app = create)]
async fn concurrent_activate_paid_in_transactions_serialize_cleanly(
    app: Application,
) -> laravel::Result<()> {
    app.travel_to(Timestamp::from_second(BASE_TS).unwrap());
    let sponsors = app.resolve::<SponsorService>().await;

    let b1 = sponsors
        .create_pending_booking(CreateSponsorBooking::new(
            SponsorPlacement::Spotlight,
            SponsorDuration::Week,
            "Tx Conc 1",
            "First tx-joined spotlight",
            "https://tx1.example.com",
        ))
        .await?;
    let b2 = sponsors
        .create_pending_booking(CreateSponsorBooking::new(
            SponsorPlacement::Spotlight,
            SponsorDuration::Week,
            "Tx Conc 2",
            "Second tx-joined spotlight",
            "https://tx2.example.com",
        ))
        .await?;

    let s1 = sponsors.clone();
    let s2 = sponsors.clone();
    let id1 = b1.external_id.clone();
    let id2 = b2.external_id.clone();

    let (r1, r2) = tokio::join!(
        db::transaction(async move |tx| {
            s1.activate_paid_in(tx, &id1, "ord_tx_conc_1", 9_900)
                .await
                .map_err(laravel::Error::from)
        }),
        db::transaction(async move |tx| {
            s2.activate_paid_in(tx, &id2, "ord_tx_conc_2", 9_900)
                .await
                .map_err(laravel::Error::from)
        }),
    );

    let a1 = r1?;
    let a2 = r2?;
    let mut windows = [
        (a1.starts_at.unwrap(), a1.ends_at.unwrap()),
        (a2.starts_at.unwrap(), a2.ends_at.unwrap()),
    ];
    windows.sort_by_key(|w| w.0);
    assert_eq!(windows[0], (BASE_TS, BASE_TS + 7 * DAY_SECS));
    assert_eq!(windows[1], (BASE_TS + 7 * DAY_SECS, BASE_TS + 14 * DAY_SECS));

    Ok(())
}

#[test]
fn url_normalization_length_check_and_checkout_prefill_whitespace_fallback() {
    use laravel_rust_sponsors::{prefill_from_checkout, validate_https_url};

    // 400 'é' chars: raw length 815 bytes (<= 2048), but percent-encoded canonical length > 2048!
    let expanded_over = format!("https://a.test/{}", "é".repeat(400));
    assert!(expanded_over.len() <= 2048);
    assert!(
        validate_https_url(&expanded_over).is_err(),
        "URL expanding past 2048 bytes after percent-encoding must be rejected"
    );

    // 338 'é' chars: "https://a.test/" (15) + 338 * 6 (2028) = 2043 <= 2048 -> accepted & idempotent.
    let expanded_ok = format!("https://a.test/{}", "é".repeat(338));
    let parsed = validate_https_url(&expanded_ok).expect("canonical <= 2048 must succeed");
    assert!(parsed.as_str().len() <= 2048);
    assert!(
        validate_https_url(parsed.as_str()).is_ok(),
        "every accepted canonical URL must pass re-validation"
    );

    // Whitespace-only billing_name falls back cleanly to customer_name.
    let prefill = prefill_from_checkout(Some("   "), Some("  Acme Corp  "), None);
    assert_eq!(prefill.name, "Acme Corp");
    assert_eq!(prefill.url, "");
}

#[laravel::test(app = create)]
async fn late_payment_on_canceled_or_rejected_pending_booking_records_refund_required(
    app: Application,
) -> laravel::Result<()> {
    app.travel_to(Timestamp::from_second(BASE_TS).unwrap());
    let sponsors = app.resolve::<SponsorService>().await;

    // 1. Canceled pending booking paid late -> refund_required with persisted order metadata.
    let canceled = sponsors
        .create_pending_booking(CreateSponsorBooking::new(
            SponsorPlacement::Grid,
            SponsorDuration::Month,
            "Canceled Pending",
            "Canceled while checkout was open",
            "https://canceled-pending.example.com",
        ))
        .await?;
    sponsors.cancel_booking(&canceled.external_id).await?;

    let err = sponsors
        .activate_paid(&canceled.external_id, "ord_late_canceled", 14_900)
        .await
        .expect_err("late payment on canceled pending booking must require refund");
    assert!(matches!(err, SponsorsError::RefundRequired(_)));

    let canceled_row = sponsors
        .find_by_external_id(&canceled.external_id)
        .await?
        .unwrap();
    assert_eq!(
        canceled_row.parsed_status(),
        Some(SponsorStatus::RefundRequired)
    );
    assert_eq!(
        canceled_row.polar_order_id.as_deref(),
        Some("ord_late_canceled")
    );
    assert_eq!(canceled_row.paid_amount_cents, Some(14_900));

    // Duplicate delivery stays idempotently RefundRequired.
    assert!(matches!(
        sponsors
            .activate_paid(&canceled.external_id, "ord_late_canceled", 14_900)
            .await,
        Err(SponsorsError::RefundRequired(_))
    ));

    // 2. Rejected pending booking paid late -> refund_required with persisted order metadata.
    let rejected = sponsors
        .create_pending_booking(CreateSponsorBooking::new(
            SponsorPlacement::Grid,
            SponsorDuration::Month,
            "Rejected Pending",
            "Rejected during moderation while checkout completed",
            "https://rejected-pending.example.com",
        ))
        .await?;
    sponsors.reject_pending(&rejected.external_id).await?;

    let err = sponsors
        .activate_paid(&rejected.external_id, "ord_late_rejected", 14_900)
        .await
        .expect_err("late payment on rejected pending booking must require refund");
    assert!(matches!(err, SponsorsError::RefundRequired(_)));

    let rejected_row = sponsors
        .find_by_external_id(&rejected.external_id)
        .await?
        .unwrap();
    assert_eq!(
        rejected_row.parsed_status(),
        Some(SponsorStatus::RefundRequired)
    );
    assert_eq!(
        rejected_row.polar_order_id.as_deref(),
        Some("ord_late_rejected")
    );
    assert_eq!(rejected_row.paid_amount_cents, Some(14_900));

    // 3. Contrast: a booking that was previously activated (starts_at IS NOT NULL) and then
    // canceled must still reject a different order with Conflict.
    let started_then_canceled = sponsors
        .create_pending_booking(CreateSponsorBooking::new(
            SponsorPlacement::Grid,
            SponsorDuration::Month,
            "Started Then Canceled",
            "Ran before cancellation",
            "https://started-canceled.example.com",
        ))
        .await?;
    sponsors
        .activate_paid(&started_then_canceled.external_id, "ord_initial_run", 14_900)
        .await?;
    sponsors
        .cancel_booking(&started_then_canceled.external_id)
        .await?;

    assert!(matches!(
        sponsors
            .activate_paid(&started_then_canceled.external_id, "ord_different", 14_900)
            .await,
        Err(SponsorsError::Conflict(_))
    ));

    Ok(())
}

#[laravel::test(app = create)]
async fn activate_paid_in_tx_commits_refund_required_alongside_caller_writes(
    app: Application,
) -> laravel::Result<()> {
    use laravel_rust_sponsors::PaidActivationOutcome;

    app.travel_to(Timestamp::from_second(BASE_TS).unwrap());
    let sponsors = app.resolve::<SponsorService>().await;

    db::query!("CREATE TABLE webhook_events (event_id TEXT PRIMARY KEY)")
        .statement()
        .await?;

    // Fill all grid slots (`SPONSORS_MAX_GRID_SLOTS` = 4 in `create()`).
    for i in 1..=sponsors.config().max_grid_slots {
        let b = sponsors
            .create_pending_booking(CreateSponsorBooking::new(
                SponsorPlacement::Grid,
                SponsorDuration::Month,
                format!("Full Grid {i}"),
                "Occupies grid slot",
                format!("https://grid-full-{i}.example.com"),
            ))
            .await?;
        sponsors
            .activate_paid(&b.external_id, &format!("ord_full_{i}"), 9_900)
            .await?;
    }
    assert!(sponsors.grid_availability().await?.is_full);

    // Create a pending booking before slots were full (simulate race via direct pending row).
    let now = Timestamp::from_second(BASE_TS).unwrap();
    db::query!(
        "INSERT INTO sponsors (external_id, placement, duration, duration_days, status, name, tagline, url, weight, created_at, updated_at)
         VALUES ('sp_overflow_tx', 'grid', 'month', 30, 'pending', 'Overflow', 'Overflow tx', 'https://overflow.example.com', 1, {now}, {now})"
    )
    .insert()
    .await?;

    let svc = sponsors.clone();
    let outcome = db::transaction(async move |tx| {
        db::query!(
            tx,
            "INSERT INTO webhook_events (event_id) VALUES ('evt_refund_1')"
        )
        .insert()
        .await?;
        svc.activate_paid_in_tx(tx, "sp_overflow_tx", "ord_overflow_tx", 9_900)
            .await
            .map_err(laravel::Error::from)
    })
    .await?;

    assert!(matches!(outcome, PaidActivationOutcome::RefundRequired(_)));

    // Both the caller's webhook event AND the refund_required record survived commit!
    let evt_count: i64 =
        db::query!("SELECT COUNT(*) FROM webhook_events WHERE event_id = 'evt_refund_1'")
            .scalar()
            .await?
            .unwrap_or(0);
    assert_eq!(evt_count, 1);

    let row = sponsors
        .find_by_external_id("sp_overflow_tx")
        .await?
        .unwrap();
    assert_eq!(row.parsed_status(), Some(SponsorStatus::RefundRequired));
    assert_eq!(row.polar_order_id.as_deref(), Some("ord_overflow_tx"));
    assert_eq!(row.paid_amount_cents, Some(9_900));

    Ok(())
}

#[laravel::test(app = create_with_remote_feed)]
async fn remote_feed_streaming_envelope_supports_all_shapes_and_bounds_large_arrays(
    app: Application,
) -> laravel::Result<()> {
    let sponsors = app.resolve::<SponsorService>().await;
    let cache_key = format!(
        "sponsors:remote_feed:v2:{}",
        hex::encode(Sha256::digest(b"https://www.kitze.io/api/sponsors"))
    );

    // 1. Bare JSON array shape.
    {
        let _ = cache::forget(&cache_key).await;
        let _http = client::fake().with(
            "https://www.kitze.io/api/sponsors",
            client::response().json(json!([
                { "id": "arr-1", "name": "Array Sponsor", "description": "In bare array", "url": "https://arr.example.com" }
            ])),
        );
        let fetched = sponsors.fetch_remote_feed().await?;
        assert_eq!(fetched.len(), 1);
        assert_eq!(fetched[0].id, "arr-1");
    }

    // 2. `{ "data": [...] }` shape with unrelated extra fields ignored.
    {
        let _ = cache::forget(&cache_key).await;
        let _http = client::fake().with(
            "https://www.kitze.io/api/sponsors",
            client::response().json(json!({
                "meta": { "version": 2, "nested": [1, 2, 3] },
                "data": [
                    { "id": "data-1", "name": "Data Sponsor", "description": "In data key", "url": "https://data.example.com" }
                ]
            })),
        );
        let fetched = sponsors.fetch_remote_feed().await?;
        assert_eq!(fetched.len(), 1);
        assert_eq!(fetched[0].id, "data-1");
    }

    // 3. Large array of small entries beyond the 100-item cap stays within 512 KiB and skips extras.
    {
        let _ = cache::forget(&cache_key).await;
        let mut entries = Vec::with_capacity(500);
        for i in 0..100 {
            entries.push(json!({
                "id": format!("s-{i}"),
                "name": format!("Sponsor {i}"),
                "description": "Valid",
                "url": format!("https://s{i}.example.com")
            }));
        }
        for _ in 100..500 {
            entries.push(json!(null));
        }
        let _http = client::fake().with(
            "https://www.kitze.io/api/sponsors",
            client::response().json(json!({ "sponsors": entries })),
        );
        let fetched = sponsors.fetch_remote_feed().await?;
        assert_eq!(fetched.len(), 100);
    }

    Ok(())
}

#[laravel::test(app = create)]
async fn spotlight_aggregate_handles_empty_finite_and_lifetime_queues(
    app: Application,
) -> laravel::Result<()> {
    app.travel_to(Timestamp::from_second(BASE_TS).unwrap());
    let sponsors = app.resolve::<SponsorService>().await;

    // Empty queue.
    let empty = sponsors.spotlight_availability().await?;
    assert_eq!(empty.queued_count, 0);
    assert!(!empty.lifetime_taken);
    assert_eq!(empty.next_free_at, None);

    // Finite queue of 5 bookings.
    for i in 0..5 {
        let b = sponsors
            .create_pending_booking(CreateSponsorBooking::new(
                SponsorPlacement::Spotlight,
                SponsorDuration::Day,
                format!("Queue {i}"),
                "Finite queue item",
                format!("https://q{i}.example.com"),
            ))
            .await?;
        let activated = sponsors.activate_complimentary(&b.external_id).await?;
        assert_eq!(activated.starts_at, Some(BASE_TS + i * DAY_SECS));
        assert_eq!(activated.ends_at, Some(BASE_TS + (i + 1) * DAY_SECS));
    }

    let finite = sponsors.spotlight_availability().await?;
    assert_eq!(finite.queued_count, 5);
    assert!(!finite.lifetime_taken);
    assert_eq!(finite.next_free_at, Some(BASE_TS + 5 * DAY_SECS));

    // Lifetime booking terminates queue.
    let life = sponsors
        .create_pending_booking(CreateSponsorBooking::new(
            SponsorPlacement::Spotlight,
            SponsorDuration::Lifetime,
            "Lifetime",
            "Forever",
            "https://forever.example.com",
        ))
        .await?;
    let activated_life = sponsors.activate_complimentary(&life.external_id).await?;
    assert_eq!(activated_life.starts_at, Some(BASE_TS + 5 * DAY_SECS));
    assert_eq!(activated_life.ends_at, None);

    let after_life = sponsors.spotlight_availability().await?;
    assert_eq!(after_life.queued_count, 6);
    assert!(after_life.lifetime_taken);
    assert_eq!(after_life.next_free_at, None);

    Ok(())
}

#[laravel::test(app = create)]
async fn activation_captures_fresh_timestamp_after_waiting_for_inventory_lock(
    app: Application,
) -> laravel::Result<()> {
    app.travel_to(Timestamp::from_second(BASE_TS).unwrap());
    let sponsors = app.resolve::<SponsorService>().await;

    // Fill all grid slots for 1 day (ending at BASE_TS + DAY_SECS).
    for i in 1..=sponsors.config().max_grid_slots {
        let b = sponsors
            .create_pending_booking(CreateSponsorBooking::new(
                SponsorPlacement::Grid,
                SponsorDuration::Day,
                format!("Expiring Grid {i}"),
                "Expires soon",
                format!("https://exp-{i}.example.com"),
            ))
            .await?;
        sponsors
            .activate_paid(&b.external_id, &format!("ord_exp_{i}"), 5_000)
            .await?;
    }
    assert!(sponsors.grid_availability().await?.is_full);

    // Insert a pending grid booking waiting to activate.
    let now = Timestamp::from_second(BASE_TS).unwrap();
    db::query!(
        "INSERT INTO sponsors (external_id, placement, duration, duration_days, status, name, tagline, url, weight, created_at, updated_at)
         VALUES ('sp_wait_lock', 'grid', 'day', 1, 'pending', 'Waiter', 'Waits for lock', 'https://waiter.example.com', 1, {now}, {now})"
    )
    .insert()
    .await?;

    // Hold the inventory lock via an open transaction, start activate_paid(), advance clock past
    // the 1-day expiration boundary BEFORE releasing the lock!
    let mut holder_tx = db::begin().await?;
    db::query!(
        &mut holder_tx,
        "UPDATE sponsor_inventory_locks SET version = version + 1 WHERE lock_key = 'grid'"
    )
    .update()
    .await?;

    let svc = sponsors.clone();
    let waiter = async move { svc.activate_paid("sp_wait_lock", "ord_wait_lock", 5_000).await };
    tokio::pin!(waiter);

    // Poll waiter briefly so it enters transaction startup and blocks on the SQLite write lock.
    let _ = tokio::time::timeout(std::time::Duration::from_millis(50), &mut waiter).await;

    // Advance the clock past expiration while the lock is held, then commit the holder transaction.
    let post_expiry_ts = BASE_TS + DAY_SECS + 10;
    app.travel_to(Timestamp::from_second(post_expiry_ts).unwrap());
    holder_tx.commit().await?;

    let activated = waiter
        .await
        .expect("waiting activation must observe post-lock timestamp and succeed");
    assert_eq!(activated.parsed_status(), Some(SponsorStatus::Active));
    assert_eq!(
        activated.starts_at,
        Some(post_expiry_ts),
        "start time must be captured after acquiring the inventory lock"
    );

    Ok(())
}
