#![forbid(unsafe_code)]
//! Sponsorship slot engine for Laravel for Rust.
//!
//! Provides an atomic FIFO spotlight queue with lifetime lock semantics, capacity-enforced
//! deterministic daily-shuffled weighted grid slots, strict order-bound idempotent Polar
//! activation, house sponsor fallbacks, referral parameter tagging, and optional cached remote
//! JSON feed ingestion.

pub mod config;
pub mod models;
pub mod service;

use laravel::config::{Config, Env};
use laravel::container::Registrar;
use laravel::foundation::ServiceProvider;

pub use crate::config::{
    SponsorsConfig, validate_house_logo_url, validate_house_url, validate_https_url,
    validate_logo_url,
};
pub use crate::models::{Sponsor, SponsorDuration, SponsorPlacement, SponsorStatus};
pub use crate::service::{
    ActiveSponsors, CreateSponsorBooking, GridAvailability, HouseSponsor, RemoteSponsor,
    SponsorService, SponsorView, SponsorsError, SpotlightAvailability, daily_weighted_score,
    with_ref_param,
};

laravel::db::migrations!(fn migrations = "database/migrations");

pub struct SponsorsServiceProvider;

impl ServiceProvider for SponsorsServiceProvider {
    fn config(&self, config: &mut Config, env: &Env) {
        config.discover(env!("CARGO_CRATE_NAME"), env);
    }

    fn register(&self, app: &mut Registrar) {
        app.migrations()
            .add(migrations());

        app.singleton(async |app| {
            let config = app.config().section::<SponsorsConfig>().clone();
            SponsorService::new(config).map_err(|err| {
                tracing::error!(error = %err, "Invalid SponsorsConfig rejected");
                laravel::Error::from(err)
            })
        });
    }
}
