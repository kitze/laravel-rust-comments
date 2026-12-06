#![forbid(unsafe_code)]
//! Article comment threads, nested replies, single-emoji reactions, moderation reports, and atomic
//! database rate limiting for Laravel for Rust.
//!
//! Register [`CommentsServiceProvider`] in `src/app.rs` to discover [`CommentsConfig`] from
//! `COMMENTS_*` environment variables and inject [`CommentsService`] as an application singleton.
//!
//! All SQL statements target the exact Prisma PostgreSQL table and quoted camelCase column names
//! (`comment_threads`, `comments`, `comment_reactions`, `comment_reports`, `community_limits`, and
//! `users`) while also supporting SQLite seamlessly for fast in-memory integration tests.

pub mod config;
pub mod error;
pub mod models;
pub mod service;
pub mod validation;

use laravel::config::{Config, Env};
use laravel::container::Registrar;
use laravel::foundation::ServiceProvider;

pub use crate::config::{
    CommentsConfig, DEFAULT_DUPLICATE_WINDOW_SECS, DEFAULT_MAX_BODY_CHARS, DEFAULT_MAX_LINKS,
    DEFAULT_MAX_REPORT_REASON_CHARS, DEFAULT_PAGE_SIZE, DEFAULT_REACTION_DAY_LIMIT,
    DEFAULT_REACTION_MINUTE_LIMIT, DEFAULT_READ_ARTICLE_LIMIT, DEFAULT_READ_GLOBAL_LIMIT,
    DEFAULT_READ_WINDOW_SECS, DEFAULT_WRITE_DAY_LIMIT, DEFAULT_WRITE_MINUTE_LIMIT, MAX_PAGE_SIZE,
};
pub use crate::error::CommentsError;
pub use crate::models::{
    CommentCursor, CommentItem, CommentPage, CommentRecord, CommentReportItem, CommentReportPage,
    CommentReportRecord, CommentState, CommentThread, CommentUser, CommentViewer,
    CreateCommentInput, EditCommentInput, ListCommentsInput, ModerationAction, ReactionCount,
    ReactionSummary, ReportCommentInput, ReportedCommentSnippet,
};
pub use crate::service::{CommentsService, consume_limit, prune_expired_limits};
pub use crate::validation::{
    MAX_CURSOR_TOKEN_LEN, MAX_IDENTIFIER_LEN, MAX_REACTION_EMOJI_LEN, QUICK_REACTIONS,
    QuickReaction, ReactionEmoji, assert_actor, assert_admin, assert_owner, assert_reply_target,
    compute_body_hash, count_links, decode_cursor, encode_cursor, summarize_reactions,
    update_reaction_counts, validate_comment_body, validate_comment_body_with_limits,
    validate_reaction_emoji, validate_report_reason, validate_report_reason_with_max,
};

/// Registers [`CommentsConfig`] discovery and the [`CommentsService`] singleton on a Laravel app.
#[derive(Debug, Clone, Copy, Default)]
pub struct CommentsServiceProvider;

impl ServiceProvider for CommentsServiceProvider {
    fn config(&self, config: &mut Config, env: &Env) {
        config.discover(env!("CARGO_CRATE_NAME"), env);
    }

    fn register(&self, app: &mut Registrar) {
        app.singleton(async |app| {
            let config = app.config().section::<CommentsConfig>().clone();
            CommentsService::try_new(config).map_err(|err| {
                tracing::error!(error = %err, "Invalid COMMENTS_* configuration");
                laravel::Error::from(err)
            })
        });
    }
}
