use laravel::config::Section;
use url::Url;

pub const MAX_URL_BYTES: usize = 2048;
pub const MAX_REF_TAG_BYTES: usize = 128;
pub const MAX_GRID_SLOTS_LIMIT: usize = 100;
pub const MAX_REMOTE_CACHE_TTL_SECS: u64 = 86_400;

/// Configuration for `laravel-rust-sponsors`, loaded from environment variables.
#[derive(Debug, Clone, Section)]
#[non_exhaustive]
pub struct SponsorsConfig {
    /// Optional referral tag appended as `?ref=...` on outbound `https://` sponsor URLs without
    /// clobbering existing query parameters.
    #[env("SPONSORS_REF_TAG")]
    pub ref_tag: Option<String>,

    /// Optional HTTPS JSON feed URL (for example `https://www.kitze.io/api/sponsors`).
    #[env("SPONSORS_REMOTE_FEED_URL")]
    pub remote_feed_url: Option<String>,

    /// Cache TTL in seconds for the remote JSON feed (`0` disables caching, max `86400`).
    #[env("SPONSORS_REMOTE_CACHE_TTL_SECS", default = 300)]
    pub remote_cache_ttl_secs: u64,

    /// Maximum number of grid sponsor slots returned by [`crate::SponsorService::active_slots`]
    /// and sold concurrently by grid activation (`0..=100`).
    #[env("SPONSORS_MAX_GRID_SLOTS", default = 6)]
    pub max_grid_slots: usize,
}

impl SponsorsConfig {
    /// Creates a [`SponsorsConfig`] with default settings for programmatic construction.
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns a trimmed, non-empty referral tag if configured.
    pub fn normalized_ref_tag(&self) -> Option<&str> {
        self.ref_tag
            .as_deref()
            .map(str::trim)
            .filter(|tag| !tag.is_empty())
    }

    /// Validates and parses `remote_feed_url` as a strict `https://` URL with no credentials.
    pub fn validated_remote_feed_url(&self) -> Result<Option<Url>, String> {
        let Some(raw) = self
            .remote_feed_url
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
        else {
            return Ok(None);
        };

        validate_https_url(raw).map(Some)
    }

    /// Validates all configuration values at boot or construction time.
    pub fn validate(&self) -> Result<(), String> {
        if let Some(tag) = self.normalized_ref_tag()
            && (tag.len() > MAX_REF_TAG_BYTES
                || tag.chars().any(|c| c.is_control() || c.is_whitespace()))
        {
            return Err(format!(
                "SPONSORS_REF_TAG must be 1..={MAX_REF_TAG_BYTES} printable non-whitespace bytes"
            ));
        }

        let _ = self.validated_remote_feed_url()?;

        if self.remote_cache_ttl_secs > MAX_REMOTE_CACHE_TTL_SECS {
            return Err(format!(
                "SPONSORS_REMOTE_CACHE_TTL_SECS must be <= {MAX_REMOTE_CACHE_TTL_SECS}"
            ));
        }

        if self.max_grid_slots > MAX_GRID_SLOTS_LIMIT {
            return Err(format!(
                "SPONSORS_MAX_GRID_SLOTS must be <= {MAX_GRID_SLOTS_LIMIT}"
            ));
        }

        Ok(())
    }
}

/// Validates an outbound sponsor or feed URL: strictly `https://`, non-empty host,
/// no embedded credentials (`user:pass@`), no ASCII control characters, and `<= 2048` bytes.
pub fn validate_https_url(raw: &str) -> Result<Url, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > MAX_URL_BYTES {
        return Err(format!("URL must be 1..={MAX_URL_BYTES} bytes"));
    }
    if trimmed.bytes().any(|b| b.is_ascii_control()) {
        return Err("URL must not contain control characters".into());
    }

    let parsed = Url::parse(trimmed).map_err(|err| format!("invalid URL: {err}"))?;
    if parsed.scheme() != "https" {
        return Err("URL must use the https:// scheme".into());
    }
    if parsed.host_str().is_none_or(str::is_empty) {
        return Err("URL must include a valid host".into());
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err("URL must not contain embedded credentials".into());
    }
    if parsed.as_str().len() > MAX_URL_BYTES {
        return Err(format!(
            "Normalized URL must be at most {MAX_URL_BYTES} bytes"
        ));
    }

    Ok(parsed)
}

/// Validates an untrusted sponsor or remote-feed logo URL: strictly `https://` ONLY.
///
/// Relative paths (such as `/logout` or `/admin?...`) are rejected to prevent same-origin
/// cookie-bearing GET CSRF when rendered in `<img src>`. Use [`validate_house_logo_url`] only
/// for trusted server-defined [`crate::HouseSponsor`] entries.
pub fn validate_logo_url(raw: &str) -> Result<String, String> {
    validate_https_url(raw).map(Into::into)
}

/// Validates a logo URL for a trusted server-defined [`crate::HouseSponsor`]: either a strict
/// `https://` URL or a safe root-relative asset path starting with a single `/` (rejects
/// protocol-relative `//...`, backslashes, whitespace, control chars, `?`, `#`, `.`, `..`, and
/// percent-encoded dot segments like `%2e`).
pub fn validate_house_logo_url(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.starts_with('/') {
        return validate_root_relative_path(trimmed, "logo_url", false);
    }
    validate_https_url(trimmed).map(Into::into)
}

/// Validates a destination link URL for a trusted server-defined [`crate::HouseSponsor`]:
/// either a strict `https://` URL or a safe root-relative internal link such as `/advertise`
/// (rejects protocol-relative `//...`, backslashes, whitespace, control chars, `.`, `..`, and
/// `%2e`).
pub fn validate_house_url(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.starts_with('/') {
        return validate_root_relative_path(trimmed, "url", true);
    }
    validate_https_url(trimmed).map(Into::into)
}

fn validate_root_relative_path(
    trimmed: &str,
    field: &str,
    allow_query_or_fragment: bool,
) -> Result<String, String> {
    if trimmed.is_empty() || trimmed.len() > MAX_URL_BYTES {
        return Err(format!("{field} must be 1..={MAX_URL_BYTES} bytes"));
    }
    if trimmed
        .bytes()
        .any(|b| b.is_ascii_control() || b.is_ascii_whitespace())
    {
        return Err(format!(
            "{field} must not contain whitespace or control characters"
        ));
    }
    if trimmed.starts_with("//") {
        return Err(format!("{field} must not be protocol-relative ('//...')"));
    }
    if trimmed.contains('\\') {
        return Err(format!("{field} must not contain backslashes"));
    }
    if !allow_query_or_fragment && trimmed.contains(['?', '#']) {
        return Err(format!(
            "{field} root-relative asset paths must not contain '?' or '#'"
        ));
    }
    let path_part = trimmed.split(['?', '#']).next().unwrap_or(trimmed);
    let lower = path_part.to_ascii_lowercase();
    if lower.contains("%2e") || lower.contains("%2f") || lower.contains("%5c") {
        return Err(format!(
            "{field} must not contain percent-encoded dot or slash segments"
        ));
    }
    if path_part.split('/').any(|seg| seg == "." || seg == "..") {
        return Err(format!(
            "{field} must not contain '.' or '..' path traversal segments"
        ));
    }
    Ok(trimmed.to_owned())
}
