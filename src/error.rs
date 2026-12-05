use laravel::errors::Status;

/// Domain and HTTP-mapped errors returned by `laravel-rust-comments`.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error, Status)]
#[non_exhaustive]
pub enum CommentsError {
    /// Actor is missing, banned, or has an unverified email address.
    #[error("Unauthorized: {0}")]
    #[status(401)]
    Unauthorized(String),

    /// Actor lacks permission for this operation (e.g., not owner or not admin).
    #[error("Forbidden: {0}")]
    #[status(403)]
    Forbidden(String),

    /// Comment thread has been closed by a moderator.
    #[error("Comment thread is closed.")]
    #[status(403)]
    ThreadClosed,

    /// Target comment, thread, or resource does not exist (or is not visible in this context).
    #[error("Not found: {0}")]
    #[status(404)]
    NotFound(String),

    /// Identical normalized comment body was recently posted by the same user.
    #[error("Duplicate comment submitted within the deduplication window.")]
    #[status(409)]
    DuplicateComment,

    /// Caller-supplied input failed validation (body, emoji, cursor, reply target, reason, state).
    #[error("Invalid comments input: {0}")]
    #[status(422)]
    InvalidInput(String),

    /// Atomic database rate limit exceeded for the given bucket key.
    #[error("Rate limit exceeded for `{key}` ({limit} requests per {window_secs}s).")]
    #[status(429)]
    RateLimited {
        key: String,
        limit: i32,
        window_secs: i64,
    },

    /// Crate configuration is invalid.
    #[error("Invalid comments configuration: {0}")]
    #[status(500)]
    InvalidConfig(String),

    /// Unexpected database failure (details logged internally via `tracing`).
    #[error("An internal database error occurred.")]
    #[status(500)]
    Database,
}

impl From<laravel::Error> for CommentsError {
    fn from(err: laravel::Error) -> Self {
        if let Some(domain) = err.downcast_ref::<Self>() {
            return domain.clone();
        }
        tracing::error!(error = %err, "laravel-rust-comments database error");
        Self::Database
    }
}
