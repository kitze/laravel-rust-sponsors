# laravel-rust-sponsors

Reusable sponsorship slot engine for **Laravel for Rust** (`laravel-rust ^0.1.6`) with atomic FIFO spotlight queueing, lifetime lock protection, capacity-enforced daily-shuffled weighted grid inventory, strict order-bound Polar activation, house sponsor fallbacks, and optional cached remote JSON feed ingestion.

## Features

- Embedded PostgreSQL/SQLite migration for the `sponsors` ledger (`external_id`, `placement`, `duration`, `duration_days`, `polar_checkout_id`, `polar_order_id`, `expected_amount_cents`, `paid_amount_cents`, `starts_at`, `ends_at`, `weight`), a `sponsor_inventory_locks` serialization table, CHECK constraints, and a partial unique active lifetime spotlight index.
- **Atomic spotlight FIFO queue & grid capacity**: placement lock rows serialize concurrent activations on PostgreSQL (`READ COMMITTED`) and SQLite. New spotlight bookings queue at `max(now, last_unfinished_spotlight.ends_at)`; an active `duration = 'lifetime'` spotlight blocks subsequent spotlights (`SponsorsError::SpotlightLifetimeTaken` before payment, or `refund_required` + `SponsorsError::RefundRequired` if discovered post-payment). Grid capacity is enforced against `SPONSORS_MAX_GRID_SLOTS`.
- **Strict order-to-booking payment binding**: `activate_paid` requires a `polar_order_id`, verifies `paid_amount_cents >= expected_amount_cents`, and treats a call as idempotent **only** when both `external_id` and `polar_order_id` (and paid amount) match the same booking. Complimentary runs use `activate_complimentary`.
- **Guarded lifecycle state machine**: explicit transitions (`cancel_booking`, `reject_pending`, `mark_refund_required`, `expire_ended`, `prune_stale_pending`) with `WHERE status` guards—activation is the only path into `active`.
- **Read-only rendering & deterministic daily shuffle**: `active_slots` performs zero writes (safe for read replicas) and orders grid sponsors via SHA-256 `(utc_day, external_id)` with Efraimidis-Spirakis weighted priority. Ranking is stable for an unchanged inventory on a given UTC day; invalidate page caches on mutations and window boundaries.
- **Safe URL & logo handling**: untrusted paid bookings and remote feed items require strict `https://` for both `url` and `logo_url` (preventing same-origin cookie-bearing GET CSRF). Trusted server-defined `HouseSponsor`s may also use safe root-relative internal links (e.g. `/advertise`) and asset paths (e.g. `/sponsors/house.png`).
- **Resilient remote JSON feed**: bounded timeout, no redirects, body/item caps, per-item recovery, and untagged caching (`SPONSORS_REF_TAG` applied at view render time).
- `#![forbid(unsafe_code)]`.

## Security & Integration Checklist

- **Verify webhook signatures first**: this crate manages the sponsorship ledger and slot scheduling; your application must verify the Polar (or payment provider) webhook signature on the raw request body and validate merchant/product/currency facts before calling `activate_paid`.
- **Output escaping**: `SponsorView` strings are validated for control/bidi characters, not HTML-escaped. Always HTML-escape all rendered fields in templates and add `rel="sponsored noopener noreferrer"` to outbound sponsor links.
- **Public IDs**: `external_id` is emitted on `SponsorView::id` and is a public lookup identifier, not an authorization secret. Authenticate and authorize owners before exposing `Sponsor` ledger rows.
- **Scheduled jobs**: schedule `expire_ended()` and `prune_stale_pending(older_than_secs)` periodically (for example via `laravel::schedule`).
- **Fixed day durations**: built-in tiers use fixed day counts (`Month = 30`, `Quarter = 90`, `HalfYear = 182`, `Year = 365`).
- **Hot-linked logos**: remote `https://` logos let sponsors observe visitor fetches or swap image bytes after approval; proxy or re-host logos if you need immutability and visitor privacy.

## Install

```toml
[dependencies]
laravel-rust-sponsors = { git = "https://github.com/kitze/laravel-rust-sponsors" }
```

Register `SponsorsServiceProvider` in `src/app.rs`:

```rust
Application::configure()
    .with_providers(|providers| {
        providers.add(laravel_rust_sponsors::SponsorsServiceProvider);
    })
```

## Configuration

| Variable | Default | Notes |
| --- | --- | --- |
| `SPONSORS_REF_TAG` | *(unset)* | Optional `?ref=...` tag appended to outbound `https://` sponsor links at render time. |
| `SPONSORS_REMOTE_FEED_URL` | *(unset)* | Optional strict `https://` JSON feed URL. |
| `SPONSORS_REMOTE_CACHE_TTL_SECS` | `300` | Cache TTL in seconds for untagged remote feed responses (`0` disables caching, max `86400`). |
| `SPONSORS_MAX_GRID_SLOTS` | `6` | Maximum active paid grid sponsors and total grid slots returned by `active_slots` (`0..=100`). |

Invalid configuration fails service resolution cleanly rather than running with invalid values.

## Usage

```rust
use laravel::prelude::*;
use laravel_rust_sponsors::{
    CreateSponsorBooking, HouseSponsor, SponsorDuration, SponsorPlacement, SponsorService,
};

async fn book_and_activate(sponsors: Inject<SponsorService>) -> laravel::Result<()> {
    let mut req = CreateSponsorBooking::new(
        SponsorPlacement::Spotlight,
        SponsorDuration::Month,
        "Acme Dev",
        "Fast developer workflows",
        "https://acme.dev?utm_source=launch",
    );
    req.expected_amount_cents = Some(24_900);

    let booking = sponsors.create_pending_booking(req).await?;
    sponsors
        .attach_checkout_id(&booking.external_id, "chk_polar_123")
        .await?;

    // After verifying the Polar webhook signature & payload:
    let active = sponsors
        .activate_paid(&booking.external_id, "ord_polar_456", 24_900)
        .await?;

    // Combine optional remote feed items with local house fallbacks:
    let mut house: Vec<HouseSponsor> = sponsors
        .fetch_remote_feed()
        .await?
        .iter()
        .map(|item| item.to_house_sponsor())
        .collect();
    house.push(HouseSponsor::grid(
        "house:advertise",
        "Sponsor This Site",
        "Reach Rust & web developers",
        "/advertise",
    ));

    let slots = sponsors.active_slots(&house).await?;
    tracing::info!(
        active_id = %active.external_id,
        grid_count = slots.grid.len(),
        "Loaded active sponsor inventory"
    );
    Ok(())
}
```

## License

MIT — see [LICENSE](LICENSE).
