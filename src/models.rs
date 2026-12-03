use laravel::model::model;
use laravel::time::Timestamp;
use serde::{Deserialize, Serialize};

pub const MIN_CUSTOM_DURATION_DAYS: i32 = 1;
pub const MAX_CUSTOM_DURATION_DAYS: i32 = 3650;

/// Inventory slot type for a sponsorship booking.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SponsorPlacement {
    Spotlight,
    Grid,
}

impl SponsorPlacement {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Spotlight => "spotlight",
            Self::Grid => "grid",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "spotlight" => Some(Self::Spotlight),
            "grid" => Some(Self::Grid),
            _ => None,
        }
    }
}

/// Duration tier for a sponsorship booking. `Lifetime` carries `duration_days = None`.
///
/// Built-in tiers use fixed day counts (`Day = 1`, `Week = 7`, `Month = 30`, `Quarter = 90`,
/// `HalfYear = 182`, `Year = 365`), not calendar month/year intervals.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum SponsorDuration {
    Day,
    Week,
    Month,
    Quarter,
    HalfYear,
    Year,
    Lifetime,
    Custom(i32),
}

impl SponsorDuration {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Day => "day",
            Self::Week => "week",
            Self::Month => "month",
            Self::Quarter => "quarter",
            Self::HalfYear => "half_year",
            Self::Year => "year",
            Self::Lifetime => "lifetime",
            Self::Custom(_) => "custom",
        }
    }

    /// Returns the fixed number of days for this duration, or `None` for lifetime sponsorships.
    pub fn duration_days(self) -> Result<Option<i32>, String> {
        match self {
            Self::Day => Ok(Some(1)),
            Self::Week => Ok(Some(7)),
            Self::Month => Ok(Some(30)),
            Self::Quarter => Ok(Some(90)),
            Self::HalfYear => Ok(Some(182)),
            Self::Year => Ok(Some(365)),
            Self::Lifetime => Ok(None),
            Self::Custom(days) => {
                if !(MIN_CUSTOM_DURATION_DAYS..=MAX_CUSTOM_DURATION_DAYS).contains(&days) {
                    return Err(format!(
                        "custom duration_days must be between {MIN_CUSTOM_DURATION_DAYS} and {MAX_CUSTOM_DURATION_DAYS}"
                    ));
                }
                Ok(Some(days))
            }
        }
    }

    /// Parses a stored duration label plus optional day count, verifying consistency between
    /// built-in duration labels and stored `duration_days`.
    pub fn parse(raw: &str, duration_days: Option<i32>) -> Result<Self, String> {
        let parsed = match raw.trim().to_ascii_lowercase().as_str() {
            "day" => Self::Day,
            "week" => Self::Week,
            "month" => Self::Month,
            "quarter" => Self::Quarter,
            "half_year" => Self::HalfYear,
            "year" => Self::Year,
            "lifetime" => Self::Lifetime,
            "custom" => {
                let days = duration_days
                    .ok_or_else(|| "custom duration requires duration_days".to_owned())?;
                let dur = Self::Custom(days);
                let _ = dur.duration_days()?;
                return Ok(dur);
            }
            other => return Err(format!("unsupported sponsor duration '{other}'")),
        };

        let expected_days = parsed.duration_days()?;
        if parsed == Self::Lifetime {
            if duration_days.is_some() {
                return Err("lifetime duration must have duration_days = NULL".into());
            }
        } else if let Some(actual) = duration_days
            && Some(actual) != expected_days
        {
            return Err(format!(
                "duration '{}' expects {:?} days, found {actual}",
                parsed.as_str(),
                expected_days
            ));
        }

        Ok(parsed)
    }
}

/// Lifecycle state of a sponsorship booking.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum SponsorStatus {
    Pending,
    Active,
    Expired,
    Canceled,
    Rejected,
    RefundRequired,
}

impl SponsorStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Active => "active",
            Self::Expired => "expired",
            Self::Canceled => "canceled",
            Self::Rejected => "rejected",
            Self::RefundRequired => "refund_required",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "pending" => Some(Self::Pending),
            "active" => Some(Self::Active),
            "expired" => Some(Self::Expired),
            "canceled" => Some(Self::Canceled),
            "rejected" => Some(Self::Rejected),
            "refund_required" => Some(Self::RefundRequired),
            _ => None,
        }
    }
}

/// Database record for a sponsorship booking stored in `sponsors`.
///
/// Note: contains internal owner and billing columns (`owner_email`, `polar_checkout_id`,
/// `polar_order_id`, amounts). Expose [`crate::SponsorView`] at public response boundaries.
#[model(table = "sponsors")]
pub struct Sponsor {
    pub id: i64,
    pub external_id: String,
    pub placement: String,
    pub duration: String,
    pub duration_days: Option<i32>,
    pub status: String,
    pub name: String,
    pub tagline: String,
    pub url: String,
    pub logo_url: Option<String>,
    pub badge: Option<String>,
    pub owner_email: Option<String>,
    pub owner_user_id: Option<String>,
    pub polar_checkout_id: Option<String>,
    pub polar_order_id: Option<String>,
    pub expected_amount_cents: Option<i64>,
    pub paid_amount_cents: Option<i64>,
    #[default]
    pub weight: i32,
    pub starts_at: Option<i64>,
    pub ends_at: Option<i64>,
    pub created_at: Timestamp,
    pub updated_at: Timestamp,
}

impl Sponsor {
    pub fn parsed_placement(&self) -> Option<SponsorPlacement> {
        SponsorPlacement::parse(&self.placement)
    }

    pub fn parsed_status(&self) -> Option<SponsorStatus> {
        SponsorStatus::parse(&self.status)
    }

    pub fn parsed_duration(&self) -> Result<SponsorDuration, String> {
        SponsorDuration::parse(&self.duration, self.duration_days)
    }

    /// Returns `true` strictly when this booking's duration tier is `lifetime`.
    pub fn is_lifetime(&self) -> bool {
        self.duration == SponsorDuration::Lifetime.as_str()
    }
}
