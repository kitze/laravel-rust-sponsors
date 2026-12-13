#![forbid(unsafe_code)]
//! Sponsorship slot engine for Laravel for Rust.
//!
//! Provides an atomic FIFO spotlight queue with lifetime lock semantics, capacity-enforced
//! deterministic daily-shuffled weighted grid slots, strict order-bound idempotent Polar
//! activation, house sponsor fallbacks, referral parameter tagging, and optional cached remote
//! JSON feed ingestion.

pub mod config;
pub mod hub;
pub mod models;
pub mod service;

use laravel::config::{Config, Env};
use laravel::container::Registrar;
use laravel::foundation::ServiceProvider;

pub use crate::config::{
    SponsorsConfig, validate_house_logo_url, validate_house_url, validate_https_url,
    validate_logo_url,
};
pub use crate::hub::{
    CheckoutPrefill, DEFAULT_POLAR_SPONSOR_BF_MONTHLY_DISCOUNT_ID, DEFAULT_SPONSOR_CHECKOUT_URL,
    PendingSponsorChanges, PublicSponsorFeed, PublicSponsorItem, SPONSOR_BF_MONTHLY_CENTS,
    SPONSOR_BF_SALE_END_UNIX, SPONSOR_BF_SALE_START_UNIX, SPONSOR_MONTHLY_CENTS,
    SPONSOR_YEARLY_CENTS, SponsorEntitlement, SponsorEntitlementRejection, SponsorInterval,
    SponsorOrderInput, SponsorPlanInfo, SponsorPlans, SponsorProducts, check_sponsor_entitlement,
    configured_bf_monthly_discount_id, is_own_artwork_url, is_sponsor_ad_configured,
    is_sponsor_bf_sale_active, prefill_from_checkout, render_sponsor_readme,
    render_sponsor_readme_with_checkout, sanitize_ref, sponsor_interval_from_product,
    sponsor_order_pre_tax_amount, sponsor_order_pre_tax_amount_with_net,
    validate_public_sponsor_url, validate_sponsor_repo, validate_sponsor_site,
};
pub use crate::models::{Sponsor, SponsorDuration, SponsorPlacement, SponsorStatus};
pub use crate::service::{
    ActiveSponsors, CreateSponsorBooking, GridAvailability, HouseSponsor, PaidActivationOutcome,
    RemoteSponsor, SponsorService, SponsorView, SponsorsError, SpotlightAvailability,
    daily_weighted_score, with_ref_param,
};

laravel::db::migrations!(fn migrations = "database/migrations");

pub struct SponsorsServiceProvider;

impl ServiceProvider for SponsorsServiceProvider {
    fn config(&self, config: &mut Config, env: &Env) {
        config.discover(env!("CARGO_CRATE_NAME"), env);
    }

    fn register(&self, app: &mut Registrar) {
        app.migrations().add(migrations());

        app.singleton(async |app| {
            let config = app.config().section::<SponsorsConfig>().clone();
            SponsorService::new(config).map_err(|err| {
                tracing::error!(error = %err, "Invalid SponsorsConfig rejected");
                laravel::Error::from(err)
            })
        });
    }
}
