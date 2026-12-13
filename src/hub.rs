//! Master sponsor hub helpers for `kitze.io` and compatible sponsor catalog servers.
//!
//! Provides the public JSON feed contract (`GET /api/sponsors?site=...`), site/repo/ref
//! validation and sanitization, GitHub README sponsor table rendering, Polar order entitlement
//! verification, and self-serve ad edit moderation (`PendingSponsorChanges`).

use std::net::IpAddr;

use serde::{Deserialize, Serialize};
use url::{Host, Url};

use crate::config::{MAX_URL_BYTES, validate_https_url};
use crate::service::SponsorsError;

/// Monthly sponsorship list price in USD cents ($149/month).
pub const SPONSOR_MONTHLY_CENTS: i64 = 14_900;
/// Yearly sponsorship list price in USD cents ($999/year).
pub const SPONSOR_YEARLY_CENTS: i64 = 99_900;
/// Black Friday first-month promotional price in USD cents ($99/month).
pub const SPONSOR_BF_MONTHLY_CENTS: i64 = 9_900;
/// Black Friday sale window start (`2026-11-24T00:00:00Z`).
pub const SPONSOR_BF_SALE_START_UNIX: i64 = 1_795_478_400;
/// Black Friday sale window end (`2026-12-02T08:00:00Z`).
pub const SPONSOR_BF_SALE_END_UNIX: i64 = 1_796_198_400;
/// Production Polar discount ID (`SPONSORBF99`, $50 off the monthly product).
pub const DEFAULT_POLAR_SPONSOR_BF_MONTHLY_DISCOUNT_ID: &str =
    "e9f51e87-3f2e-4440-8154-a4d2df60679c";
/// Default checkout landing page linked from public feeds and README blocks.
pub const DEFAULT_SPONSOR_CHECKOUT_URL: &str = "https://www.kitze.io/sponsors";

pub const MAX_SPONSOR_SITE_LEN: usize = 100;
pub const MAX_SANITIZED_REF_LEN: usize = 64;
pub const MIN_SPONSOR_NAME_CHARS: usize = 2;
pub const MAX_SPONSOR_NAME_CHARS: usize = 60;
pub const MIN_SPONSOR_DESCRIPTION_CHARS: usize = 5;
pub const MAX_SPONSOR_DESCRIPTION_CHARS: usize = 160;

const FREEMAIL_PREFIXES: &[&str] = &[
    "gmail.",
    "googlemail.",
    "yahoo.",
    "ymail.",
    "hotmail.",
    "outlook.",
    "live.",
    "msn.",
    "icloud.",
    "me.",
    "mac.",
    "aol.",
    "proton.",
    "protonmail.",
    "pm.",
    "gmx.",
    "mail.",
    "yandex.",
    "zoho.",
    "hey.",
    "fastmail.",
    "tutanota.",
    "qq.",
    "163.",
];

/// Billing interval for a kitze.io sponsor subscription plan.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SponsorInterval {
    Monthly,
    Yearly,
}

impl SponsorInterval {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Monthly => "monthly",
            Self::Yearly => "yearly",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "monthly" => Some(Self::Monthly),
            "yearly" => Some(Self::Yearly),
            _ => None,
        }
    }

    /// Standard pre-tax list price in USD cents for this interval.
    pub fn amount_cents(self) -> i64 {
        match self {
            Self::Monthly => SPONSOR_MONTHLY_CENTS,
            Self::Yearly => SPONSOR_YEARLY_CENTS,
        }
    }

    /// Display label matching `SPONSOR_PLANS` (`"$149/month"`, `"$999/year"`).
    pub fn label(self) -> &'static str {
        match self {
            Self::Monthly => "$149/month",
            Self::Yearly => "$999/year",
        }
    }

    /// X shout-outs ship with the annual plan only.
    pub fn includes_x_shoutout(self) -> bool {
        matches!(self, Self::Yearly)
    }
}

/// Public pricing entry serialized inside [`SponsorPlans`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SponsorPlanInfo {
    pub amount_cents: i64,
    pub interval: String,
    pub label: String,
}

/// Public plan catalogue serialized under `plans` in [`PublicSponsorFeed`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SponsorPlans {
    pub monthly: SponsorPlanInfo,
    pub yearly: SponsorPlanInfo,
}

impl Default for SponsorPlans {
    fn default() -> Self {
        Self {
            monthly: SponsorPlanInfo {
                amount_cents: SPONSOR_MONTHLY_CENTS,
                interval: "month".to_owned(),
                label: SponsorInterval::Monthly.label().to_owned(),
            },
            yearly: SponsorPlanInfo {
                amount_cents: SPONSOR_YEARLY_CENTS,
                interval: "year".to_owned(),
                label: SponsorInterval::Yearly.label().to_owned(),
            },
        }
    }
}

fn default_sponsored_true() -> bool {
    true
}

/// Public sponsor item matching `GET /api/sponsors` (`camelCase`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PublicSponsorItem {
    pub id: String,
    pub name: String,
    pub description: String,
    pub url: String,
    pub image_url: Option<String>,
    #[serde(default = "default_sponsored_true")]
    pub sponsored: bool,
}

impl PublicSponsorItem {
    /// Constructs a [`PublicSponsorItem`] with `sponsored: true`.
    pub fn new(
        id: impl Into<String>,
        name: impl Into<String>,
        description: impl Into<String>,
        url: impl Into<String>,
        image_url: Option<String>,
    ) -> Self {
        Self {
            id: id.into(),
            name: name.into(),
            description: description.into(),
            url: url.into(),
            image_url,
            sponsored: true,
        }
    }
}

/// Public sponsor catalogue payload matching `GET /api/sponsors?site=...` (`camelCase`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PublicSponsorFeed {
    pub checkout: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub site: Option<String>,
    #[serde(default)]
    pub plans: SponsorPlans,
    pub sponsors: Vec<PublicSponsorItem>,
}

impl PublicSponsorFeed {
    /// Creates a [`PublicSponsorFeed`] populated with default [`SponsorPlans`].
    pub fn new(
        checkout: impl Into<String>,
        sponsors: Vec<PublicSponsorItem>,
        site: Option<String>,
    ) -> Self {
        Self {
            checkout: checkout.into(),
            site,
            plans: SponsorPlans::default(),
            sponsors,
        }
    }
}

/// Validates and normalizes a `?site=` query parameter matching `sponsorSite` in `sponsors.ts`.
///
/// Trims whitespace, lowercases ASCII, strips a single leading `www.`, enforces length `1..=100`,
/// and checks that every dot-separated label matches `[a-z0-9](?:[a-z0-9-]*[a-z0-9])?`.
pub fn validate_sponsor_site(raw: &str) -> Result<String, SponsorsError> {
    let lower = raw.trim().to_ascii_lowercase();
    let normalized = lower.strip_prefix("www.").unwrap_or(&lower);
    if normalized.is_empty() || normalized.len() > MAX_SPONSOR_SITE_LEN {
        return Err(SponsorsError::InvalidInput(format!(
            "site must be 1..={MAX_SPONSOR_SITE_LEN} characters"
        )));
    }

    for label in normalized.split('.') {
        let bytes = label.as_bytes();
        if bytes.is_empty() {
            return Err(SponsorsError::InvalidInput("invalid site name".into()));
        }
        let first = bytes[0];
        let last = bytes[bytes.len() - 1];
        if !(first.is_ascii_lowercase() || first.is_ascii_digit())
            || !(last.is_ascii_lowercase() || last.is_ascii_digit())
            || !bytes
                .iter()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-')
        {
            return Err(SponsorsError::InvalidInput("invalid site name".into()));
        }
    }

    Ok(normalized.to_owned())
}

/// Validates a `?repo=` query parameter matching `sponsorRepo` (`^[A-Za-z0-9-]+/[A-Za-z0-9._-]+$`).
pub fn validate_sponsor_repo(raw: &str) -> Result<String, SponsorsError> {
    let Some((owner, repo)) = raw.split_once('/') else {
        return Err(SponsorsError::InvalidInput(
            "repo must be in 'owner/name' format".into(),
        ));
    };
    if owner.is_empty() || repo.is_empty() || repo.contains('/') {
        return Err(SponsorsError::InvalidInput(
            "repo must be in 'owner/name' format".into(),
        ));
    }
    if !owner
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'-')
    {
        return Err(SponsorsError::InvalidInput(
            "repo owner contains invalid characters".into(),
        ));
    }
    if repo == "." || repo == ".." || repo.starts_with('.') {
        return Err(SponsorsError::InvalidInput(
            "repo name must not be '.' or '..' or start with '.'".into(),
        ));
    }
    if !repo
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    {
        return Err(SponsorsError::InvalidInput(
            "repo name contains invalid characters".into(),
        ));
    }
    Ok(raw.to_owned())
}

/// Sanitizes an attribution `?ref=` token matching `sanitizeRef` in `sponsor-checkout.ts`.
///
/// Trims whitespace, strips any character outside `[A-Za-z0-9._-]`, truncates to 64
/// characters, and returns `None` if nothing remains.
pub fn sanitize_ref(value: Option<&str>) -> Option<String> {
    let raw = value?.trim();
    let cleaned: String = raw
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
        .take(MAX_SANITIZED_REF_LEN)
        .collect();
    if cleaned.is_empty() {
        None
    } else {
        Some(cleaned)
    }
}

/// Validates a public HTTPS sponsor URL matching `sponsorUrl` in `sponsors.ts`:
/// `https://`, `<= 2048` bytes, no embedded credentials, no control characters, and a public
/// multi-label DNS hostname (rejecting IPv4/IPv6 literals, bare hosts, and `.internal` /
/// `.local` / `.localhost` domains).
pub fn validate_public_sponsor_url(raw: &str) -> Result<String, SponsorsError> {
    let parsed = validate_https_url(raw).map_err(SponsorsError::InvalidInput)?;
    match parsed.host() {
        Some(Host::Domain(domain)) => {
            let normalized = domain.trim_end_matches('.').to_ascii_lowercase();
            if normalized.is_empty()
                || !normalized.contains('.')
                || normalized.starts_with('.')
                || normalized.contains("..")
                || normalized == "localhost"
                || normalized.ends_with(".localhost")
                || normalized.ends_with(".local")
                || normalized.ends_with(".internal")
                || normalized.parse::<IpAddr>().is_ok()
            {
                return Err(SponsorsError::InvalidInput(
                    "Use a public HTTPS website URL without credentials.".into(),
                ));
            }
        }
        Some(Host::Ipv4(_) | Host::Ipv6(_)) | None => {
            return Err(SponsorsError::InvalidInput(
                "Use a public HTTPS website URL without credentials.".into(),
            ));
        }
    }
    Ok(raw.trim().to_owned())
}

/// Returns `true` when `value` is a content-addressed sponsor artwork URL under
/// `artwork_public_url` (`<base>/sponsors/<24 hex>/<64 hex>.(webp|gif)`).
pub fn is_own_artwork_url(value: &str, artwork_public_url: Option<&str>) -> bool {
    let Some(base) = artwork_public_url
        .map(str::trim)
        .filter(|base| !base.is_empty())
    else {
        return false;
    };
    let prefix = format!("{}/", base.trim_end_matches('/'));
    let Some(key) = value.strip_prefix(&prefix) else {
        return false;
    };
    is_valid_artwork_key(key)
}

fn is_valid_artwork_key(key: &str) -> bool {
    let Some(rest) = key.strip_prefix("sponsors/") else {
        return false;
    };
    let Some((owner_hex, filename)) = rest.split_once('/') else {
        return false;
    };
    if owner_hex.len() != 24 || !owner_hex.bytes().all(is_lower_hex) {
        return false;
    }
    let Some((file_hex, ext)) = filename.split_once('.') else {
        return false;
    };
    if !matches!(ext, "webp" | "gif") {
        return false;
    }
    file_hex.len() == 64 && file_hex.bytes().all(is_lower_hex)
}

fn is_lower_hex(b: u8) -> bool {
    matches!(b, b'0'..=b'9' | b'a'..=b'f')
}

/// Returns `true` once the buyer has filled in both the brand name and URL.
pub fn is_sponsor_ad_configured(name: &str, url: &str) -> bool {
    !name.trim().is_empty() && !url.trim().is_empty()
}

/// Returns `true` when `now_unix_secs` falls inside the Black Friday sale window.
pub fn is_sponsor_bf_sale_active(now_unix_secs: i64) -> bool {
    (SPONSOR_BF_SALE_START_UNIX..SPONSOR_BF_SALE_END_UNIX).contains(&now_unix_secs)
}

/// Resolves the active Polar Black Friday monthly discount ID matching
/// `configuredBfMonthlyDiscountId` in `packages/trpc/src/sponsors.ts`.
///
/// An explicit value wins (`"off"` or `"none"`, case-insensitive, disables it); otherwise
/// `"production"` defaults to [`DEFAULT_POLAR_SPONSOR_BF_MONTHLY_DISCOUNT_ID`] while `"sandbox"`
/// has no default.
pub fn configured_bf_monthly_discount_id(
    polar_env: &str,
    explicit: Option<&str>,
) -> Option<String> {
    if let Some(value) = explicit.map(str::trim).filter(|s| !s.is_empty()) {
        if value.eq_ignore_ascii_case("off") || value.eq_ignore_ascii_case("none") {
            return None;
        }
        return Some(value.to_owned());
    }
    if polar_env.trim().eq_ignore_ascii_case("production") {
        Some(DEFAULT_POLAR_SPONSOR_BF_MONTHLY_DISCOUNT_ID.to_owned())
    } else {
        None
    }
}

/// Renders the GitHub README sponsor Markdown/HTML table matching `renderSponsorReadme` in
/// `packages/shared/src/sponsors.ts` byte-for-byte.
pub fn render_sponsor_readme(sponsors: &[PublicSponsorItem], repo: Option<&str>) -> String {
    render_sponsor_readme_with_checkout(sponsors, repo, DEFAULT_SPONSOR_CHECKOUT_URL)
}

/// Like [`render_sponsor_readme`], allowing a custom checkout URL for the trailing CTA cell.
pub fn render_sponsor_readme_with_checkout(
    sponsors: &[PublicSponsorItem],
    repo: Option<&str>,
    checkout_url: &str,
) -> String {
    let repo_ref = repo.filter(|r| !r.is_empty());
    let mut cells: Vec<String> = Vec::with_capacity(sponsors.len() + 1);

    for sponsor in sponsors {
        if validate_https_url(&sponsor.url).is_err() {
            continue;
        }
        let href = escape_html(&append_sponsor_ref(sponsor.url.trim(), repo_ref));
        let image = match sponsor
            .image_url
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty() && validate_https_url(s).is_ok())
        {
            Some(img) => format!(
                "      <a href=\"{href}\"><img src=\"{}\" width=\"40\" alt=\"{} logo\"></a><br>\n",
                escape_html(img),
                escape_html(&sponsor.name),
            ),
            None => String::new(),
        };
        cells.push(format!(
            "{image}      <strong><a href=\"{href}\">{}</a></strong><br>\n      {}",
            escape_html(&sponsor.name),
            escape_html(&sponsor.description),
        ));
    }

    let safe_checkout = if validate_https_url(checkout_url).is_ok() {
        checkout_url.trim()
    } else {
        DEFAULT_SPONSOR_CHECKOUT_URL
    };
    let checkout = escape_html(&append_sponsor_ref(safe_checkout, repo_ref));
    cells.push(format!(
        "      <strong><a href=\"{checkout}\">Your product here</a></strong><br>\n      Reach developers in every kitze repo."
    ));

    let mut lines: Vec<String> = vec!["<h3>Sponsors</h3>".to_owned(), "<table>".to_owned()];
    for row in cells.chunks(3) {
        lines.push("  <tr>".to_owned());
        for (index, cell) in row.iter().enumerate() {
            let remaining = if row.len() < 3 && index == row.len() - 1 {
                4 - row.len()
            } else {
                1
            };
            let width = match remaining {
                3 => "100%",
                2 => "67%",
                _ => "33%",
            };
            let colspan = if remaining > 1 {
                format!(" colspan=\"{remaining}\"")
            } else {
                String::new()
            };
            lines.push(format!(
                "    <td width=\"{width}\"{colspan} valign=\"top\">"
            ));
            lines.push(cell.clone());
            lines.push("    </td>".to_owned());
        }
        lines.push("  </tr>".to_owned());
    }
    lines.push("</table>".to_owned());

    let mut out = lines.join("\n");
    out.push('\n');
    out
}

fn escape_html(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(ch),
        }
    }
    out
}

fn append_sponsor_ref(raw_url: &str, repo: Option<&str>) -> String {
    let Some(repo) = repo.filter(|r| !r.is_empty()) else {
        return raw_url.to_owned();
    };
    let Ok(mut parsed) = Url::parse(raw_url) else {
        return raw_url.to_owned();
    };
    parsed.query_pairs_mut().append_pair("ref", repo);
    parsed.to_string()
}

/// Configured Polar product IDs (and optional Black Friday discount ID) used to verify paid
/// sponsor order entitlement.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SponsorProducts {
    pub monthly: Option<String>,
    pub yearly: Option<String>,
    pub bf_monthly_discount_id: Option<String>,
}

impl SponsorProducts {
    pub fn new(monthly: impl Into<String>, yearly: impl Into<String>) -> Self {
        Self {
            monthly: Some(monthly.into()),
            yearly: Some(yearly.into()),
            bf_monthly_discount_id: None,
        }
    }

    pub fn with_bf_monthly_discount_id(mut self, discount_id: impl Into<String>) -> Self {
        self.bf_monthly_discount_id = Some(discount_id.into());
        self
    }
}

/// Subset of Polar order fields evaluated by [`check_sponsor_entitlement`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SponsorOrderInput {
    pub product_id: Option<String>,
    pub currency: Option<String>,
    pub discount_id: Option<String>,
    pub net_amount: Option<i64>,
    pub tax_amount: Option<i64>,
    pub total_amount: Option<i64>,
}

impl SponsorOrderInput {
    /// Computes the order's pre-tax amount: `net_amount` when present, otherwise
    /// `total_amount - tax_amount`, otherwise `total_amount`.
    pub fn pre_tax_amount(&self) -> Option<i64> {
        sponsor_order_pre_tax_amount_with_net(self.net_amount, self.total_amount, self.tax_amount)
    }
}

/// Rejection reason returned when a Polar order does not entitle a sponsorship.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SponsorEntitlementRejection {
    UnknownProduct,
    AmountMismatch,
    CurrencyMismatch,
}

impl SponsorEntitlementRejection {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::UnknownProduct => "unknown-product",
            Self::AmountMismatch => "amount-mismatch",
            Self::CurrencyMismatch => "currency-mismatch",
        }
    }
}

/// Result of verifying whether a paid Polar order entitles a kitze.io sponsor row.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SponsorEntitlement {
    Entitled(SponsorInterval),
    Rejected(SponsorEntitlementRejection),
}

impl SponsorEntitlement {
    pub fn is_entitled(self) -> bool {
        matches!(self, Self::Entitled(_))
    }

    pub fn interval(self) -> Option<SponsorInterval> {
        match self {
            Self::Entitled(interval) => Some(interval),
            Self::Rejected(_) => None,
        }
    }

    pub fn rejection_reason(self) -> Option<SponsorEntitlementRejection> {
        match self {
            Self::Entitled(_) => None,
            Self::Rejected(reason) => Some(reason),
        }
    }
}

/// Computes the pre-tax amount from `total_amount` and optional `tax_amount`.
///
/// Prices are listed "plus tax", so an EU/VAT order with `total_amount = 18_029` and
/// `tax_amount = 3_129` resolves to `Some(14_900)`.
pub fn sponsor_order_pre_tax_amount(
    total_amount: Option<i64>,
    tax_amount: Option<i64>,
) -> Option<i64> {
    let total = total_amount?;
    Some(match tax_amount {
        Some(tax) => total.saturating_sub(tax),
        None => total,
    })
}

/// Computes the pre-tax amount preferring Polar's `net_amount` (subtotal minus discount), then
/// falling back to [`sponsor_order_pre_tax_amount`].
pub fn sponsor_order_pre_tax_amount_with_net(
    net_amount: Option<i64>,
    total_amount: Option<i64>,
    tax_amount: Option<i64>,
) -> Option<i64> {
    if let Some(net) = net_amount {
        return Some(net);
    }
    sponsor_order_pre_tax_amount(total_amount, tax_amount)
}

/// Maps a Polar `product_id` to a [`SponsorInterval`], ignoring empty strings and unknown IDs.
pub fn sponsor_interval_from_product(
    product_id: Option<&str>,
    products: &SponsorProducts,
) -> Option<SponsorInterval> {
    let product_id = product_id.filter(|id| !id.is_empty())?;
    if products
        .yearly
        .as_deref()
        .filter(|id| !id.is_empty())
        .is_some_and(|yearly| yearly == product_id)
    {
        return Some(SponsorInterval::Yearly);
    }
    if products
        .monthly
        .as_deref()
        .filter(|id| !id.is_empty())
        .is_some_and(|monthly| monthly == product_id)
    {
        return Some(SponsorInterval::Monthly);
    }
    None
}

/// Checks whether a paid Polar order entitles a sponsor row:
/// 1. `product_id` must match a configured sponsor product (`yearly` or `monthly`).
/// 2. Pre-tax amount must equal the plan's exact list price, OR equal [`SPONSOR_BF_MONTHLY_CENTS`]
///    for a `Monthly` order carrying the exact configured `bf_monthly_discount_id`.
/// 3. `currency` (trimmed, case-insensitive) must be `"usd"`.
pub fn check_sponsor_entitlement(
    order: &SponsorOrderInput,
    products: &SponsorProducts,
) -> SponsorEntitlement {
    let Some(interval) = sponsor_interval_from_product(order.product_id.as_deref(), products)
    else {
        return SponsorEntitlement::Rejected(SponsorEntitlementRejection::UnknownProduct);
    };

    let amount_ok = match order.pre_tax_amount() {
        Some(amount) if amount == interval.amount_cents() => true,
        Some(amount)
            if interval == SponsorInterval::Monthly && amount == SPONSOR_BF_MONTHLY_CENTS =>
        {
            products
                .bf_monthly_discount_id
                .as_deref()
                .filter(|id| !id.is_empty())
                .is_some_and(|expected| order.discount_id.as_deref() == Some(expected))
        }
        _ => false,
    };
    if !amount_ok {
        return SponsorEntitlement::Rejected(SponsorEntitlementRejection::AmountMismatch);
    }

    let currency_ok = order
        .currency
        .as_deref()
        .map(str::trim)
        .is_some_and(|c| c.eq_ignore_ascii_case("usd"));
    if !currency_ok {
        return SponsorEntitlement::Rejected(SponsorEntitlementRejection::CurrencyMismatch);
    }

    SponsorEntitlement::Entitled(interval)
}

/// Queued self-serve ad edit stored in `pending_changes` (JSON) while awaiting admin moderation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PendingSponsorChanges {
    pub name: String,
    pub description: String,
    pub url: String,
    pub image_url: Option<String>,
}

impl PendingSponsorChanges {
    pub fn new(
        name: impl Into<String>,
        description: impl Into<String>,
        url: impl Into<String>,
        image_url: Option<String>,
    ) -> Self {
        Self {
            name: name.into(),
            description: description.into(),
            url: url.into(),
            image_url,
        }
    }

    /// Validates and trims all fields matching `adFieldsSchema` in `packages/trpc/src/sponsors.ts`.
    ///
    /// - `name`: trimmed `2..=60` chars, no control characters
    /// - `description`: trimmed `5..=160` chars, no control characters
    /// - `url`: valid public `https://` URL with dot in hostname and no credentials
    /// - `image_url`: `None`, or a valid public `https://` URL, or a content-addressed artwork URL
    ///   under `artwork_public_url`
    pub fn validate(&self, artwork_public_url: Option<&str>) -> Result<Self, SponsorsError> {
        let name = validate_ad_text(
            "name",
            &self.name,
            MIN_SPONSOR_NAME_CHARS,
            MAX_SPONSOR_NAME_CHARS,
        )?;
        let description = validate_ad_text(
            "description",
            &self.description,
            MIN_SPONSOR_DESCRIPTION_CHARS,
            MAX_SPONSOR_DESCRIPTION_CHARS,
        )?;
        let url = validate_public_sponsor_url(&self.url)?;

        let image_url = match self.image_url.as_deref() {
            None => None,
            Some(raw) => Some(validate_ad_image_url(raw, artwork_public_url)?),
        };

        Ok(Self {
            name,
            description,
            url,
            image_url,
        })
    }

    /// Validates and serializes this change set as compact JSON for storage in `pending_changes`.
    pub fn to_json(&self, artwork_public_url: Option<&str>) -> Result<String, SponsorsError> {
        let validated = self.validate(artwork_public_url)?;
        serde_json::to_string(&validated).map_err(|err| {
            SponsorsError::InvalidInput(format!(
                "failed to serialize pending sponsor changes: {err}"
            ))
        })
    }

    /// Deserializes and validates a `pending_changes` JSON string.
    pub fn from_json(raw: &str, artwork_public_url: Option<&str>) -> Result<Self, SponsorsError> {
        let parsed: Self = serde_json::from_str(raw).map_err(|err| {
            SponsorsError::InvalidInput(format!("invalid pending sponsor changes JSON: {err}"))
        })?;
        parsed.validate(artwork_public_url)
    }

    /// Fault-tolerant parser matching `parsePendingChanges` in `packages/trpc/src/sponsors.ts`:
    /// returns `None` if input is absent, malformed JSON, or fails validation.
    pub fn parse_optional_json(
        raw: Option<&str>,
        artwork_public_url: Option<&str>,
    ) -> Option<Self> {
        let raw = raw.filter(|s| !s.trim().is_empty())?;
        Self::from_json(raw, artwork_public_url).ok()
    }
}

fn validate_ad_text(
    field: &str,
    raw: &str,
    min_chars: usize,
    max_chars: usize,
) -> Result<String, SponsorsError> {
    let trimmed = raw.trim();
    if trimmed.chars().any(char::is_control) {
        return Err(SponsorsError::InvalidInput(format!(
            "{field} must not contain control characters"
        )));
    }
    let count = trimmed.chars().count();
    if count < min_chars || count > max_chars {
        return Err(SponsorsError::InvalidInput(format!(
            "{field} must be {min_chars}..={max_chars} characters"
        )));
    }
    Ok(trimmed.to_owned())
}

fn validate_ad_image_url(
    raw: &str,
    artwork_public_url: Option<&str>,
) -> Result<String, SponsorsError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > MAX_URL_BYTES {
        return Err(SponsorsError::InvalidInput(
            "Use a public HTTPS image URL or upload an image.".into(),
        ));
    }
    if trimmed.bytes().any(|b| b.is_ascii_control()) {
        return Err(SponsorsError::InvalidInput(
            "Use a public HTTPS image URL or upload an image.".into(),
        ));
    }
    if validate_public_sponsor_url(trimmed).is_ok()
        || is_own_artwork_url(trimmed, artwork_public_url)
    {
        return Ok(trimmed.to_owned());
    }
    Err(SponsorsError::InvalidInput(
        "Use a public HTTPS image URL or upload an image.".into(),
    ))
}

/// Prefilled brand name and URL derived from Polar checkout details.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CheckoutPrefill {
    pub name: String,
    pub url: String,
}

/// Prefills brand name and website from Polar checkout fields matching `prefillFromCheckout` in
/// `packages/shared/src/sponsors.ts` (never prefills freemail domains).
pub fn prefill_from_checkout(
    billing_name: Option<&str>,
    customer_name: Option<&str>,
    email: Option<&str>,
) -> CheckoutPrefill {
    let raw_name = billing_name
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| customer_name.map(str::trim).filter(|s| !s.is_empty()))
        .unwrap_or("");
    let name: String = raw_name.chars().take(MAX_SPONSOR_NAME_CHARS).collect();

    let domain = email
        .and_then(|e| e.split_once('@').map(|(_, d)| d))
        .map(|d| d.trim().to_ascii_lowercase())
        .unwrap_or_default();

    let is_freemail = FREEMAIL_PREFIXES
        .iter()
        .any(|prefix| domain.starts_with(prefix));

    let url = if !domain.is_empty() && domain.contains('.') && !is_freemail {
        format!("https://{domain}")
    } else {
        String::new()
    };

    CheckoutPrefill { name, url }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn public_sponsor_feed_serializes_exact_camel_case_shape() {
        let item = PublicSponsorItem::new(
            "gifs-matte",
            "Matte",
            "Useful product for builders",
            "https://matte.app",
            None,
        );
        let feed_without_site =
            PublicSponsorFeed::new(DEFAULT_SPONSOR_CHECKOUT_URL, vec![item.clone()], None);
        let json_no_site: serde_json::Value = serde_json::to_value(&feed_without_site).unwrap();
        assert_eq!(json_no_site["checkout"], "https://www.kitze.io/sponsors");
        assert!(json_no_site.get("site").is_none());
        assert_eq!(json_no_site["plans"]["monthly"]["amountCents"], 14_900);
        assert_eq!(json_no_site["plans"]["monthly"]["interval"], "month");
        assert_eq!(json_no_site["plans"]["monthly"]["label"], "$149/month");
        assert_eq!(json_no_site["plans"]["yearly"]["amountCents"], 99_900);
        assert_eq!(json_no_site["plans"]["yearly"]["interval"], "year");
        assert_eq!(json_no_site["plans"]["yearly"]["label"], "$999/year");
        assert_eq!(
            json_no_site["sponsors"][0],
            serde_json::json!({
                "id": "gifs-matte",
                "name": "Matte",
                "description": "Useful product for builders",
                "url": "https://matte.app",
                "imageUrl": null,
                "sponsored": true
            })
        );

        let feed_with_site = PublicSponsorFeed::new(
            DEFAULT_SPONSOR_CHECKOUT_URL,
            vec![item],
            Some("gifs.so".to_owned()),
        );
        let json_site: serde_json::Value = serde_json::to_value(&feed_with_site).unwrap();
        assert_eq!(json_site["site"], "gifs.so");

        // Round-trip deserialization succeeds.
        let roundtrip: PublicSponsorFeed = serde_json::from_value(json_site).unwrap();
        assert_eq!(roundtrip, feed_with_site);
    }

    #[test]
    fn validates_sponsor_site_and_repo_matching_ts_schemas() {
        assert_eq!(validate_sponsor_site("WWW.Gifs.SO").unwrap(), "gifs.so");
        assert_eq!(validate_sponsor_site("  github  ").unwrap(), "github");
        assert_eq!(
            validate_sponsor_site("sub.domain-1.example.com").unwrap(),
            "sub.domain-1.example.com"
        );
        assert_eq!(validate_sponsor_site("www.www").unwrap(), "www");
        assert_eq!(validate_sponsor_site("a").unwrap(), "a");

        assert!(validate_sponsor_site("").is_err());
        assert!(validate_sponsor_site("www.").is_err());
        assert!(validate_sponsor_site("bad/path").is_err());
        assert!(validate_sponsor_site("-leading.com").is_err());
        assert!(validate_sponsor_site("trailing-.com").is_err());
        assert!(validate_sponsor_site("double..dot").is_err());
        assert!(validate_sponsor_site(".leadingdot.com").is_err());
        assert!(validate_sponsor_site(&"a".repeat(101)).is_err());
        assert!(validate_sponsor_site(&"a".repeat(100)).is_ok());

        assert_eq!(
            validate_sponsor_repo("kitze/react-hanger").unwrap(),
            "kitze/react-hanger"
        );
        assert_eq!(
            validate_sponsor_repo("my-org/repo_1.2-beta").unwrap(),
            "my-org/repo_1.2-beta"
        );
        assert!(validate_sponsor_repo("kitze/react/hanger").is_err());
        assert!(validate_sponsor_repo("kitze").is_err());
        assert!(validate_sponsor_repo("/repo").is_err());
        assert!(validate_sponsor_repo("owner/").is_err());
        assert!(validate_sponsor_repo("kitze.io/repo").is_err());
        assert!(validate_sponsor_repo(" kitze/repo ").is_err());
        assert!(validate_sponsor_repo("kitze/.").is_err());
        assert!(validate_sponsor_repo("kitze/..").is_err());
        assert!(validate_sponsor_repo("kitze/.hidden").is_err());
        assert!(validate_sponsor_repo("kitze/.github").is_err());
    }

    #[test]
    fn sanitizes_ref_matching_sponsor_checkout_ts() {
        assert_eq!(
            sanitize_ref(Some("pwn.watch<script>")).as_deref(),
            Some("pwn.watchscript")
        );
        assert_eq!(
            sanitize_ref(Some("kitze/react-hanger")).as_deref(),
            Some("kitzereact-hanger")
        );
        assert_eq!(
            sanitize_ref(Some("user@host:80/a_b-c.d")).as_deref(),
            Some("userhost80a_b-c.d")
        );
        assert_eq!(sanitize_ref(Some("/:@")), None);
        assert_eq!(sanitize_ref(Some(&"x".repeat(500))).unwrap().len(), 64);
        assert_eq!(sanitize_ref(Some("   ")), None);
        assert_eq!(sanitize_ref(Some("<>!#$%^&*()")), None);
        assert_eq!(sanitize_ref(None), None);
    }

    #[test]
    fn public_sponsor_url_rejects_ip_literals_and_private_tlds() {
        assert_eq!(
            validate_public_sponsor_url("https://acme.dev/offer").unwrap(),
            "https://acme.dev/offer"
        );
        for blocked in [
            "https://127.0.0.1/",
            "https://10.0.0.1/admin",
            "https://172.16.0.1/",
            "https://192.168.1.10/",
            "https://169.254.169.254/latest/meta-data/",
            "https://8.8.8.8/",
            "https://[::1]/",
            "https://[fe80::1]/",
            "https://[fc00::1]/",
            "https://[2606:4700::1]/",
            "https://metadata.google.internal/",
            "https://printer.local/",
            "https://app.LOCAL./",
            "https://sub.localhost/",
            "https://localhost/",
        ] {
            assert!(
                validate_public_sponsor_url(blocked).is_err(),
                "URL {blocked} must be rejected"
            );
        }
    }

    #[test]
    fn renders_sponsor_readme_matching_sponsors_ts_byte_for_byte() {
        let sponsor = PublicSponsorItem::new(
            "postiz",
            "Postiz",
            "Description text.",
            "https://postiz.com/",
            Some("https://postiz.com/logo.png".to_owned()),
        );

        let expected = concat!(
            "<h3>Sponsors</h3>\n",
            "<table>\n",
            "  <tr>\n",
            "    <td width=\"33%\" valign=\"top\">\n",
            "      <a href=\"https://postiz.com/?ref=kitze%2Freact-hanger\"><img src=\"https://postiz.com/logo.png\" width=\"40\" alt=\"Postiz logo\"></a><br>\n",
            "      <strong><a href=\"https://postiz.com/?ref=kitze%2Freact-hanger\">Postiz</a></strong><br>\n",
            "      Description text.\n",
            "    </td>\n",
            "    <td width=\"67%\" colspan=\"2\" valign=\"top\">\n",
            "      <strong><a href=\"https://www.kitze.io/sponsors?ref=kitze%2Freact-hanger\">Your product here</a></strong><br>\n",
            "      Reach developers in every kitze repo.\n",
            "    </td>\n",
            "  </tr>\n",
            "</table>\n",
        );
        assert_eq!(
            render_sponsor_readme(std::slice::from_ref(&sponsor), Some("kitze/react-hanger")),
            expected
        );

        // Escapes HTML, appends ref after existing query params, omits absent image.
        let special = PublicSponsorItem::new(
            "acme",
            "<Acme & Co>",
            "Use \"safe\" 'widgets' <now>.",
            "https://example.com/?source=readme&offer=1",
            None,
        );
        let escaped = render_sponsor_readme(&[special], Some("kitze/repo"));
        assert!(escaped.contains(
            "href=\"https://example.com/?source=readme&amp;offer=1&amp;ref=kitze%2Frepo\""
        ));
        assert!(escaped.contains("&lt;Acme &amp; Co&gt;"));
        assert!(escaped.contains("Use &quot;safe&quot; &#39;widgets&#39; &lt;now&gt;."));
        assert!(!escaped.contains("<img"));

        // Empty list produces full-width 100% colspan=3 checkout cell.
        let empty = render_sponsor_readme(&[], None);
        assert!(empty.contains("<td width=\"100%\" colspan=\"3\" valign=\"top\">"));
        assert!(empty.contains("href=\"https://www.kitze.io/sponsors\""));

        // 2 sponsors + 1 CTA fills one exact 3-column row with no colspan.
        let two = render_sponsor_readme(&[sponsor.clone(), sponsor.clone()], None);
        assert!(!two.contains("colspan="));
        assert_eq!(two.matches("width=\"33%\"").count(), 3);

        // 3 sponsors + 1 CTA wraps CTA onto second row with width=100% colspan=3.
        let three = render_sponsor_readme(&[sponsor.clone(), sponsor.clone(), sponsor], None);
        assert_eq!(three.matches("<tr>").count(), 2);
        assert!(three.contains("<td width=\"100%\" colspan=\"3\" valign=\"top\">"));

        // Unsafe URL schemes (javascript:, data:, http:, embedded credentials) are rejected/stripped.
        let unsafe_link = PublicSponsorItem::new(
            "evil",
            "Evil Co",
            "XSS attempt",
            "javascript:alert(1)",
            Some("https://safe.example.com/logo.png".into()),
        );
        let unsafe_img = PublicSponsorItem::new(
            "badimg",
            "Safe Co",
            "Good link with unsafe image",
            "https://safe.example.com/",
            Some("data:image/svg+xml,<svg onload=alert(1)>".into()),
        );
        let rendered = render_sponsor_readme_with_checkout(
            &[unsafe_link, unsafe_img],
            Some("kitze/repo"),
            "javascript:alert(2)",
        );
        assert!(!rendered.contains("javascript:"));
        assert!(!rendered.contains("data:"));
        assert!(!rendered.contains("Evil Co"));
        assert!(rendered.contains("Safe Co"));
        assert!(!rendered.contains("<img"));
        assert!(rendered.contains("https://www.kitze.io/sponsors?ref=kitze%2Frepo"));
    }

    #[test]
    fn computes_pre_tax_amount_and_checks_entitlement() {
        assert_eq!(
            sponsor_order_pre_tax_amount(Some(18_029), Some(3_129)),
            Some(14_900)
        );
        assert_eq!(
            sponsor_order_pre_tax_amount(Some(14_900), None),
            Some(14_900)
        );
        assert_eq!(sponsor_order_pre_tax_amount(None, Some(3_129)), None);
        assert_eq!(
            sponsor_order_pre_tax_amount_with_net(Some(14_900), Some(18_029), Some(3_129)),
            Some(14_900)
        );
        assert_eq!(
            sponsor_order_pre_tax_amount_with_net(None, Some(18_029), Some(3_129)),
            Some(14_900)
        );

        let products = SponsorProducts::new("prod_monthly", "prod_yearly");
        let monthly_order = SponsorOrderInput {
            product_id: Some("prod_monthly".into()),
            currency: Some("usd".into()),
            total_amount: Some(14_900),
            ..Default::default()
        };
        assert_eq!(
            check_sponsor_entitlement(&monthly_order, &products),
            SponsorEntitlement::Entitled(SponsorInterval::Monthly)
        );

        // EU VAT order with net_amount or total - tax.
        let taxed_with_net = SponsorOrderInput {
            product_id: Some("prod_monthly".into()),
            currency: Some("USD".into()),
            net_amount: Some(14_900),
            tax_amount: Some(3_129),
            total_amount: Some(18_029),
            ..Default::default()
        };
        assert_eq!(
            check_sponsor_entitlement(&taxed_with_net, &products),
            SponsorEntitlement::Entitled(SponsorInterval::Monthly)
        );
        let taxed_without_net = SponsorOrderInput {
            net_amount: None,
            ..taxed_with_net.clone()
        };
        assert_eq!(
            check_sponsor_entitlement(&taxed_without_net, &products),
            SponsorEntitlement::Entitled(SponsorInterval::Monthly)
        );

        // Yearly exact price.
        let yearly_order = SponsorOrderInput {
            product_id: Some("prod_yearly".into()),
            currency: Some("usd".into()),
            total_amount: Some(99_900),
            ..Default::default()
        };
        assert_eq!(
            check_sponsor_entitlement(&yearly_order, &products),
            SponsorEntitlement::Entitled(SponsorInterval::Yearly)
        );

        // Rejections: unknown product, amount mismatch, currency mismatch.
        let unknown = SponsorOrderInput {
            product_id: Some("prod_other".into()),
            ..yearly_order.clone()
        };
        assert_eq!(
            check_sponsor_entitlement(&unknown, &products),
            SponsorEntitlement::Rejected(SponsorEntitlementRejection::UnknownProduct)
        );
        assert_eq!(
            check_sponsor_entitlement(&yearly_order, &SponsorProducts::default()),
            SponsorEntitlement::Rejected(SponsorEntitlementRejection::UnknownProduct)
        );

        let underpaid = SponsorOrderInput {
            total_amount: Some(1_000),
            ..yearly_order.clone()
        };
        assert_eq!(
            check_sponsor_entitlement(&underpaid, &products),
            SponsorEntitlement::Rejected(SponsorEntitlementRejection::AmountMismatch)
        );

        let eur = SponsorOrderInput {
            currency: Some("eur".into()),
            ..yearly_order.clone()
        };
        assert_eq!(
            check_sponsor_entitlement(&eur, &products),
            SponsorEntitlement::Rejected(SponsorEntitlementRejection::CurrencyMismatch)
        );

        let no_currency = SponsorOrderInput {
            currency: None,
            ..yearly_order
        };
        assert_eq!(
            check_sponsor_entitlement(&no_currency, &products),
            SponsorEntitlement::Rejected(SponsorEntitlementRejection::CurrencyMismatch)
        );

        // Black Friday $99 monthly requires exact configured discount ID on monthly only.
        let bf_products = products.clone().with_bf_monthly_discount_id("disc_bf");
        let bf_order = SponsorOrderInput {
            product_id: Some("prod_monthly".into()),
            currency: Some("usd".into()),
            discount_id: Some("disc_bf".into()),
            net_amount: Some(9_900),
            tax_amount: Some(2_079),
            total_amount: Some(11_979),
        };
        assert_eq!(
            check_sponsor_entitlement(&bf_order, &bf_products),
            SponsorEntitlement::Entitled(SponsorInterval::Monthly)
        );
        // Without configured discount -> rejected.
        assert_eq!(
            check_sponsor_entitlement(&bf_order, &products),
            SponsorEntitlement::Rejected(SponsorEntitlementRejection::AmountMismatch)
        );
        // Wrong discount -> rejected.
        let wrong_disc = SponsorOrderInput {
            discount_id: Some("disc_other".into()),
            ..bf_order.clone()
        };
        assert_eq!(
            check_sponsor_entitlement(&wrong_disc, &bf_products),
            SponsorEntitlement::Rejected(SponsorEntitlementRejection::AmountMismatch)
        );
        // BF discount never applies to yearly.
        let yearly_bf = SponsorOrderInput {
            product_id: Some("prod_yearly".into()),
            ..bf_order
        };
        assert_eq!(
            check_sponsor_entitlement(&yearly_bf, &bf_products),
            SponsorEntitlement::Rejected(SponsorEntitlementRejection::AmountMismatch)
        );
    }

    #[test]
    fn validates_and_serializes_pending_sponsor_changes() {
        let own_origin = "http://media.local:3094/art";
        let own_artwork = format!(
            "{own_origin}/sponsors/{}/{}.webp",
            "a".repeat(24),
            "b".repeat(64)
        );

        let changes = PendingSponsorChanges::new(
            "  Acme 2  ",
            "  Better tools for builders  ",
            "https://acme.dev/new",
            Some(own_artwork.clone()),
        );
        let json = changes.to_json(Some(own_origin)).unwrap();
        let parsed_val: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed_val["name"], "Acme 2");
        assert_eq!(parsed_val["description"], "Better tools for builders");
        assert_eq!(parsed_val["url"], "https://acme.dev/new");
        assert_eq!(parsed_val["imageUrl"], own_artwork);

        let restored = PendingSponsorChanges::from_json(&json, Some(own_origin)).unwrap();
        assert_eq!(restored.name, "Acme 2");
        assert_eq!(restored.image_url.as_deref(), Some(own_artwork.as_str()));

        // Arbitrary http:// image URL is rejected even when own artwork origin is configured.
        let bad_http = PendingSponsorChanges::new(
            "Acme 2",
            "Better tools for builders",
            "https://acme.dev/new",
            Some("http://evil.example/x.webp".to_owned()),
        );
        assert!(bad_http.validate(Some(own_origin)).is_err());

        // Credentialed URL and single-label host are rejected.
        let bad_creds = PendingSponsorChanges::new(
            "Acme",
            "Tools for builders",
            "https://user:pass@acme.dev",
            None,
        );
        assert!(bad_creds.validate(None).is_err());
        let bad_host =
            PendingSponsorChanges::new("Acme", "Tools for builders", "https://localhost/ad", None);
        assert!(bad_host.validate(None).is_err());

        // Length bounds enforced (name 2..=60, description 5..=160).
        let short_name =
            PendingSponsorChanges::new("A", "Tools for builders", "https://acme.dev", None);
        assert!(short_name.validate(None).is_err());
        let short_desc = PendingSponsorChanges::new("Acme", "Hi", "https://acme.dev", None);
        assert!(short_desc.validate(None).is_err());

        // Unknown fields rejected (deny_unknown_fields).
        let extra = r#"{"name":"Acme","description":"Tools for builders","url":"https://acme.dev","imageUrl":null,"extra":true}"#;
        assert!(PendingSponsorChanges::from_json(extra, None).is_err());

        // parse_optional_json fails closed to None on invalid JSON or invalid fields.
        assert!(PendingSponsorChanges::parse_optional_json(None, None).is_none());
        assert!(PendingSponsorChanges::parse_optional_json(Some("not-json"), None).is_none());
        assert!(PendingSponsorChanges::parse_optional_json(Some(&json), None).is_none());
        assert!(
            PendingSponsorChanges::parse_optional_json(Some(&json), Some(own_origin)).is_some()
        );
    }

    #[test]
    fn bf_discount_resolution_and_checkout_prefill_match_ts() {
        assert_eq!(
            configured_bf_monthly_discount_id("production", None).as_deref(),
            Some(DEFAULT_POLAR_SPONSOR_BF_MONTHLY_DISCOUNT_ID)
        );
        assert_eq!(configured_bf_monthly_discount_id("sandbox", None), None);
        assert_eq!(
            configured_bf_monthly_discount_id("sandbox", Some("disc_sbx")).as_deref(),
            Some("disc_sbx")
        );
        assert_eq!(
            configured_bf_monthly_discount_id("production", Some("off")),
            None
        );
        assert_eq!(
            configured_bf_monthly_discount_id("production", Some("NONE")),
            None
        );

        assert!(is_sponsor_bf_sale_active(SPONSOR_BF_SALE_START_UNIX));
        assert!(!is_sponsor_bf_sale_active(SPONSOR_BF_SALE_START_UNIX - 1));
        assert!(!is_sponsor_bf_sale_active(SPONSOR_BF_SALE_END_UNIX));

        assert_eq!(
            prefill_from_checkout(None, Some("Ada"), Some("ada@acme.dev")),
            CheckoutPrefill {
                name: "Ada".into(),
                url: "https://acme.dev".into(),
            }
        );
        assert_eq!(
            prefill_from_checkout(Some("Acme Inc."), Some("Ada"), Some("ada@gmail.com")),
            CheckoutPrefill {
                name: "Acme Inc.".into(),
                url: String::new(),
            }
        );
    }
}
