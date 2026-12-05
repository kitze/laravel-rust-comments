# `laravel-rust-comments`

Article comment threads, nested replies, single-emoji reactions, moderation reports, and atomic database rate limiting for [Laravel for Rust](https://laravel.com/rust) (`laravel-rust = "0.2.0"`).

Designed for drop-in compatibility with existing Prisma PostgreSQL schemas (`comment_threads`, `comments`, `comment_reactions`, `comment_reports`, `community_limits`, and `users` using quoted camelCase column names) while also running seamlessly on SQLite for fast in-memory integration tests.

## Features

- **Pure-Rust validation & helpers (`validation`)**:
  - `validate_comment_body` — trims whitespace, enforces `1..=2000` Unicode chars, rejects control characters (except `\t`, `\n`, `\r`), and caps links (`http://`, `https://`, `www.`) at 2.
  - `compute_body_hash` — collapses whitespace runs, lowercases, and returns a lowercase SHA-256 hex digest for duplicate detection.
  - `ReactionEmoji` & `QUICK_REACTIONS` — validates any single-grapheme Unicode emoji (up to 24 characters/UTF-16 code units, matching `\p{Extended_Pictographic}`, `\p{Regional_Indicator}`, or `\u{20E3}`) plus the 10 quick-reaction presets.
  - `summarize_reactions` & `update_reaction_counts` — deterministic reaction aggregation and optimistic count updates.
  - `encode_cursor` / `decode_cursor` — opaque URL-safe base64 keyset cursors for `(created_at, id)`.
- **Full SQL-backed `CommentsService` (`service`)**:
  - `list_comments` & `list_replies` — cursor-paginated listings with reply counts, reaction summaries, author display info, privacy-safe `userId` projection, and automatic redaction for `hidden`/`deleted` comments.
  - `create_comment` — verified/non-banned actor guard, closed-thread guard, duplicate `bodyHash` window guard, same-article visible parent guard with optional `max_reply_depth`, and atomic rate limits via `community_limits`.
  - `edit_comment` — author-only edits on visible comments in open threads with duplicate detection excluding self.
  - `delete_comment` — author or admin soft-delete (`state = 'deleted'`, erases body/hash/userId, clears reports & reactions, preserves reply topology).
  - `toggle_reaction` & `set_reaction` — one reaction per `(commentId, userId)` with automatic toggling/switching and closed-thread enforcement (removal remains allowed when closed).
  - `report_comment`, `list_reports`, `moderate_comment`, `set_thread_closed`, `set_user_banned` — full moderation workflow with permanent deletion enforcement and unique per-user reporting.
  - `consume_limit` — single atomic conditional `INSERT ... ON CONFLICT DO UPDATE ... WHERE ... RETURNING count` rate limiter using `clock_timestamp() AT TIME ZONE 'UTC'` on PostgreSQL.

## Installation

```toml
[dependencies]
laravel-rust = { version = "0.2.0", features = ["database-postgres"] }
laravel-rust-comments = "0.2.0"
```

Register `CommentsServiceProvider` in your application bootstrap:

```rust
use laravel::prelude::*;
use laravel_rust_comments::CommentsServiceProvider;

let app = Application::configure()
    .with_providers(|providers| {
        providers.add(CommentsServiceProvider);
    })
    .create();
```

Inject `CommentsService` into any route handler or service:

```rust
use laravel::prelude::*;
use laravel_rust_comments::{CommentViewer, CommentsService, CreateCommentInput};

async fn post_comment(
    comments: Inject<CommentsService>,
    actor_id: String,
    article_id: String,
    body: String,
) -> Result<Json<serde_json::Value>, laravel_rust_comments::CommentsError> {
    let created = comments
        .create_comment(&actor_id, &CreateCommentInput::new(article_id, body))
        .await?;
    Ok(Json(serde_json::to_value(created).unwrap()))
}
```

## Configuration

`CommentsServiceProvider` automatically discovers `CommentsConfig` from environment variables:

| Variable | Default | Description |
| --- | --- | --- |
| `COMMENTS_PAGE_SIZE` | `20` | Default items per page (`1..=100`) |
| `COMMENTS_MAX_BODY_CHARS` | `2000` | Maximum comment body length in chars |
| `COMMENTS_MAX_LINKS` | `2` | Maximum link prefixes (`http://`, `https://`, `www.`) |
| `COMMENTS_MAX_REPORT_REASON_CHARS` | `500` | Maximum report reason length in chars |
| `COMMENTS_MAX_REPLY_DEPTH` | *(unset)* | Optional reply nesting cap (`1` = single-level replies; unset = arbitrary depth) |
| `COMMENTS_DUPLICATE_WINDOW_SECS` | `86400` | Duplicate `bodyHash` window in seconds (`0` disables) |
| `COMMENTS_READ_GLOBAL_LIMIT` | `3000` | Global reads per read window |
| `COMMENTS_READ_ARTICLE_LIMIT` | `300` | Per-article reads per read window |
| `COMMENTS_READ_WINDOW_SECS` | `60` | Read rate-limit window duration in seconds |
| `COMMENTS_WRITE_MINUTE_LIMIT` | `10` | Per-user writes per minute |
| `COMMENTS_WRITE_DAY_LIMIT` | `100` | Per-user writes per 24 hours |
| `COMMENTS_REACTION_MINUTE_LIMIT` | `60` | Per-user reactions per minute |
| `COMMENTS_REACTION_DAY_LIMIT` | `600` | Per-user reactions per 24 hours |
| `COMMENTS_ENFORCE_RATE_LIMITS` | `true` | Toggle `community_limits` rate limiting |

## PostgreSQL Schema Compatibility

All queries use exact quoted Prisma column names against `comment_threads`, `comments`, `comment_reactions`, `comment_reports`, `community_limits`, and `users` (`"articleId"`, `"userId"`, `"parentId"`, `"bodyHash"`, `"createdAt"`, `"updatedAt"`, `"commentId"`, `"expiresAt"`, `"emailVerified"`, `"isOwner"`).

For greenfield deployments or test suites without existing Prisma migrations, call `CommentsService::create_schema_if_not_exists().await?`.

## License

MIT — see [LICENSE](LICENSE).
