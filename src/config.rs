use laravel::config::Section;

use crate::error::CommentsError;

/// Default page size for paginated comment and report listings.
pub const DEFAULT_PAGE_SIZE: u32 = 20;
/// Maximum allowed page size for any single paginated query.
pub const MAX_PAGE_SIZE: u32 = 100;
/// Default maximum character count for a comment body.
pub const DEFAULT_MAX_BODY_CHARS: usize = 2_000;
/// Default maximum number of URLs/links permitted in a comment body.
pub const DEFAULT_MAX_LINKS: usize = 2;
/// Default maximum character count for a comment report reason.
pub const DEFAULT_MAX_REPORT_REASON_CHARS: usize = 500;
/// Default duplicate comment deduplication window in seconds (24 hours).
pub const DEFAULT_DUPLICATE_WINDOW_SECS: i64 = 86_400;
/// Default global comment read rate limit per window.
pub const DEFAULT_READ_GLOBAL_LIMIT: i32 = 3_000;
/// Default per-article comment read rate limit per window.
pub const DEFAULT_READ_ARTICLE_LIMIT: i32 = 300;
/// Default comment read rate-limit window in seconds (1 minute).
pub const DEFAULT_READ_WINDOW_SECS: i64 = 60;
/// Default per-user comment write limit per minute.
pub const DEFAULT_WRITE_MINUTE_LIMIT: i32 = 10;
/// Default per-user comment write limit per day.
pub const DEFAULT_WRITE_DAY_LIMIT: i32 = 100;
/// Default per-user reaction write limit per minute.
pub const DEFAULT_REACTION_MINUTE_LIMIT: i32 = 60;
/// Default per-user reaction write limit per day.
pub const DEFAULT_REACTION_DAY_LIMIT: i32 = 600;

/// Environment-backed configuration for `laravel-rust-comments`, discovered automatically by
/// [`crate::CommentsServiceProvider`].
#[derive(Debug, Clone, PartialEq, Eq, Section)]
#[non_exhaustive]
pub struct CommentsConfig {
    /// Default number of items returned per page (clamped to `1..=100`, default `20`).
    #[env("COMMENTS_PAGE_SIZE", default = 20)]
    pub page_size: u32,

    /// Maximum allowed comment body length in Unicode scalar values (default `2000`).
    #[env("COMMENTS_MAX_BODY_CHARS", default = 2_000)]
    pub max_body_chars: usize,

    /// Maximum allowed links (`http://`, `https://`, `www.`) per comment (default `2`).
    #[env("COMMENTS_MAX_LINKS", default = 2)]
    pub max_links: usize,

    /// Maximum allowed length of a report reason in Unicode scalar values (default `500`).
    #[env("COMMENTS_MAX_REPORT_REASON_CHARS", default = 500)]
    pub max_report_reason_chars: usize,

    /// Optional maximum reply nesting depth (`None` allows arbitrary nesting; `Some(1)` allows
    /// replies only to top-level comments; `Some(0)` disables replies altogether).
    #[env("COMMENTS_MAX_REPLY_DEPTH")]
    pub max_reply_depth: Option<u32>,

    /// Window in seconds during which duplicate normalized comment bodies by the same user are
    /// rejected (default `86400` = 24 hours; `0` disables duplicate checking).
    #[env("COMMENTS_DUPLICATE_WINDOW_SECS", default = 86_400)]
    pub duplicate_window_secs: i64,

    /// Global read limit across all articles per `read_window_secs` (default `3000`).
    #[env("COMMENTS_READ_GLOBAL_LIMIT", default = 3_000)]
    pub read_global_limit: i32,

    /// Per-article read limit per `read_window_secs` (default `300`).
    #[env("COMMENTS_READ_ARTICLE_LIMIT", default = 300)]
    pub read_article_limit: i32,

    /// Read rate-limit window duration in seconds (default `60`).
    #[env("COMMENTS_READ_WINDOW_SECS", default = 60)]
    pub read_window_secs: i64,

    /// Per-user comment write limit per minute (default `10`).
    #[env("COMMENTS_WRITE_MINUTE_LIMIT", default = 10)]
    pub write_minute_limit: i32,

    /// Per-user comment write limit per 24 hours (default `100`).
    #[env("COMMENTS_WRITE_DAY_LIMIT", default = 100)]
    pub write_day_limit: i32,

    /// Per-user reaction limit per minute (default `60`).
    #[env("COMMENTS_REACTION_MINUTE_LIMIT", default = 60)]
    pub reaction_minute_limit: i32,

    /// Per-user reaction limit per 24 hours (default `600`).
    #[env("COMMENTS_REACTION_DAY_LIMIT", default = 600)]
    pub reaction_day_limit: i32,

    /// Whether atomic database rate limits via `community_limits` are enforced (default `true`).
    #[env("COMMENTS_ENFORCE_RATE_LIMITS", default = true)]
    pub enforce_rate_limits: bool,
}

impl CommentsConfig {
    /// Returns a programmatic default configuration.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Clamps `requested` (or `self.page_size`) into `1..=MAX_PAGE_SIZE`.
    #[must_use]
    pub fn effective_page_size(&self, requested: Option<u32>) -> u32 {
        requested.unwrap_or(self.page_size).clamp(1, MAX_PAGE_SIZE)
    }

    /// Validates numeric bounds on all configured limits and thresholds.
    ///
    /// # Errors
    ///
    /// Returns [`CommentsError::InvalidConfig`] if any limit or duration is non-positive or invalid.
    pub fn validate(&self) -> Result<(), CommentsError> {
        if self.page_size == 0 || self.page_size > MAX_PAGE_SIZE {
            return Err(CommentsError::InvalidConfig(format!(
                "COMMENTS_PAGE_SIZE must be in 1..={MAX_PAGE_SIZE}."
            )));
        }
        if self.max_body_chars == 0 || self.max_body_chars > DEFAULT_MAX_BODY_CHARS {
            return Err(CommentsError::InvalidConfig(format!(
                "COMMENTS_MAX_BODY_CHARS must be in 1..={DEFAULT_MAX_BODY_CHARS}."
            )));
        }
        if self.max_report_reason_chars == 0 || self.max_report_reason_chars > 5_000 {
            return Err(CommentsError::InvalidConfig(
                "COMMENTS_MAX_REPORT_REASON_CHARS must be in 1..=5000.".into(),
            ));
        }
        if self.duplicate_window_secs < 0 {
            return Err(CommentsError::InvalidConfig(
                "COMMENTS_DUPLICATE_WINDOW_SECS must be >= 0.".into(),
            ));
        }
        if self.read_window_secs <= 0 {
            return Err(CommentsError::InvalidConfig(
                "COMMENTS_READ_WINDOW_SECS must be > 0.".into(),
            ));
        }
        if self.read_global_limit <= 0
            || self.read_article_limit <= 0
            || self.write_minute_limit <= 0
            || self.write_day_limit <= 0
            || self.reaction_minute_limit <= 0
            || self.reaction_day_limit <= 0
        {
            return Err(CommentsError::InvalidConfig(
                "All COMMENTS_* rate limits must be > 0.".into(),
            ));
        }
        Ok(())
    }
}
