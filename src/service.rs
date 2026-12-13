use std::cmp::Ordering;
use std::collections::HashSet;
use std::time::Duration;

use laravel::cache;
use laravel::db::{self, Transaction, Driver, is_unique_violation};
use laravel::errors::Status;
use laravel::http::client;
use laravel::model::create;
use laravel::stream::StreamExt;
use laravel::task;
use laravel::time::{Timestamp, ToSpan};
use serde::de::{self, IgnoredAny, MapAccess, SeqAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize};
use sha2::{Digest, Sha256};
use url::Url;

use crate::config::{
    SponsorsConfig, validate_house_logo_url, validate_house_url, validate_https_url,
    validate_logo_url,
};
use crate::models::{Sponsor, SponsorDuration, SponsorPlacement, SponsorStatus};

const SECONDS_PER_DAY: i64 = 86_400;
const MIN_WEIGHT: i32 = 1;
const MAX_WEIGHT: i32 = 100;
const MAX_NAME_CHARS: usize = 120;
const MAX_TAGLINE_CHARS: usize = 255;
const MAX_BADGE_CHARS: usize = 64;
const MAX_EXTERNAL_ID_BYTES: usize = 64;
const MAX_ID_BYTES: usize = 128;
const MAX_EMAIL_BYTES: usize = 255;
const MAX_REMOTE_FEED_BYTES: usize = 512 * 1024;
const MAX_REMOTE_FEED_ITEMS: usize = 100;
const MAX_REMOTE_FEED_WARNINGS: usize = 10;
const ACTIVATION_TX_ATTEMPTS: u32 = 5;
const DEFAULT_OWNER_LIST_LIMIT: i64 = 100;
const MAX_OWNER_LIST_LIMIT: i64 = 200;

/// Errors returned by [`SponsorService`].
#[derive(Debug, thiserror::Error, Status)]
#[non_exhaustive]
pub enum SponsorsError {
    #[error("Sponsors configuration is invalid: {0}")]
    #[status(500)]
    InvalidConfig(String),

    #[error("Invalid sponsor input: {0}")]
    #[status(422)]
    InvalidInput(String),

    #[error(
        "Paid amount ({paid_cents} cents) is less than expected amount ({expected_cents} cents)."
    )]
    #[status(422)]
    Underpayment {
        expected_cents: i64,
        paid_cents: i64,
    },

    #[error("Sponsor booking not found.")]
    #[status(404)]
    NotFound,

    #[error("Spotlight slot is permanently claimed by a lifetime sponsor.")]
    #[status(409)]
    SpotlightLifetimeTaken,

    #[error("All grid sponsor slots are currently full.")]
    #[status(409)]
    GridCapacityFull,

    #[error("Paid sponsor booking could not be fulfilled and requires a refund: {0}")]
    #[status(409)]
    RefundRequired(String),

    #[error("Sponsor booking conflict: {0}")]
    #[status(409)]
    Conflict(String),

    #[error("Remote sponsor feed error: {0}")]
    #[status(502)]
    RemoteFeedError(String),

    #[error("Sponsor storage operation failed.")]
    #[status(500)]
    Storage(laravel::Error),
}

impl From<laravel::Error> for SponsorsError {
    fn from(err: laravel::Error) -> Self {
        Self::Storage(err)
    }
}

/// Input payload for creating a new pending sponsorship booking.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct CreateSponsorBooking {
    /// Optional caller-supplied public external ID (`[A-Za-z0-9_.:-]{1,64}`; auto-generated when `None`).
    ///
    /// Note: `external_id` is a public lookup identifier (emitted on [`SponsorView::id`]), not a
    /// secret or authorization token.
    pub external_id: Option<String>,
    pub placement: SponsorPlacement,
    pub duration: SponsorDuration,
    pub name: String,
    pub tagline: String,
    pub url: String,
    /// Optional `https://` logo URL (relative paths are rejected on untrusted bookings).
    pub logo_url: Option<String>,
    pub badge: Option<String>,
    pub owner_email: Option<String>,
    pub owner_user_id: Option<String>,
    /// Expected price in cents; verified against `paid_amount_cents` during [`SponsorService::activate_paid`].
    pub expected_amount_cents: Option<i64>,
    pub weight: i32,
}

impl CreateSponsorBooking {
    pub fn new(
        placement: SponsorPlacement,
        duration: SponsorDuration,
        name: impl Into<String>,
        tagline: impl Into<String>,
        url: impl Into<String>,
    ) -> Self {
        Self {
            external_id: None,
            placement,
            duration,
            name: name.into(),
            tagline: tagline.into(),
            url: url.into(),
            logo_url: None,
            badge: None,
            owner_email: None,
            owner_user_id: None,
            expected_amount_cents: None,
            weight: 1,
        }
    }
}

/// Availability status for the one-of-one spotlight queue.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct SpotlightAvailability {
    /// `true` when an active lifetime spotlight exists (no future spotlights can be sold).
    pub lifetime_taken: bool,
    /// Unix timestamp (seconds) when the current FIFO spotlight queue finishes, or `None`
    /// when immediately available or permanently claimed by a lifetime sponsor.
    pub next_free_at: Option<i64>,
    /// Number of unfinished active spotlight runs currently live or queued.
    pub queued_count: usize,
}

/// Availability status for fixed-capacity grid inventory.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct GridAvailability {
    /// Number of currently active (non-expired) paid grid sponsors.
    pub active_count: usize,
    /// Configured `SPONSORS_MAX_GRID_SLOTS` ceiling.
    pub max_slots: usize,
    /// Remaining open paid grid slots (`max_slots.saturating_sub(active_count)`).
    pub remaining_slots: usize,
    /// `true` when `active_count >= max_slots`.
    pub is_full: bool,
}

/// Fallback house ad used to fill empty spotlight or grid slots.
///
/// Unlike untrusted paid bookings and remote feed items, server-defined `HouseSponsor`s may use
/// safe root-relative links (such as `/advertise`) and root-relative asset paths (such as
/// `/sponsors/house.png`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct HouseSponsor {
    pub id: String,
    pub name: String,
    pub tagline: String,
    pub url: String,
    pub logo_url: Option<String>,
    pub badge: Option<String>,
    /// `None` allows filling either spotlight or grid; `Some(...)` restricts to that placement.
    pub placement: Option<SponsorPlacement>,
    pub weight: i32,
}

impl HouseSponsor {
    /// Creates a general house fallback eligible for either spotlight or grid slots.
    pub fn new(
        id: impl Into<String>,
        name: impl Into<String>,
        tagline: impl Into<String>,
        url: impl Into<String>,
    ) -> Self {
        Self {
            id: id.into(),
            name: name.into(),
            tagline: tagline.into(),
            url: url.into(),
            logo_url: None,
            badge: None,
            placement: None,
            weight: 1,
        }
    }

    /// Creates a house fallback restricted to grid slots.
    pub fn grid(
        id: impl Into<String>,
        name: impl Into<String>,
        tagline: impl Into<String>,
        url: impl Into<String>,
    ) -> Self {
        let mut sponsor = Self::new(id, name, tagline, url);
        sponsor.placement = Some(SponsorPlacement::Grid);
        sponsor
    }

    /// Creates a house fallback restricted to the spotlight slot.
    pub fn spotlight(
        id: impl Into<String>,
        name: impl Into<String>,
        tagline: impl Into<String>,
        url: impl Into<String>,
    ) -> Self {
        let mut sponsor = Self::new(id, name, tagline, url);
        sponsor.placement = Some(SponsorPlacement::Spotlight);
        sponsor
    }
}

/// Public view model returned by [`SponsorService::active_slots`].
///
/// Callers rendering these fields into HTML must still apply context-appropriate output escaping
/// and add `rel="sponsored noopener noreferrer"` on outbound anchor tags.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct SponsorView {
    pub id: String,
    pub name: String,
    pub tagline: String,
    pub url: String,
    pub logo_url: Option<String>,
    pub badge: Option<String>,
    pub placement: SponsorPlacement,
    pub weight: i32,
    pub is_house: bool,
}

/// Resolved live sponsor inventory for the current UTC day.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct ActiveSponsors {
    pub spotlight: Option<SponsorView>,
    pub grid: Vec<SponsorView>,
    /// UTC day number (`unix_secs.div_euclid(86_400)`) used to seed the deterministic shuffle.
    pub utc_day: i64,
}

fn default_remote_weight() -> i32 {
    1
}

/// Sponsor item fetched from a remote JSON feed (for example `https://www.kitze.io/api/sponsors`).
///
/// Returned items contain normalized, untagged `https://` URLs; `SPONSORS_REF_TAG` is applied at
/// view render time inside [`SponsorService::active_slots`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct RemoteSponsor {
    #[serde(default)]
    pub id: String,
    pub name: String,
    #[serde(default, alias = "description")]
    pub tagline: String,
    #[serde(alias = "href", alias = "link")]
    pub url: String,
    #[serde(default, alias = "imageUrl", alias = "image_url", alias = "logo")]
    pub logo_url: Option<String>,
    #[serde(default)]
    pub badge: Option<String>,
    #[serde(default, alias = "tier")]
    pub placement: Option<String>,
    #[serde(default = "default_remote_weight")]
    pub weight: i32,
}

impl RemoteSponsor {
    /// Creates a [`RemoteSponsor`] programmatically.
    pub fn new(
        id: impl Into<String>,
        name: impl Into<String>,
        tagline: impl Into<String>,
        url: impl Into<String>,
    ) -> Self {
        Self {
            id: id.into(),
            name: name.into(),
            tagline: tagline.into(),
            url: url.into(),
            logo_url: None,
            badge: None,
            placement: None,
            weight: 1,
        }
    }

    /// Converts a remote sponsor entry into a [`HouseSponsor`] suitable for [`SponsorService::active_slots`].
    pub fn to_house_sponsor(&self) -> HouseSponsor {
        let mut house = HouseSponsor::new(
            self.id.clone(),
            self.name.clone(),
            self.tagline.clone(),
            self.url.clone(),
        );
        house.logo_url = self.logo_url.clone();
        house.badge = self.badge.clone();
        house.placement = self.placement.as_deref().and_then(SponsorPlacement::parse);
        house.weight = self.weight.clamp(MIN_WEIGHT, MAX_WEIGHT);
        house
    }
}

#[derive(Deserialize)]
#[serde(untagged)]
enum MaybeRemoteSponsor {
    Valid(RemoteSponsor),
    Malformed(IgnoredAny),
}

struct BoundedRemoteList {
    items: Vec<Option<RemoteSponsor>>,
    truncated: usize,
}

impl<'de> Deserialize<'de> for BoundedRemoteList {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct BoundedVisitor;

        impl<'de> Visitor<'de> for BoundedVisitor {
            type Value = BoundedRemoteList;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("a JSON array of sponsor objects")
            }

            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                let mut items =
                    Vec::with_capacity(seq.size_hint().unwrap_or(0).min(MAX_REMOTE_FEED_ITEMS));
                let mut truncated = 0usize;

                loop {
                    if items.len() < MAX_REMOTE_FEED_ITEMS {
                        match seq.next_element::<MaybeRemoteSponsor>()? {
                            Some(MaybeRemoteSponsor::Valid(item)) => items.push(Some(item)),
                            Some(MaybeRemoteSponsor::Malformed(_)) => items.push(None),
                            None => break,
                        }
                    } else if seq.next_element::<IgnoredAny>()?.is_some() {
                        truncated = truncated.saturating_add(1);
                    } else {
                        break;
                    }
                }

                Ok(BoundedRemoteList { items, truncated })
            }
        }

        deserializer.deserialize_seq(BoundedVisitor)
    }
}

enum RemoteFeedEnvelope {
    List(BoundedRemoteList),
    SponsorsKey { sponsors: BoundedRemoteList },
    DataKey { data: BoundedRemoteList },
}

impl<'de> Deserialize<'de> for RemoteFeedEnvelope {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct EnvelopeVisitor;

        impl<'de> Visitor<'de> for EnvelopeVisitor {
            type Value = RemoteFeedEnvelope;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("a JSON array or object with a `sponsors` or `data` array")
            }

            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                let mut items =
                    Vec::with_capacity(seq.size_hint().unwrap_or(0).min(MAX_REMOTE_FEED_ITEMS));
                let mut truncated = 0usize;

                loop {
                    if items.len() < MAX_REMOTE_FEED_ITEMS {
                        match seq.next_element::<MaybeRemoteSponsor>()? {
                            Some(MaybeRemoteSponsor::Valid(item)) => items.push(Some(item)),
                            Some(MaybeRemoteSponsor::Malformed(_)) => items.push(None),
                            None => break,
                        }
                    } else if seq.next_element::<IgnoredAny>()?.is_some() {
                        truncated = truncated.saturating_add(1);
                    } else {
                        break;
                    }
                }

                Ok(RemoteFeedEnvelope::List(BoundedRemoteList {
                    items,
                    truncated,
                }))
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut sponsors: Option<BoundedRemoteList> = None;
                let mut data: Option<BoundedRemoteList> = None;

                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "sponsors" if sponsors.is_none() => {
                            sponsors = Some(map.next_value::<BoundedRemoteList>()?);
                        }
                        "data" if sponsors.is_none() && data.is_none() => {
                            data = Some(map.next_value::<BoundedRemoteList>()?);
                        }
                        _ => {
                            let _ = map.next_value::<IgnoredAny>()?;
                        }
                    }
                }

                if let Some(sponsors) = sponsors {
                    Ok(RemoteFeedEnvelope::SponsorsKey { sponsors })
                } else if let Some(data) = data {
                    Ok(RemoteFeedEnvelope::DataKey { data })
                } else {
                    Err(de::Error::missing_field("sponsors"))
                }
            }
        }

        deserializer.deserialize_any(EnvelopeVisitor)
    }
}

/// Outcome of a paid sponsor activation evaluated inside a database transaction.
///
/// Returned by [`SponsorService::activate_paid_in_tx`] so callers composing sponsor activation
/// with their own transactional writes (such as webhook deduplication) can commit a persisted
/// `refund_required` transition rather than rolling it back via `?`.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub enum PaidActivationOutcome {
    /// Booking transitioned from `pending` to `active`.
    Activated(Sponsor),
    /// Idempotent replay for the exact same `(external_id, polar_order_id, paid_amount_cents)`.
    Replayed(Sponsor),
    /// Payment could not be fulfilled and was durably recorded as `refund_required` in `tx`.
    RefundRequired(String),
}

type ActivationOutcome = PaidActivationOutcome;

/// Sponsorship slot service registered in the Laravel container by [`crate::SponsorsServiceProvider`].
#[derive(Debug, Clone)]
pub struct SponsorService {
    config: SponsorsConfig,
}

impl SponsorService {
    /// Validates `config` and constructs a new [`SponsorService`].
    pub fn new(config: SponsorsConfig) -> Result<Self, SponsorsError> {
        config.validate().map_err(SponsorsError::InvalidConfig)?;
        Ok(Self { config })
    }

    pub fn config(&self) -> &SponsorsConfig {
        &self.config
    }

    /// Creates a new `pending` sponsorship booking after validating all fields, strict `https://`
    /// URLs/logos, and current inventory availability.
    pub async fn create_pending_booking(
        &self,
        input: CreateSponsorBooking,
    ) -> Result<Sponsor, SponsorsError> {
        let external_id = match input.external_id {
            Some(raw) => validate_external_id(&raw)?,
            None => format!("sp_{}", laravel::str::random(24)),
        };

        let name = validate_text("name", &input.name, 1, MAX_NAME_CHARS)?;
        let tagline = validate_text("tagline", &input.tagline, 1, MAX_TAGLINE_CHARS)?;
        let url = validate_https_url(&input.url)
            .map_err(SponsorsError::InvalidInput)?
            .to_string();
        let logo_url = match input.logo_url.as_deref().map(str::trim) {
            Some(raw) if !raw.is_empty() => {
                Some(validate_logo_url(raw).map_err(SponsorsError::InvalidInput)?)
            }
            _ => None,
        };
        let badge = match input.badge.as_deref().map(str::trim) {
            Some(raw) if !raw.is_empty() => Some(validate_text("badge", raw, 1, MAX_BADGE_CHARS)?),
            _ => None,
        };
        let owner_email = match input.owner_email.as_deref().map(str::trim) {
            Some(raw) if !raw.is_empty() => Some(validate_email(raw)?),
            _ => None,
        };
        let owner_user_id = match input.owner_user_id.as_deref() {
            Some(raw) if !raw.is_empty() => {
                Some(validate_identifier("owner_user_id", raw, MAX_ID_BYTES)?)
            }
            _ => None,
        };

        if let Some(cents) = input.expected_amount_cents
            && cents < 0
        {
            return Err(SponsorsError::InvalidInput(
                "expected_amount_cents must be non-negative".into(),
            ));
        }

        if !(MIN_WEIGHT..=MAX_WEIGHT).contains(&input.weight) {
            return Err(SponsorsError::InvalidInput(format!(
                "weight must be between {MIN_WEIGHT} and {MAX_WEIGHT}"
            )));
        }

        let duration_days = input
            .duration
            .duration_days()
            .map_err(SponsorsError::InvalidInput)?;

        // Fail fast before payment if inventory is already permanently closed or full.
        match input.placement {
            SponsorPlacement::Spotlight => {
                if self.spotlight_availability().await?.lifetime_taken {
                    return Err(SponsorsError::SpotlightLifetimeTaken);
                }
            }
            SponsorPlacement::Grid => {
                if self.grid_availability().await?.is_full {
                    return Err(SponsorsError::GridCapacityFull);
                }
            }
        }

        let result = create!(Sponsor {
            external_id: external_id.clone(),
            placement: input.placement.as_str().to_owned(),
            duration: input.duration.as_str().to_owned(),
            duration_days,
            status: SponsorStatus::Pending.as_str().to_owned(),
            name,
            tagline,
            url,
            logo_url,
            badge,
            owner_email,
            owner_user_id,
            polar_checkout_id: None,
            polar_order_id: None,
            expected_amount_cents: input.expected_amount_cents,
            paid_amount_cents: None,
            weight: input.weight,
            starts_at: None,
            ends_at: None,
        })
        .await;

        match result {
            Ok(record) => {
                tracing::info!(
                    sponsor_id = record.id,
                    external_id = %record.external_id,
                    placement = %record.placement,
                    duration = %record.duration,
                    "Created pending sponsor booking"
                );
                Ok(record)
            }
            Err(err) if is_unique_violation(&err) => Err(SponsorsError::Conflict(format!(
                "sponsor booking with external_id '{external_id}' already exists"
            ))),
            Err(err) => Err(err.into()),
        }
    }

    /// Associates a Polar checkout session ID with a `pending` booking.
    ///
    /// Idempotent when called repeatedly with the same `polar_checkout_id` while the booking is
    /// still `pending`; rejects overwriting with a different checkout ID or attaching to non-pending
    /// rows.
    pub async fn attach_checkout_id(
        &self,
        external_id: &str,
        polar_checkout_id: &str,
    ) -> Result<(), SponsorsError> {
        let external_id = validate_external_id(external_id)?;
        let checkout_id =
            validate_identifier("polar_checkout_id", polar_checkout_id, MAX_ID_BYTES)?;
        let now = laravel::now().timestamp();
        let pending = SponsorStatus::Pending.as_str();

        let result = db::query!(
            "UPDATE sponsors
             SET polar_checkout_id = {checkout_id}, updated_at = {now}
             WHERE external_id = {external_id}
               AND status = {pending}
               AND (polar_checkout_id IS NULL OR polar_checkout_id = {checkout_id})"
        )
        .update()
        .await;

        match result {
            Ok(0) => {
                let Some(existing) = self.find_by_external_id(&external_id).await? else {
                    return Err(SponsorsError::NotFound);
                };
                if existing.status != pending {
                    return Err(SponsorsError::Conflict(format!(
                        "booking '{}' has status '{}' and cannot attach a checkout ID",
                        existing.external_id, existing.status
                    )));
                }
                Err(SponsorsError::Conflict(format!(
                    "booking '{}' already has a different polar_checkout_id attached",
                    existing.external_id
                )))
            }
            Ok(_) => Ok(()),
            Err(err) if is_unique_violation(&err) => Err(SponsorsError::Conflict(
                "polar_checkout_id is already attached to another booking".into(),
            )),
            Err(err) => Err(err.into()),
        }
    }

    /// Atomically activates a paid booking after the host application has verified the payment
    /// provider webhook signature and event payload.
    ///
    /// - Acquires an exclusive placement lock row in `sponsor_inventory_locks` as the very first
    ///   statement inside the transaction, serializing spotlight and grid allocations on both
    ///   PostgreSQL (`READ COMMITTED`) and SQLite.
    /// - Verifies `paid_amount_cents >= expected_amount_cents` when `expected_amount_cents` is set.
    /// - Idempotent ONLY when BOTH `external_id` and `polar_order_id` (and `paid_amount_cents`)
    ///   match the same fulfilled booking; rejects cross-booking order reuse or double-charge
    ///   mismatches with [`SponsorsError::Conflict`] without returning another booking.
    /// - If post-payment activation discovers a lifetime spotlight lock or full grid capacity,
    ///   transitions the booking to `refund_required` and returns [`SponsorsError::RefundRequired`].
    pub async fn activate_paid(
        &self,
        external_id: &str,
        polar_order_id: &str,
        paid_amount_cents: i64,
    ) -> Result<Sponsor, SponsorsError> {
        let external_id = validate_external_id(external_id)?;
        let order_id = validate_identifier("polar_order_id", polar_order_id, MAX_ID_BYTES)?;
        if paid_amount_cents < 0 {
            return Err(SponsorsError::InvalidInput(
                "paid_amount_cents must be non-negative".into(),
            ));
        }

        // Resolve the booking's immutable placement before starting the transaction so the VERY
        // FIRST statement inside the transaction acquires the placement inventory lock row.
        let Some(lock_key) = self.lookup_placement_for_lock(&external_id).await? else {
            // Check if the order ID already belongs to a different booking to avoid misleading NotFound.
            if self.find_by_order_id(&order_id).await?.is_some() {
                return Err(SponsorsError::Conflict(
                    "polar_order_id is already bound to a different booking".into(),
                ));
            }
            return Err(SponsorsError::NotFound);
        };

        let max_grid_slots = self.config.max_grid_slots;
        let ext_for_tx = external_id.clone();
        let order_for_tx = order_id.clone();
        let lock_for_tx = lock_key.clone();

        let tx_res: Result<Result<ActivationOutcome, SponsorsError>, laravel::Error> =
            db::transaction_with_attempts(ACTIVATION_TX_ATTEMPTS, async move |tx| {
                acquire_inventory_lock(tx, &lock_for_tx).await?;
                let now = laravel::now().timestamp();
                activate_paid_locked(
                    tx,
                    &ext_for_tx,
                    &order_for_tx,
                    paid_amount_cents,
                    now,
                    max_grid_slots,
                )
                .await
            })
            .await;

        match tx_res {
            Ok(Ok(ActivationOutcome::Activated(sponsor))) => {
                tracing::info!(
                    sponsor_id = sponsor.id,
                    external_id = %sponsor.external_id,
                    placement = %sponsor.placement,
                    starts_at = ?sponsor.starts_at,
                    ends_at = ?sponsor.ends_at,
                    "Activated paid sponsor booking"
                );
                Ok(sponsor)
            }
            Ok(Ok(ActivationOutcome::Replayed(sponsor))) => {
                tracing::info!(
                    sponsor_id = sponsor.id,
                    external_id = %sponsor.external_id,
                    status = %sponsor.status,
                    "Replayed paid sponsor activation"
                );
                Ok(sponsor)
            }
            Ok(Ok(ActivationOutcome::RefundRequired(reason))) => {
                tracing::warn!(
                    external_id = %external_id,
                    polar_order_id = %order_id,
                    reason = %reason,
                    "Paid sponsor booking marked refund_required"
                );
                Err(SponsorsError::RefundRequired(reason))
            }
            Ok(Err(domain_err)) => Err(domain_err),
            Err(db_err) if is_unique_violation(&db_err) => {
                // Transaction rolled back (including on PostgreSQL); re-read committed state to
                // classify concurrent identical webhook replay vs real conflict.
                if let Some(fresh) = self.find_by_external_id(&external_id).await?
                    && is_matching_paid_replay(&fresh, &order_id, paid_amount_cents)
                {
                    tracing::info!(
                        sponsor_id = fresh.id,
                        external_id = %fresh.external_id,
                        status = %fresh.status,
                        "Replayed paid sponsor activation after concurrent unique contention"
                    );
                    return Ok(fresh);
                }
                Err(SponsorsError::Conflict(
                    "polar_order_id or lifetime spotlight slot is already claimed".into(),
                ))
            }
            Err(db_err) => Err(db_err.into()),
        }
    }

    /// Joins an existing caller-managed transaction to atomically activate a paid booking,
    /// returning a [`PaidActivationOutcome`] so callers can commit `RefundRequired` transitions
    /// alongside their own writes (such as webhook deduplication) without rolling them back via `?`.
    pub async fn activate_paid_in_tx(
        &self,
        tx: &mut Transaction<'_>,
        external_id: &str,
        polar_order_id: &str,
        paid_amount_cents: i64,
    ) -> Result<PaidActivationOutcome, SponsorsError> {
        let external_id = validate_external_id(external_id)?;
        let order_id = validate_identifier("polar_order_id", polar_order_id, MAX_ID_BYTES)?;
        if paid_amount_cents < 0 {
            return Err(SponsorsError::InvalidInput(
                "paid_amount_cents must be non-negative".into(),
            ));
        }

        if tx.driver() == Driver::Sqlite {
            // Upgrade SQLite transactions to a write lock before the initial SELECT so concurrent
            // callers honor busy_timeout instead of failing with SQLITE_BUSY on read->write upgrade.
            acquire_inventory_lock(tx, SponsorPlacement::Spotlight.as_str()).await?;
        }

        let Some(placement) = lookup_placement_in(tx, &external_id).await? else {
            if find_by_order_id_in(tx, &order_id).await?.is_some() {
                return Err(SponsorsError::Conflict(
                    "polar_order_id is already bound to a different booking".into(),
                ));
            }
            return Err(SponsorsError::NotFound);
        };

        if tx.driver() != Driver::Sqlite {
            acquire_inventory_lock(tx, &placement).await?;
        }
        let now = laravel::now().timestamp();
        let outcome = activate_paid_locked(
            tx,
            &external_id,
            &order_id,
            paid_amount_cents,
            now,
            self.config.max_grid_slots,
        )
        .await??;

        match &outcome {
            PaidActivationOutcome::Activated(sponsor) => {
                tracing::debug!(
                    sponsor_id = sponsor.id,
                    external_id = %sponsor.external_id,
                    placement = %sponsor.placement,
                    "Staged paid sponsor activation in caller transaction (uncommitted)"
                );
            }
            PaidActivationOutcome::Replayed(sponsor) => {
                tracing::debug!(
                    sponsor_id = sponsor.id,
                    external_id = %sponsor.external_id,
                    status = %sponsor.status,
                    "Observed replayed paid sponsor activation in caller transaction"
                );
            }
            PaidActivationOutcome::RefundRequired(reason) => {
                tracing::warn!(
                    external_id = %external_id,
                    polar_order_id = %order_id,
                    reason = %reason,
                    "Staged refund_required transition in caller transaction (uncommitted)"
                );
            }
        }

        Ok(outcome)
    }

    /// Joins an existing caller-managed transaction to atomically activate a paid booking (for
    /// example committing webhook deduplication and sponsor activation together).
    ///
    /// Note: prefer [`Self::activate_paid_in_tx`] when composing inside a larger transaction; this
    /// method returns `Err(SponsorsError::RefundRequired(_))` after staging `refund_required` in
    /// `tx`, so propagating with `?` will roll back the enclosing transaction.
    pub async fn activate_paid_in(
        &self,
        tx: &mut Transaction<'_>,
        external_id: &str,
        polar_order_id: &str,
        paid_amount_cents: i64,
    ) -> Result<Sponsor, SponsorsError> {
        match self
            .activate_paid_in_tx(tx, external_id, polar_order_id, paid_amount_cents)
            .await?
        {
            PaidActivationOutcome::Activated(sponsor)
            | PaidActivationOutcome::Replayed(sponsor) => Ok(sponsor),
            PaidActivationOutcome::RefundRequired(reason) => {
                Err(SponsorsError::RefundRequired(reason))
            }
        }
    }

    /// Atomically activates a complimentary (unpaid / admin-granted) booking without a Polar order.
    ///
    /// Enforces the exact same spotlight FIFO lock, lifetime lock, and grid capacity invariants as
    /// [`Self::activate_paid`], returning [`SponsorsError::SpotlightLifetimeTaken`] or
    /// [`SponsorsError::GridCapacityFull`] instead of marking `refund_required`.
    pub async fn activate_complimentary(
        &self,
        external_id: &str,
    ) -> Result<Sponsor, SponsorsError> {
        let external_id = validate_external_id(external_id)?;
        let Some(lock_key) = self.lookup_placement_for_lock(&external_id).await? else {
            return Err(SponsorsError::NotFound);
        };

        let max_grid_slots = self.config.max_grid_slots;
        let ext_for_tx = external_id.clone();
        let lock_for_tx = lock_key.clone();

        let tx_res: Result<Result<ActivationOutcome, SponsorsError>, laravel::Error> =
            db::transaction_with_attempts(ACTIVATION_TX_ATTEMPTS, async move |tx| {
                acquire_inventory_lock(tx, &lock_for_tx).await?;
                let now = laravel::now().timestamp();
                activate_complimentary_locked(tx, &ext_for_tx, now, max_grid_slots).await
            })
            .await;

        match tx_res {
            Ok(Ok(ActivationOutcome::Activated(sponsor))) => {
                tracing::info!(
                    sponsor_id = sponsor.id,
                    external_id = %sponsor.external_id,
                    placement = %sponsor.placement,
                    "Activated complimentary sponsor booking"
                );
                Ok(sponsor)
            }
            Ok(Ok(ActivationOutcome::Replayed(sponsor))) => {
                tracing::info!(
                    sponsor_id = sponsor.id,
                    external_id = %sponsor.external_id,
                    "Replayed complimentary sponsor activation"
                );
                Ok(sponsor)
            }
            Ok(Ok(ActivationOutcome::RefundRequired(reason))) => {
                Err(SponsorsError::Conflict(reason))
            }
            Ok(Err(domain_err)) => Err(domain_err),
            Err(db_err) if is_unique_violation(&db_err) => {
                Err(SponsorsError::SpotlightLifetimeTaken)
            }
            Err(db_err) => Err(db_err.into()),
        }
    }

    /// Joins an existing caller-managed transaction to activate a complimentary booking.
    pub async fn activate_complimentary_in(
        &self,
        tx: &mut Transaction<'_>,
        external_id: &str,
    ) -> Result<Sponsor, SponsorsError> {
        let external_id = validate_external_id(external_id)?;
        if tx.driver() == Driver::Sqlite {
            acquire_inventory_lock(tx, SponsorPlacement::Spotlight.as_str()).await?;
        }
        let Some(placement) = lookup_placement_in(tx, &external_id).await? else {
            return Err(SponsorsError::NotFound);
        };
        if tx.driver() != Driver::Sqlite {
            acquire_inventory_lock(tx, &placement).await?;
        }
        let now = laravel::now().timestamp();
        let outcome =
            activate_complimentary_locked(tx, &external_id, now, self.config.max_grid_slots)
                .await??;

        match outcome {
            ActivationOutcome::Activated(sponsor) | ActivationOutcome::Replayed(sponsor) => {
                Ok(sponsor)
            }
            ActivationOutcome::RefundRequired(reason) => Err(SponsorsError::Conflict(reason)),
        }
    }

    /// Cancels a `pending` or `active` booking (`WHERE status IN ('pending', 'active')`).
    ///
    /// Note: canceling a queued spotlight leaves its previously reserved window available for
    /// house fallbacks rather than re-compacting subsequent queued spotlights.
    pub async fn cancel_booking(&self, external_id: &str) -> Result<Sponsor, SponsorsError> {
        let external_id = validate_external_id(external_id)?;
        let now = laravel::now().timestamp();
        let canceled = SponsorStatus::Canceled.as_str();
        let pending = SponsorStatus::Pending.as_str();
        let active = SponsorStatus::Active.as_str();

        let tx_res: Result<Result<Sponsor, SponsorsError>, laravel::Error> =
            db::transaction(async |tx| {
                let updated = db::query!(
                    tx,
                    "UPDATE sponsors
                     SET status = {canceled}, updated_at = {now}
                     WHERE external_id = {external_id}
                       AND status IN ({pending}, {active})"
                )
                .update()
                .await?;

                let Some(fresh) = find_by_external_id_in(tx, &external_id).await? else {
                    return Ok(Err(SponsorsError::NotFound));
                };

                if updated == 0 {
                    return Ok(Err(SponsorsError::Conflict(format!(
                        "booking '{}' has status '{}' and cannot be canceled",
                        fresh.external_id, fresh.status
                    ))));
                }

                Ok(Ok(fresh))
            })
            .await;

        tx_res?
    }

    /// Rejects a `pending` booking during moderation (`WHERE status = 'pending'`).
    pub async fn reject_pending(&self, external_id: &str) -> Result<Sponsor, SponsorsError> {
        let external_id = validate_external_id(external_id)?;
        let now = laravel::now().timestamp();
        let rejected = SponsorStatus::Rejected.as_str();
        let pending = SponsorStatus::Pending.as_str();

        let tx_res: Result<Result<Sponsor, SponsorsError>, laravel::Error> =
            db::transaction(async |tx| {
                let updated = db::query!(
                    tx,
                    "UPDATE sponsors
                     SET status = {rejected}, updated_at = {now}
                     WHERE external_id = {external_id}
                       AND status = {pending}"
                )
                .update()
                .await?;

                let Some(fresh) = find_by_external_id_in(tx, &external_id).await? else {
                    return Ok(Err(SponsorsError::NotFound));
                };

                if updated == 0 {
                    return Ok(Err(SponsorsError::Conflict(format!(
                        "booking '{}' has status '{}' and cannot be rejected",
                        fresh.external_id, fresh.status
                    ))));
                }

                Ok(Ok(fresh))
            })
            .await;

        tx_res?
    }

    /// Marks a `pending` or `active` booking as `refund_required` (idempotent if already
    /// `refund_required`).
    pub async fn mark_refund_required(&self, external_id: &str) -> Result<Sponsor, SponsorsError> {
        let external_id = validate_external_id(external_id)?;
        let now = laravel::now().timestamp();
        let refund_required = SponsorStatus::RefundRequired.as_str();
        let pending = SponsorStatus::Pending.as_str();
        let active = SponsorStatus::Active.as_str();

        let tx_res: Result<Result<Sponsor, SponsorsError>, laravel::Error> =
            db::transaction(async |tx| {
                let updated = db::query!(
                    tx,
                    "UPDATE sponsors
                     SET status = {refund_required}, updated_at = {now}
                     WHERE external_id = {external_id}
                       AND status IN ({pending}, {active})"
                )
                .update()
                .await?;

                let Some(fresh) = find_by_external_id_in(tx, &external_id).await? else {
                    return Ok(Err(SponsorsError::NotFound));
                };

                if updated == 0 && fresh.status != refund_required {
                    return Ok(Err(SponsorsError::Conflict(format!(
                        "booking '{}' has status '{}' and cannot be marked refund_required",
                        fresh.external_id, fresh.status
                    ))));
                }

                Ok(Ok(fresh))
            })
            .await;

        tx_res?
    }

    /// Retires active non-lifetime bookings whose `ends_at` is non-null and `<= now`.
    ///
    /// Schedule this periodically (for example via `laravel::schedule`) so the ledger reflects
    /// ended runs; [`Self::active_slots`] is strictly read-only and already filters out ended rows.
    pub async fn expire_ended(&self) -> Result<u64, SponsorsError> {
        let now = laravel::now().timestamp();
        let now_secs = now.as_second();
        let expired = SponsorStatus::Expired.as_str();
        let active = SponsorStatus::Active.as_str();
        let lifetime = SponsorDuration::Lifetime.as_str();

        let count = db::query!(
            "UPDATE sponsors
             SET status = {expired}, updated_at = {now}
             WHERE status = {active}
               AND duration != {lifetime}
               AND ends_at IS NOT NULL
               AND ends_at <= {now_secs}"
        )
        .update()
        .await?;

        Ok(count)
    }

    /// Expires abandoned `pending` bookings created at or before `now - older_than_secs` so stale
    /// checkouts cannot be activated long after creation.
    pub async fn prune_stale_pending(&self, older_than_secs: i64) -> Result<u64, SponsorsError> {
        if older_than_secs <= 0 {
            return Err(SponsorsError::InvalidInput(
                "older_than_secs must be positive".into(),
            ));
        }

        let now = laravel::now().timestamp();
        let cutoff = Timestamp::from_second(now.as_second().saturating_sub(older_than_secs))
            .unwrap_or(Timestamp::UNIX_EPOCH);
        let expired = SponsorStatus::Expired.as_str();
        let pending = SponsorStatus::Pending.as_str();

        let count = db::query!(
            "UPDATE sponsors
             SET status = {expired}, updated_at = {now}
             WHERE status = {pending}
               AND created_at <= {cutoff}"
        )
        .update()
        .await?;

        Ok(count)
    }

    /// Inspects the current FIFO spotlight queue using a single aggregate query.
    pub async fn spotlight_availability(&self) -> Result<SpotlightAvailability, SponsorsError> {
        let now_secs = laravel::now().timestamp().as_second();
        let active = SponsorStatus::Active.as_str();
        let spotlight = SponsorPlacement::Spotlight.as_str();
        let lifetime = SponsorDuration::Lifetime.as_str();

        let row = db::query!(
            "SELECT
                 COUNT(*) AS queued_count,
                 COALESCE(MAX(CASE WHEN duration = {lifetime} THEN 1 ELSE 0 END), 0) AS lifetime_taken,
                 MAX(CASE WHEN duration != {lifetime} THEN ends_at ELSE NULL END) AS max_end
             FROM sponsors
             WHERE status = {active}
               AND placement = {spotlight}
               AND (duration = {lifetime} OR (ends_at IS NOT NULL AND ends_at > {now_secs}))"
        )
        .select_one()
        .await?;

        Ok(decode_spotlight_aggregate(row.as_ref())?)
    }

    /// Inspects current fixed-capacity grid slot availability.
    pub async fn grid_availability(&self) -> Result<GridAvailability, SponsorsError> {
        let now_secs = laravel::now().timestamp().as_second();
        let active = SponsorStatus::Active.as_str();
        let grid = SponsorPlacement::Grid.as_str();
        let lifetime = SponsorDuration::Lifetime.as_str();

        let count_i64: i64 = db::query!(
            "SELECT COUNT(*) AS cnt FROM sponsors
             WHERE status = {active}
               AND placement = {grid}
               AND (duration = {lifetime} OR (ends_at IS NOT NULL AND ends_at > {now_secs}))"
        )
        .scalar()
        .await?
        .unwrap_or(0);

        let active_count = usize::try_from(count_i64.max(0)).unwrap_or(usize::MAX);
        let max_slots = self.config.max_grid_slots;
        let remaining_slots = max_slots.saturating_sub(active_count);

        Ok(GridAvailability {
            active_count,
            max_slots,
            remaining_slots,
            is_full: active_count >= max_slots,
        })
    }

    /// Strictly read-only query returning the active spotlight and deterministically daily-shuffled
    /// grid sponsors, filling empty slots from `house_fallbacks` when provided.
    ///
    /// Safe to execute against read replicas and concurrent SQLite readers; schedule
    /// [`Self::expire_ended`] separately to mark ended rows `expired` in the ledger.
    pub async fn active_slots(
        &self,
        house_fallbacks: &[HouseSponsor],
    ) -> Result<ActiveSponsors, SponsorsError> {
        let now_secs = laravel::now().timestamp().as_second();
        let utc_day = now_secs.div_euclid(SECONDS_PER_DAY);
        let active = SponsorStatus::Active.as_str();
        let lifetime = SponsorDuration::Lifetime.as_str();

        let sponsors = db::query!(
            "SELECT id, external_id, placement, duration, duration_days, status,
                    name, tagline, url, logo_url, badge, owner_email, owner_user_id,
                    polar_checkout_id, polar_order_id, expected_amount_cents, paid_amount_cents,
                    weight, starts_at, ends_at, created_at, updated_at
             FROM sponsors
             WHERE status = {active}
               AND starts_at IS NOT NULL
               AND starts_at <= {now_secs}
               AND (duration = {lifetime} OR (ends_at IS NOT NULL AND ends_at > {now_secs}))
             ORDER BY starts_at ASC, id ASC"
        )
        .select_as::<Sponsor>()
        .await?;

        let mut paid_spotlight: Option<Sponsor> = None;
        let mut paid_grid: Vec<Sponsor> = Vec::new();
        let mut used_ids: HashSet<String> = HashSet::new();

        for sponsor in sponsors {
            match sponsor.parsed_placement() {
                Some(SponsorPlacement::Spotlight) => {
                    if paid_spotlight.is_none() {
                        used_ids.insert(sponsor.external_id.clone());
                        paid_spotlight = Some(sponsor);
                    }
                }
                Some(SponsorPlacement::Grid) => {
                    used_ids.insert(sponsor.external_id.clone());
                    paid_grid.push(sponsor);
                }
                None => {}
            }
        }

        let ref_tag = self.config.normalized_ref_tag();

        // Paid spotlight wins over house fallbacks.
        let mut spotlight =
            paid_spotlight.map(|s| sponsor_to_view(&s, SponsorPlacement::Spotlight, ref_tag));

        // Sort paid grid sponsors deterministically per UTC day with weighted priority.
        sort_daily_weighted(&mut paid_grid, utc_day, |s| (&s.external_id, s.weight));

        let max_grid = self.config.max_grid_slots;
        let mut grid: Vec<SponsorView> = paid_grid
            .into_iter()
            .take(max_grid)
            .map(|s| sponsor_to_view(&s, SponsorPlacement::Grid, ref_tag))
            .collect();

        // Validate, normalize, and deduplicate house fallbacks once.
        let mut seen_house_ids: HashSet<String> = HashSet::new();
        let mut valid_house: Vec<NormalizedHouse> = Vec::new();
        for raw in house_fallbacks {
            if let Some(norm) = normalize_house_sponsor(raw)
                && seen_house_ids.insert(norm.id.clone())
                && !used_ids.contains(&norm.id)
            {
                valid_house.push(norm);
            }
        }

        // Fill empty spotlight from dedicated Spotlight fallbacks, or general (placement: None) fallbacks.
        if spotlight.is_none() && !valid_house.is_empty() {
            let mut candidates: Vec<&NormalizedHouse> = valid_house
                .iter()
                .filter(|h| h.placement == Some(SponsorPlacement::Spotlight))
                .collect();
            if candidates.is_empty() {
                candidates = valid_house
                    .iter()
                    .filter(|h| h.placement.is_none())
                    .collect();
            }
            sort_daily_weighted(&mut candidates, utc_day, |h| (h.id.as_str(), h.weight));
            if let Some(chosen) = candidates.first().copied() {
                used_ids.insert(chosen.id.clone());
                spotlight = Some(house_to_view(chosen, SponsorPlacement::Spotlight, ref_tag));
            }
        }

        // Fill remaining grid slots up to max_grid_slots without duplicating any already-used ID.
        if grid.len() < max_grid && !valid_house.is_empty() {
            let mut candidates: Vec<&NormalizedHouse> = valid_house
                .iter()
                .filter(|h| {
                    h.placement != Some(SponsorPlacement::Spotlight) && !used_ids.contains(&h.id)
                })
                .collect();
            sort_daily_weighted(&mut candidates, utc_day, |h| (h.id.as_str(), h.weight));

            let needed = max_grid.saturating_sub(grid.len());
            for house in candidates.into_iter().take(needed) {
                used_ids.insert(house.id.clone());
                grid.push(house_to_view(house, SponsorPlacement::Grid, ref_tag));
            }
        }

        Ok(ActiveSponsors {
            spotlight,
            grid,
            utc_day,
        })
    }

    /// Fetches, validates, and optionally caches untagged sponsors from the configured HTTPS JSON
    /// `remote_feed_url`. Returns an empty list when `SPONSORS_REMOTE_FEED_URL` is unset.
    ///
    /// - Enforces an explicit timeout, disables redirects, caps body bytes (`512 KiB`) and item
    ///   count (`<= 100`), and parses items individually so one malformed entry never fails the feed.
    /// - Requires strict `https://` for both `url` and `logo_url` (no relative paths).
    /// - Caches normalized **untagged** entries so changing `SPONSORS_REF_TAG` never serves stale
    ///   referral tags; `ref_tag` is applied at render time inside [`Self::active_slots`].
    /// - Falls back cleanly on cache read/write errors instead of aborting the fetch.
    pub async fn fetch_remote_feed(&self) -> Result<Vec<RemoteSponsor>, SponsorsError> {
        let Some(feed_url) = self
            .config
            .validated_remote_feed_url()
            .map_err(SponsorsError::InvalidConfig)?
        else {
            return Ok(Vec::new());
        };

        let cache_key = format!(
            "sponsors:remote_feed:v2:{}",
            hex::encode(Sha256::digest(feed_url.as_str().as_bytes()))
        );

        if self.config.remote_cache_ttl_secs > 0 {
            match cache::get::<Vec<RemoteSponsor>>(&cache_key).await {
                Ok(Some(cached)) => return Ok(cached),
                Ok(None) => {}
                Err(err) => {
                    tracing::warn!(error = %err, "Sponsor remote feed cache read failed; falling back to upstream");
                }
            }
        }

        let body = task::timeout(10.seconds(), async {
            let response = client::get(feed_url.as_str())
                .accept_json()
                .timeout(10.seconds())
                .configure_transport(|t| t.redirect(client::reqwest::redirect::Policy::none()))
                .stream()
                .await
                .map_err(|err| {
                    tracing::warn!(error = %err, "Failed to fetch remote sponsor feed");
                    SponsorsError::RemoteFeedError("upstream request failed".into())
                })?;

            if !response.successful() {
                return Err(SponsorsError::RemoteFeedError(format!(
                    "remote feed returned HTTP {}",
                    response.status().as_u16()
                )));
            }

            if let Some(content_len) = response
                .header("content-length")
                .and_then(|v| v.trim().parse::<u64>().ok())
                && content_len > MAX_REMOTE_FEED_BYTES as u64
            {
                return Err(SponsorsError::RemoteFeedError(format!(
                    "remote feed body exceeds {MAX_REMOTE_FEED_BYTES} byte limit"
                )));
            }

            let mut chunks = response.chunks();
            let mut body = Vec::new();
            while let Some(chunk_res) = chunks.next().await {
                let chunk = chunk_res.map_err(|err| {
                    tracing::warn!(error = %err, "Failed while reading remote sponsor feed body");
                    SponsorsError::RemoteFeedError("upstream request failed".into())
                })?;
                if chunk.len() > MAX_REMOTE_FEED_BYTES.saturating_sub(body.len()) {
                    return Err(SponsorsError::RemoteFeedError(format!(
                        "remote feed body exceeds {MAX_REMOTE_FEED_BYTES} byte limit"
                    )));
                }
                body.extend_from_slice(&chunk);
            }

            Ok(body)
        })
        .await
        .map_err(|_| {
            tracing::warn!("Timed out while fetching remote sponsor feed");
            SponsorsError::RemoteFeedError("upstream request timed out".into())
        })??;

        let envelope: RemoteFeedEnvelope = serde_json::from_slice(&body).map_err(|err| {
            tracing::warn!(error = %err, "Failed to decode remote sponsor feed envelope");
            SponsorsError::RemoteFeedError("invalid JSON feed envelope".into())
        })?;

        let bounded = match envelope {
            RemoteFeedEnvelope::List(list)
            | RemoteFeedEnvelope::SponsorsKey { sponsors: list }
            | RemoteFeedEnvelope::DataKey { data: list } => list,
        };
        if bounded.truncated > 0 {
            tracing::warn!(
                max_items = MAX_REMOTE_FEED_ITEMS,
                dropped = bounded.truncated,
                "Truncated remote sponsor feed to maximum item cap"
            );
        }

        let mut sanitized = Vec::with_capacity(bounded.items.len());
        let mut seen_ids: HashSet<String> = HashSet::new();
        let mut warn_count = 0usize;

        for (idx, maybe_item) in bounded.items.into_iter().enumerate() {
            let Some(mut item) = maybe_item else {
                if warn_count < MAX_REMOTE_FEED_WARNINGS {
                    warn_count += 1;
                    tracing::warn!(index = idx, "Skipping malformed remote sponsor entry");
                }
                continue;
            };

            let Ok(name) = validate_text("name", &item.name, 1, MAX_NAME_CHARS) else {
                if warn_count < MAX_REMOTE_FEED_WARNINGS {
                    warn_count += 1;
                    tracing::warn!(index = idx, "Skipping remote sponsor with invalid name");
                }
                continue;
            };

            let validated_url = match validate_https_url(&item.url) {
                Ok(parsed) => parsed.to_string(),
                Err(reason) => {
                    if warn_count < MAX_REMOTE_FEED_WARNINGS {
                        warn_count += 1;
                        tracing::warn!(index = idx, reason = %reason, "Skipping remote sponsor with unsafe URL");
                    }
                    continue;
                }
            };

            // Remote feed logos MUST be strict https:// URLs (never root-relative paths).
            let validated_logo = match item.logo_url.as_deref().map(str::trim) {
                Some(raw) if !raw.is_empty() => match validate_logo_url(raw) {
                    Ok(valid) => Some(valid),
                    Err(reason) => {
                        if warn_count < MAX_REMOTE_FEED_WARNINGS {
                            warn_count += 1;
                            tracing::warn!(index = idx, reason = %reason, "Dropping unsafe remote sponsor logo_url");
                        }
                        None
                    }
                },
                _ => None,
            };

            // Reject unknown explicit placements rather than broadening to spotlight eligibility.
            let validated_placement = match item.placement.as_deref().map(str::trim) {
                Some(raw) if !raw.is_empty() => match SponsorPlacement::parse(raw) {
                    Some(parsed) => Some(parsed.as_str().to_owned()),
                    None => {
                        if warn_count < MAX_REMOTE_FEED_WARNINGS {
                            warn_count += 1;
                            tracing::warn!(
                                index = idx,
                                "Skipping remote sponsor with unknown placement"
                            );
                        }
                        continue;
                    }
                },
                _ => None,
            };

            let id = match item.id.trim() {
                "" => format!(
                    "remote:{}",
                    &hex::encode(Sha256::digest(validated_url.as_bytes()))[..16]
                ),
                raw => match validate_external_id(raw) {
                    Ok(valid) => valid,
                    Err(_) => {
                        if warn_count < MAX_REMOTE_FEED_WARNINGS {
                            warn_count += 1;
                            tracing::warn!(index = idx, "Skipping remote sponsor with invalid id");
                        }
                        continue;
                    }
                },
            };

            if !seen_ids.insert(id.clone()) {
                continue;
            }

            let tagline = sanitize_optional_text(&item.tagline, MAX_TAGLINE_CHARS);
            let badge = item
                .badge
                .as_deref()
                .map(|b| sanitize_optional_text(b, MAX_BADGE_CHARS))
                .filter(|b| !b.is_empty());

            item.id = id;
            item.name = name;
            item.tagline = tagline;
            // Cache and return UNTAGGED canonical URL; ref_tag is applied at view render time.
            item.url = validated_url;
            item.logo_url = validated_logo;
            item.badge = badge;
            item.placement = validated_placement;
            item.weight = item.weight.clamp(MIN_WEIGHT, MAX_WEIGHT);

            sanitized.push(item);
        }

        if self.config.remote_cache_ttl_secs > 0
            && let Err(err) = cache::put(
                &cache_key,
                &sanitized,
                Duration::from_secs(self.config.remote_cache_ttl_secs),
            )
            .await
        {
            tracing::warn!(error = %err, "Sponsor remote feed cache write failed");
        }

        Ok(sanitized)
    }

    pub async fn find_by_external_id(
        &self,
        external_id: &str,
    ) -> Result<Option<Sponsor>, SponsorsError> {
        let external_id = validate_external_id(external_id)?;
        db::query!(
            "SELECT id, external_id, placement, duration, duration_days, status,
                    name, tagline, url, logo_url, badge, owner_email, owner_user_id,
                    polar_checkout_id, polar_order_id, expected_amount_cents, paid_amount_cents,
                    weight, starts_at, ends_at, created_at, updated_at
             FROM sponsors
             WHERE external_id = {external_id}
             LIMIT 1"
        )
        .select_one_as::<Sponsor>()
        .await
        .map_err(Into::into)
    }

    pub async fn find_by_checkout_id(
        &self,
        polar_checkout_id: &str,
    ) -> Result<Option<Sponsor>, SponsorsError> {
        let checkout_id =
            validate_identifier("polar_checkout_id", polar_checkout_id, MAX_ID_BYTES)?;
        db::query!(
            "SELECT id, external_id, placement, duration, duration_days, status,
                    name, tagline, url, logo_url, badge, owner_email, owner_user_id,
                    polar_checkout_id, polar_order_id, expected_amount_cents, paid_amount_cents,
                    weight, starts_at, ends_at, created_at, updated_at
             FROM sponsors
             WHERE polar_checkout_id = {checkout_id}
             LIMIT 1"
        )
        .select_one_as::<Sponsor>()
        .await
        .map_err(Into::into)
    }

    pub async fn find_by_order_id(
        &self,
        polar_order_id: &str,
    ) -> Result<Option<Sponsor>, SponsorsError> {
        let order_id = validate_identifier("polar_order_id", polar_order_id, MAX_ID_BYTES)?;
        db::query!(
            "SELECT id, external_id, placement, duration, duration_days, status,
                    name, tagline, url, logo_url, badge, owner_email, owner_user_id,
                    polar_checkout_id, polar_order_id, expected_amount_cents, paid_amount_cents,
                    weight, starts_at, ends_at, created_at, updated_at
             FROM sponsors
             WHERE polar_order_id = {order_id}
             LIMIT 1"
        )
        .select_one_as::<Sponsor>()
        .await
        .map_err(Into::into)
    }

    /// Lists bookings owned by `owner_user_id`, ordered newest first (capped at 100 rows; use
    /// [`Self::list_for_owner_paginated`] for explicit pagination).
    pub async fn list_for_owner(&self, owner_user_id: &str) -> Result<Vec<Sponsor>, SponsorsError> {
        self.list_for_owner_paginated(owner_user_id, DEFAULT_OWNER_LIST_LIMIT, 0)
            .await
    }

    /// Lists bookings owned by `owner_user_id` with bounded pagination (`limit` clamped `1..=200`).
    pub async fn list_for_owner_paginated(
        &self,
        owner_user_id: &str,
        limit: i64,
        offset: i64,
    ) -> Result<Vec<Sponsor>, SponsorsError> {
        let owner_id = validate_identifier("owner_user_id", owner_user_id, MAX_ID_BYTES)?;
        let limit = limit.clamp(1, MAX_OWNER_LIST_LIMIT);
        let offset = offset.max(0);
        db::query!(
            "SELECT id, external_id, placement, duration, duration_days, status,
                    name, tagline, url, logo_url, badge, owner_email, owner_user_id,
                    polar_checkout_id, polar_order_id, expected_amount_cents, paid_amount_cents,
                    weight, starts_at, ends_at, created_at, updated_at
             FROM sponsors
             WHERE owner_user_id = {owner_id}
             ORDER BY created_at DESC, id DESC
             LIMIT {limit} OFFSET {offset}"
        )
        .select_as::<Sponsor>()
        .await
        .map_err(Into::into)
    }

    async fn lookup_placement_for_lock(
        &self,
        external_id: &str,
    ) -> Result<Option<String>, SponsorsError> {
        let placement: Option<String> =
            db::query!("SELECT placement FROM sponsors WHERE external_id = {external_id} LIMIT 1")
                .scalar()
                .await?;
        Ok(placement)
    }
}

async fn lookup_placement_in(
    tx: &mut Transaction<'_>,
    external_id: &str,
) -> Result<Option<String>, laravel::Error> {
    db::query!(
        tx,
        "SELECT placement FROM sponsors WHERE external_id = {external_id} LIMIT 1"
    )
    .scalar()
    .await
}

/// Acquires an exclusive placement lock row inside `tx`.
///
/// On PostgreSQL this takes a row-level exclusive lock on `sponsor_inventory_locks` even when the
/// `sponsors` table is empty. On SQLite, running this `UPDATE` as the very first statement in the
/// transaction upgrades immediately to a write lock (respecting `busy_timeout`).
async fn acquire_inventory_lock(
    tx: &mut Transaction<'_>,
    lock_key: &str,
) -> Result<(), laravel::Error> {
    let updated = db::query!(
        tx,
        "UPDATE sponsor_inventory_locks
         SET version = version + 1
         WHERE lock_key = {lock_key}"
    )
    .update()
    .await?;

    if updated == 0 {
        db::query!(
            tx,
            "INSERT INTO sponsor_inventory_locks (lock_key, version)
             VALUES ({lock_key}, 0)
             ON CONFLICT (lock_key) DO NOTHING"
        )
        .insert()
        .await?;

        db::query!(
            tx,
            "UPDATE sponsor_inventory_locks
             SET version = version + 1
             WHERE lock_key = {lock_key}"
        )
        .update()
        .await?;
    }

    Ok(())
}

async fn find_by_external_id_in(
    tx: &mut Transaction<'_>,
    external_id: &str,
) -> Result<Option<Sponsor>, laravel::Error> {
    db::query!(
        tx,
        "SELECT id, external_id, placement, duration, duration_days, status,
                name, tagline, url, logo_url, badge, owner_email, owner_user_id,
                polar_checkout_id, polar_order_id, expected_amount_cents, paid_amount_cents,
                weight, starts_at, ends_at, created_at, updated_at
         FROM sponsors
         WHERE external_id = {external_id}
         LIMIT 1"
    )
    .select_one_as::<Sponsor>()
    .await
}

async fn find_by_id_in(
    tx: &mut Transaction<'_>,
    id: i64,
) -> Result<Option<Sponsor>, laravel::Error> {
    db::query!(
        tx,
        "SELECT id, external_id, placement, duration, duration_days, status,
                name, tagline, url, logo_url, badge, owner_email, owner_user_id,
                polar_checkout_id, polar_order_id, expected_amount_cents, paid_amount_cents,
                weight, starts_at, ends_at, created_at, updated_at
         FROM sponsors
         WHERE id = {id}
         LIMIT 1"
    )
    .select_one_as::<Sponsor>()
    .await
}

async fn find_by_order_id_in(
    tx: &mut Transaction<'_>,
    order_id: &str,
) -> Result<Option<Sponsor>, laravel::Error> {
    db::query!(
        tx,
        "SELECT id, external_id, placement, duration, duration_days, status,
                name, tagline, url, logo_url, badge, owner_email, owner_user_id,
                polar_checkout_id, polar_order_id, expected_amount_cents, paid_amount_cents,
                weight, starts_at, ends_at, created_at, updated_at
         FROM sponsors
         WHERE polar_order_id = {order_id}
         LIMIT 1"
    )
    .select_one_as::<Sponsor>()
    .await
}

async fn find_by_external_id_for_update_in(
    tx: &mut Transaction<'_>,
    external_id: &str,
) -> Result<Option<Sponsor>, laravel::Error> {
    if tx.driver() == Driver::Sqlite {
        return find_by_external_id_in(tx, external_id).await;
    }

    db::query!(
        tx,
        "SELECT id, external_id, placement, duration, duration_days, status,
                name, tagline, url, logo_url, badge, owner_email, owner_user_id,
                polar_checkout_id, polar_order_id, expected_amount_cents, paid_amount_cents,
                weight, starts_at, ends_at, created_at, updated_at
         FROM sponsors
         WHERE external_id = {external_id}
         LIMIT 1
         FOR UPDATE"
    )
    .select_one_as::<Sponsor>()
    .await
}

fn unstarted_late_payment_reason(booking: &Sponsor) -> Option<String> {
    if booking.starts_at.is_some() || booking.polar_order_id.is_some() {
        return None;
    }
    match booking.parsed_status() {
        Some(SponsorStatus::Expired) => Some("booking expired before payment completed".into()),
        Some(SponsorStatus::Canceled) => {
            Some("booking was canceled before payment completed".into())
        }
        Some(SponsorStatus::Rejected) => {
            Some("booking was rejected before payment completed".into())
        }
        _ => None,
    }
}

fn is_matching_paid_replay(booking: &Sponsor, order_id: &str, paid_amount_cents: i64) -> bool {
    matches!(
        booking.parsed_status(),
        Some(SponsorStatus::Active | SponsorStatus::Expired)
    ) && booking.polar_order_id.as_deref() == Some(order_id)
        && booking.paid_amount_cents == Some(paid_amount_cents)
}

async fn activate_paid_locked(
    tx: &mut Transaction<'_>,
    external_id: &str,
    order_id: &str,
    paid_amount_cents: i64,
    now: Timestamp,
    max_grid_slots: usize,
) -> Result<Result<ActivationOutcome, SponsorsError>, laravel::Error> {
    let now_secs = now.as_second();

    // 1. Order-to-booking binding check: NEVER return another booking when external_id differs!
    if let Some(existing) = find_by_order_id_in(tx, order_id).await? {
        if existing.external_id != external_id {
            return Ok(Err(SponsorsError::Conflict(
                "polar_order_id is already bound to a different booking".into(),
            )));
        }
        if existing.status == SponsorStatus::RefundRequired.as_str() {
            if existing.paid_amount_cents == Some(paid_amount_cents) {
                return Ok(Ok(ActivationOutcome::RefundRequired(
                    "booking is already marked refund_required for this order".into(),
                )));
            }
            return Ok(Err(SponsorsError::Conflict(format!(
                "polar_order_id replay for booking '{}' has mismatched paid_amount_cents",
                existing.external_id
            ))));
        }
        if is_matching_paid_replay(&existing, order_id, paid_amount_cents) {
            return Ok(Ok(ActivationOutcome::Replayed(existing)));
        }
        return Ok(Err(SponsorsError::Conflict(format!(
            "polar_order_id replay for booking '{}' does not match committed status or payment amount",
            existing.external_id
        ))));
    }

    // 2. Look up and row-lock the requested booking by external_id so concurrent pruning,
    // cancellation, or rejection cannot race between the initial read and conditional update.
    let Some(booking) = find_by_external_id_for_update_in(tx, external_id).await? else {
        return Ok(Err(SponsorsError::NotFound));
    };

    // 3. Check already-active / already-expired / non-pending bookings.
    if booking.status == SponsorStatus::Active.as_str() {
        if is_matching_paid_replay(&booking, order_id, paid_amount_cents) {
            return Ok(Ok(ActivationOutcome::Replayed(booking)));
        }
        return Ok(Err(SponsorsError::Conflict(format!(
            "booking '{}' is already active under a different order",
            booking.external_id
        ))));
    }

    if is_matching_paid_replay(&booking, order_id, paid_amount_cents) {
        return Ok(Ok(ActivationOutcome::Replayed(booking)));
    }

    if let Some(reason) = unstarted_late_payment_reason(&booking) {
        return record_refund_required_in(
            tx,
            &booking,
            booking.status.as_str(),
            true,
            order_id,
            paid_amount_cents,
            now,
            reason,
        )
        .await;
    }

    if booking.status != SponsorStatus::Pending.as_str() {
        return Ok(Err(SponsorsError::Conflict(format!(
            "booking '{}' has status '{}' and cannot be activated",
            booking.external_id, booking.status
        ))));
    }

    // 4. Verify paid amount against expected_amount_cents when configured on the booking.
    if let Some(expected_cents) = booking.expected_amount_cents
        && paid_amount_cents < expected_cents
    {
        return Ok(Err(SponsorsError::Underpayment {
            expected_cents,
            paid_cents: paid_amount_cents,
        }));
    }

    // 5. Parse placement and duration strictly (fail closed on corrupt rows).
    let Some(placement) = booking.parsed_placement() else {
        return Ok(Err(SponsorsError::Conflict(format!(
            "booking '{}' has unsupported placement '{}'",
            booking.external_id, booking.placement
        ))));
    };
    let duration = match booking.parsed_duration() {
        Ok(dur) => dur,
        Err(reason) => return Ok(Err(SponsorsError::Conflict(reason))),
    };
    let duration_days = match duration.duration_days() {
        Ok(days) => days,
        Err(reason) => return Ok(Err(SponsorsError::Conflict(reason))),
    };

    // 6. Check inventory capacity / FIFO queue under the placement lock.
    let starts_at = match placement {
        SponsorPlacement::Spotlight => match compute_spotlight_start_in(tx, now_secs).await? {
            Ok(start) => start,
            Err(reason) => {
                return record_refund_required_in(
                    tx,
                    &booking,
                    SponsorStatus::Pending.as_str(),
                    false,
                    order_id,
                    paid_amount_cents,
                    now,
                    reason,
                )
                .await;
            }
        },
        SponsorPlacement::Grid => {
            let active_grid = count_active_grid_in(tx, now_secs).await?;
            if active_grid >= max_grid_slots {
                return record_refund_required_in(
                    tx,
                    &booking,
                    SponsorStatus::Pending.as_str(),
                    false,
                    order_id,
                    paid_amount_cents,
                    now,
                    "all grid sponsor slots are currently full".into(),
                )
                .await;
            }
            now_secs
        }
    };

    let ends_at = if duration == SponsorDuration::Lifetime {
        None
    } else {
        duration_days
            .map(|days| starts_at.saturating_add(i64::from(days).saturating_mul(SECONDS_PER_DAY)))
    };

    let booking_id = booking.id;
    let active_status = SponsorStatus::Active.as_str();
    let pending_status = SponsorStatus::Pending.as_str();

    let updated = db::query!(
        tx,
        "UPDATE sponsors
         SET status = {active_status},
             starts_at = {starts_at},
             ends_at = {ends_at},
             polar_order_id = {order_id},
             paid_amount_cents = {paid_amount_cents},
             updated_at = {now}
         WHERE id = {booking_id} AND status = {pending_status}"
    )
    .update()
    .await?;

    if updated == 0 {
        // Re-read the booking on concurrent race: return idempotent Ok if already active with
        // the exact same order and paid amount, or reconcile if concurrently pruned/canceled/rejected.
        if let Some(fresh) = find_by_id_in(tx, booking_id).await? {
            if is_matching_paid_replay(&fresh, order_id, paid_amount_cents) {
                return Ok(Ok(ActivationOutcome::Replayed(fresh)));
            }
            if let Some(reason) = unstarted_late_payment_reason(&fresh) {
                return record_refund_required_in(
                    tx,
                    &fresh,
                    fresh.status.as_str(),
                    true,
                    order_id,
                    paid_amount_cents,
                    now,
                    reason,
                )
                .await;
            }
        }
        return Ok(Err(SponsorsError::Conflict(format!(
            "booking '{}' changed state concurrently during activation",
            booking.external_id
        ))));
    }

    let Some(fresh) = find_by_id_in(tx, booking_id).await? else {
        return Ok(Err(SponsorsError::NotFound));
    };
    Ok(Ok(ActivationOutcome::Activated(fresh)))
}

#[allow(clippy::too_many_arguments)]
async fn record_refund_required_in(
    tx: &mut Transaction<'_>,
    booking: &Sponsor,
    expected_status: &str,
    require_unstarted: bool,
    order_id: &str,
    paid_amount_cents: i64,
    now: Timestamp,
    reason: String,
) -> Result<Result<ActivationOutcome, SponsorsError>, laravel::Error> {
    let refund_status = SponsorStatus::RefundRequired.as_str();
    let booking_id = booking.id;
    let updated = if require_unstarted {
        db::query!(
            tx,
            "UPDATE sponsors
             SET status = {refund_status},
                 polar_order_id = {order_id},
                 paid_amount_cents = {paid_amount_cents},
                 updated_at = {now}
             WHERE id = {booking_id}
               AND status = {expected_status}
               AND starts_at IS NULL
               AND polar_order_id IS NULL"
        )
        .update()
        .await?
    } else {
        db::query!(
            tx,
            "UPDATE sponsors
             SET status = {refund_status},
                 polar_order_id = {order_id},
                 paid_amount_cents = {paid_amount_cents},
                 updated_at = {now}
             WHERE id = {booking_id} AND status = {expected_status}"
        )
        .update()
        .await?
    };

    if updated > 0 {
        return Ok(Ok(ActivationOutcome::RefundRequired(reason)));
    }

    if let Some(fresh) = find_by_id_in(tx, booking_id).await? {
        if fresh.status == refund_status
            && fresh.polar_order_id.as_deref() == Some(order_id)
            && fresh.paid_amount_cents == Some(paid_amount_cents)
        {
            return Ok(Ok(ActivationOutcome::RefundRequired(reason)));
        }
        if !require_unstarted
            && let Some(late_reason) = unstarted_late_payment_reason(&fresh)
        {
            let reconciled = db::query!(
                tx,
                "UPDATE sponsors
                 SET status = {refund_status},
                     polar_order_id = {order_id},
                     paid_amount_cents = {paid_amount_cents},
                     updated_at = {now}
                 WHERE id = {booking_id}
                   AND status = {fresh.status}
                   AND starts_at IS NULL
                   AND polar_order_id IS NULL"
            )
            .update()
            .await?;
            if reconciled > 0 {
                return Ok(Ok(ActivationOutcome::RefundRequired(late_reason)));
            }
        }
    }

    Ok(Err(SponsorsError::Conflict(format!(
        "booking '{}' changed state concurrently during activation",
        booking.external_id
    ))))
}

async fn activate_complimentary_locked(
    tx: &mut Transaction<'_>,
    external_id: &str,
    now: Timestamp,
    max_grid_slots: usize,
) -> Result<Result<ActivationOutcome, SponsorsError>, laravel::Error> {
    let now_secs = now.as_second();

    let Some(booking) = find_by_external_id_for_update_in(tx, external_id).await? else {
        return Ok(Err(SponsorsError::NotFound));
    };

    if booking.status == SponsorStatus::Active.as_str() {
        if booking.polar_order_id.is_none() && booking.paid_amount_cents.is_none() {
            return Ok(Ok(ActivationOutcome::Replayed(booking)));
        }
        return Ok(Err(SponsorsError::Conflict(format!(
            "booking '{}' is already active as a paid booking",
            booking.external_id
        ))));
    }

    if booking.status != SponsorStatus::Pending.as_str() {
        return Ok(Err(SponsorsError::Conflict(format!(
            "booking '{}' has status '{}' and cannot be activated",
            booking.external_id, booking.status
        ))));
    }

    let Some(placement) = booking.parsed_placement() else {
        return Ok(Err(SponsorsError::Conflict(format!(
            "booking '{}' has unsupported placement '{}'",
            booking.external_id, booking.placement
        ))));
    };
    let duration = match booking.parsed_duration() {
        Ok(dur) => dur,
        Err(reason) => return Ok(Err(SponsorsError::Conflict(reason))),
    };
    let duration_days = match duration.duration_days() {
        Ok(days) => days,
        Err(reason) => return Ok(Err(SponsorsError::Conflict(reason))),
    };

    let starts_at = match placement {
        SponsorPlacement::Spotlight => match compute_spotlight_start_in(tx, now_secs).await? {
            Ok(start) => start,
            Err(_) => return Ok(Err(SponsorsError::SpotlightLifetimeTaken)),
        },
        SponsorPlacement::Grid => {
            let active_grid = count_active_grid_in(tx, now_secs).await?;
            if active_grid >= max_grid_slots {
                return Ok(Err(SponsorsError::GridCapacityFull));
            }
            now_secs
        }
    };

    let ends_at = if duration == SponsorDuration::Lifetime {
        None
    } else {
        duration_days
            .map(|days| starts_at.saturating_add(i64::from(days).saturating_mul(SECONDS_PER_DAY)))
    };

    let booking_id = booking.id;
    let active_status = SponsorStatus::Active.as_str();
    let pending_status = SponsorStatus::Pending.as_str();

    let updated = db::query!(
        tx,
        "UPDATE sponsors
         SET status = {active_status},
             starts_at = {starts_at},
             ends_at = {ends_at},
             updated_at = {now}
         WHERE id = {booking_id} AND status = {pending_status}"
    )
    .update()
    .await?;

    if updated == 0 {
        if let Some(fresh) = find_by_id_in(tx, booking_id).await?
            && fresh.status == active_status
            && fresh.polar_order_id.is_none()
            && fresh.paid_amount_cents.is_none()
        {
            return Ok(Ok(ActivationOutcome::Replayed(fresh)));
        }
        return Ok(Err(SponsorsError::Conflict(format!(
            "booking '{}' changed state concurrently during activation",
            booking.external_id
        ))));
    }

    let Some(fresh) = find_by_id_in(tx, booking_id).await? else {
        return Ok(Err(SponsorsError::NotFound));
    };
    Ok(Ok(ActivationOutcome::Activated(fresh)))
}

fn decode_spotlight_aggregate(
    row: Option<&laravel::db::Row>,
) -> Result<SpotlightAvailability, laravel::Error> {
    let Some(row) = row else {
        return Ok(SpotlightAvailability {
            lifetime_taken: false,
            next_free_at: None,
            queued_count: 0,
        });
    };
    let queued_i64: i64 = row.try_get("queued_count")?;
    let lifetime_flag: i64 = row.try_get("lifetime_taken")?;
    let max_end: Option<i64> = row.try_get("max_end")?;
    let lifetime_taken = lifetime_flag != 0;
    let queued_count = usize::try_from(queued_i64.max(0)).unwrap_or(usize::MAX);
    Ok(SpotlightAvailability {
        lifetime_taken,
        next_free_at: if lifetime_taken { None } else { max_end },
        queued_count,
    })
}

async fn compute_spotlight_start_in(
    tx: &mut Transaction<'_>,
    now_secs: i64,
) -> Result<Result<i64, String>, laravel::Error> {
    let active = SponsorStatus::Active.as_str();
    let spotlight = SponsorPlacement::Spotlight.as_str();
    let lifetime = SponsorDuration::Lifetime.as_str();

    let row = db::query!(
        tx,
        "SELECT
             COUNT(*) AS queued_count,
             COALESCE(MAX(CASE WHEN duration = {lifetime} THEN 1 ELSE 0 END), 0) AS lifetime_taken,
             MAX(CASE WHEN duration != {lifetime} THEN ends_at ELSE NULL END) AS max_end
         FROM sponsors
         WHERE status = {active}
           AND placement = {spotlight}
           AND (duration = {lifetime} OR (ends_at IS NOT NULL AND ends_at > {now_secs}))"
    )
    .select_one()
    .await?;

    let availability = decode_spotlight_aggregate(row.as_ref())?;
    if availability.lifetime_taken {
        return Ok(Err(
            "spotlight slot is permanently claimed by a lifetime sponsor".into(),
        ));
    }

    Ok(Ok(availability
        .next_free_at
        .map_or(now_secs, |end| end.max(now_secs))))
}

async fn count_active_grid_in(
    tx: &mut Transaction<'_>,
    now_secs: i64,
) -> Result<usize, laravel::Error> {
    let active = SponsorStatus::Active.as_str();
    let grid = SponsorPlacement::Grid.as_str();
    let lifetime = SponsorDuration::Lifetime.as_str();

    let count_i64: i64 = db::query!(
        tx,
        "SELECT COUNT(*) AS cnt FROM sponsors
         WHERE status = {active}
           AND placement = {grid}
           AND (duration = {lifetime} OR (ends_at IS NOT NULL AND ends_at > {now_secs}))"
    )
    .scalar()
    .await?
    .unwrap_or(0);

    Ok(usize::try_from(count_i64.max(0)).unwrap_or(usize::MAX))
}

/// Safely appends `?ref=<ref_tag>` (or `&ref=<ref_tag>`) to an outbound `https://` URL via
/// [`url::Url`] without clobbering existing query parameters, fragments, or an existing `ref`
/// parameter. Root-relative links (such as `/advertise`) and non-HTTPS strings are returned
/// unchanged.
pub fn with_ref_param(raw_url: &str, ref_tag: &str) -> String {
    let tag = ref_tag.trim();
    if tag.is_empty() {
        return raw_url.to_owned();
    }

    let Ok(mut parsed) = Url::parse(raw_url) else {
        return raw_url.to_owned();
    };
    if parsed.scheme() != "https" {
        return raw_url.to_owned();
    }

    if parsed.query_pairs().any(|(key, _)| key == "ref") {
        return parsed.to_string();
    }

    parsed.query_pairs_mut().append_pair("ref", tag);
    parsed.to_string()
}

/// Deterministic daily weighted score derived from `SHA-256(utc_day || ":" || id)`.
///
/// Uses Efraimidis-Spirakis weighted sampling (`ln(u) / weight`, sorted descending) with 52 random
/// bits plus a half-unit offset (`((raw >> 12) as f64 + 0.5) / 2^52`) so `u` is guaranteed strictly
/// inside `(0.0, 1.0)` in IEEE-754 `f64` for every `u64` value (including `0` and `u64::MAX`),
/// ensuring `ln(u)` is always finite and strictly negative.
pub fn daily_weighted_score(utc_day: i64, id: &str, weight: i32) -> (f64, u64) {
    let mut hasher = Sha256::new();
    hasher.update(utc_day.to_string().as_bytes());
    hasher.update(b":");
    hasher.update(id.as_bytes());
    let digest = hasher.finalize();

    let raw = u64::from_be_bytes([
        digest[0], digest[1], digest[2], digest[3], digest[4], digest[5], digest[6], digest[7],
    ]);
    let u = (((raw >> 12) as f64) + 0.5) / ((1u64 << 52) as f64);
    let effective_weight = f64::from(weight.clamp(MIN_WEIGHT, MAX_WEIGHT));
    (u.ln() / effective_weight, raw)
}

#[derive(Copy, Clone, PartialEq)]
struct DescendingScore(f64);

impl Eq for DescendingScore {}

impl PartialOrd for DescendingScore {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for DescendingScore {
    fn cmp(&self, other: &Self) -> Ordering {
        other.0.total_cmp(&self.0)
    }
}

fn sort_daily_weighted<T, F>(items: &mut [T], utc_day: i64, key_fn: F)
where
    F: Fn(&T) -> (&str, i32),
{
    items.sort_by_cached_key(|item| {
        let (id, weight) = key_fn(item);
        let (score, raw) = daily_weighted_score(utc_day, id, weight);
        (
            DescendingScore(score),
            std::cmp::Reverse(raw),
            id.to_owned(),
        )
    });
}

struct NormalizedHouse {
    id: String,
    name: String,
    tagline: String,
    url: String,
    logo_url: Option<String>,
    badge: Option<String>,
    placement: Option<SponsorPlacement>,
    weight: i32,
}

fn normalize_house_sponsor(house: &HouseSponsor) -> Option<NormalizedHouse> {
    let id = match validate_external_id(house.id.trim()) {
        Ok(id) => id,
        Err(_) => {
            tracing::warn!("Skipping house sponsor with invalid id");
            return None;
        }
    };
    let name = match validate_text("name", &house.name, 1, MAX_NAME_CHARS) {
        Ok(name) => name,
        Err(_) => {
            tracing::warn!(house_id = %id, "Skipping house sponsor with invalid name");
            return None;
        }
    };
    let tagline = sanitize_optional_text(&house.tagline, MAX_TAGLINE_CHARS);
    let url = match validate_house_url(&house.url) {
        Ok(valid) => valid,
        Err(reason) => {
            tracing::warn!(house_id = %id, reason = %reason, "Skipping house sponsor with invalid URL");
            return None;
        }
    };
    let logo_url = match house.logo_url.as_deref().map(str::trim) {
        Some(raw) if !raw.is_empty() => match validate_house_logo_url(raw) {
            Ok(valid) => Some(valid),
            Err(reason) => {
                tracing::warn!(house_id = %id, reason = %reason, "Skipping house sponsor with invalid logo_url");
                return None;
            }
        },
        _ => None,
    };
    let badge = house
        .badge
        .as_deref()
        .map(|b| sanitize_optional_text(b, MAX_BADGE_CHARS))
        .filter(|b| !b.is_empty());

    Some(NormalizedHouse {
        id,
        name,
        tagline,
        url,
        logo_url,
        badge,
        placement: house.placement,
        weight: house.weight.clamp(MIN_WEIGHT, MAX_WEIGHT),
    })
}

fn sponsor_to_view(
    sponsor: &Sponsor,
    placement: SponsorPlacement,
    ref_tag: Option<&str>,
) -> SponsorView {
    let canonical_url = validate_https_url(&sponsor.url)
        .map(String::from)
        .unwrap_or_else(|_| sponsor.url.clone());
    let url = match ref_tag {
        Some(tag) => with_ref_param(&canonical_url, tag),
        None => canonical_url,
    };
    let logo_url = sponsor
        .logo_url
        .as_deref()
        .and_then(|raw| validate_logo_url(raw).ok());
    SponsorView {
        id: sponsor.external_id.clone(),
        name: sponsor.name.clone(),
        tagline: sponsor.tagline.clone(),
        url,
        logo_url,
        badge: sponsor.badge.clone(),
        placement,
        weight: sponsor.weight.clamp(MIN_WEIGHT, MAX_WEIGHT),
        is_house: false,
    }
}

fn house_to_view(
    house: &NormalizedHouse,
    placement: SponsorPlacement,
    ref_tag: Option<&str>,
) -> SponsorView {
    let url = match ref_tag {
        Some(tag) if house.url.starts_with("https://") => with_ref_param(&house.url, tag),
        _ => house.url.clone(),
    };
    SponsorView {
        id: house.id.clone(),
        name: house.name.clone(),
        tagline: house.tagline.clone(),
        url,
        logo_url: house.logo_url.clone(),
        badge: house.badge.clone(),
        placement,
        weight: house.weight,
        is_house: true,
    }
}

fn validate_external_id(raw: &str) -> Result<String, SponsorsError> {
    if raw.is_empty() || raw.len() > MAX_EXTERNAL_ID_BYTES {
        return Err(SponsorsError::InvalidInput(format!(
            "external_id must be 1..={MAX_EXTERNAL_ID_BYTES} bytes"
        )));
    }
    if !raw
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b':' | b'-'))
    {
        return Err(SponsorsError::InvalidInput(
            "external_id must contain only ASCII [A-Za-z0-9_.:-]".into(),
        ));
    }
    Ok(raw.to_owned())
}

fn validate_identifier(field: &str, raw: &str, max_bytes: usize) -> Result<String, SponsorsError> {
    if raw.is_empty() || raw.len() > max_bytes {
        return Err(SponsorsError::InvalidInput(format!(
            "{field} must be 1..={max_bytes} bytes"
        )));
    }
    if !raw.is_ascii()
        || raw
            .bytes()
            .any(|b| b.is_ascii_control() || b.is_ascii_whitespace())
    {
        return Err(SponsorsError::InvalidInput(format!(
            "{field} must be printable non-whitespace ASCII without leading/trailing whitespace"
        )));
    }
    Ok(raw.to_owned())
}

fn is_forbidden_text_char(c: char) -> bool {
    c.is_control()
        || matches!(
            c,
            '\u{200B}'..='\u{200F}'
                | '\u{202A}'..='\u{202E}'
                | '\u{2060}'..='\u{2069}'
                | '\u{FEFF}'
        )
}

fn validate_text(
    field: &str,
    raw: &str,
    min_chars: usize,
    max_chars: usize,
) -> Result<String, SponsorsError> {
    let trimmed = raw.trim();
    let count = trimmed.chars().count();
    if count < min_chars || count > max_chars {
        return Err(SponsorsError::InvalidInput(format!(
            "{field} must be {min_chars}..={max_chars} characters"
        )));
    }
    if trimmed.chars().any(is_forbidden_text_char) {
        return Err(SponsorsError::InvalidInput(format!(
            "{field} must not contain control, zero-width, or bidi characters"
        )));
    }
    Ok(trimmed.to_owned())
}

fn sanitize_optional_text(raw: &str, max_chars: usize) -> String {
    raw.trim()
        .chars()
        .filter(|&c| !is_forbidden_text_char(c))
        .take(max_chars)
        .collect()
}

fn validate_email(raw: &str) -> Result<String, SponsorsError> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.len() > MAX_EMAIL_BYTES
        || trimmed
            .bytes()
            .any(|b| b.is_ascii_control() || b.is_ascii_whitespace())
    {
        return Err(SponsorsError::InvalidInput(
            "owner_email must be a valid email address".into(),
        ));
    }
    let Some((local, domain)) = trimmed.split_once('@') else {
        return Err(SponsorsError::InvalidInput(
            "owner_email must contain '@'".into(),
        ));
    };
    if local.is_empty() || domain.is_empty() || domain.contains('@') || !domain.contains('.') {
        return Err(SponsorsError::InvalidInput(
            "owner_email must be a valid email address".into(),
        ));
    }
    Ok(trimmed.to_owned())
}
