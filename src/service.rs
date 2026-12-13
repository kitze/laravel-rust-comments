use std::collections::{HashMap, HashSet};

use laravel::db::{self, Row, Transaction, Driver};
use laravel::time::civil::DateTime as CivilDateTime;
use laravel::time::tz::Offset;
use laravel::time::{SignedDuration, Timestamp};

use crate::config::{CommentsConfig, DEFAULT_MAX_BODY_CHARS};
use crate::error::CommentsError;
use crate::models::{
    CommentCursor, CommentItem, CommentPage, CommentRecord, CommentReportItem, CommentReportPage,
    CommentReportRecord, CommentState, CommentThread, CommentUser, CommentViewer,
    CreateCommentInput, EditCommentInput, ListCommentsInput, ReactionCount, ReactionSummary,
    ReportCommentInput, ReportedCommentSnippet,
};
use crate::validation::{
    ReactionEmoji, assert_actor, assert_admin, assert_owner, assert_reply_target,
    compute_body_hash, encode_cursor, validate_comment_body_with_limits, validate_cursor_timestamp,
    validate_identifier, validate_report_reason_with_max,
};

const MINUTE_SECS: i64 = 60;
const DAY_SECS: i64 = 86_400;
const MAX_LIMIT_PRUNE_BATCH: i64 = 5_000;
const DELETED_ACCOUNT_NAME: &str = "Deleted account";

/// Truncates a [`Timestamp`] to millisecond precision to match Prisma `TIMESTAMP(3)` columns.
pub(crate) fn truncate_to_millis(ts: Timestamp) -> Timestamp {
    let nanos = ts.as_nanosecond();
    let truncated = nanos - nanos.rem_euclid(1_000_000);
    Timestamp::from_nanosecond(truncated).unwrap_or(ts)
}

/// Converts a UTC [`Timestamp`] into a millisecond-precision UTC civil `DateTime`.
///
/// Binding `civil::DateTime` matches PostgreSQL `TIMESTAMP(3) WITHOUT TIME ZONE` columns natively
/// (preserving B-tree index usage) and serializes consistently on SQLite (`YYYY-MM-DD HH:MM:SS[.fff]`).
pub(crate) fn utc_datetime(ts: Timestamp) -> CivilDateTime {
    Offset::UTC.to_datetime(truncate_to_millis(ts))
}

async fn run_tx<T, F>(f: F) -> Result<T, CommentsError>
where
    F: AsyncFnOnce(&mut Transaction<'_>) -> Result<T, CommentsError>,
{
    db::transaction(async move |tx| f(tx).await.map_err(laravel::Error::from))
        .await
        .map_err(CommentsError::from)
}

/// Atomically consumes one unit from a fixed/sliding `community_limits` bucket on the default
/// database connection.
///
/// On PostgreSQL this executes a single conditional `INSERT ... ON CONFLICT ("key") DO UPDATE ...
/// WHERE ... RETURNING "count"` using `clock_timestamp() AT TIME ZONE 'UTC'` so every replica
/// shares one authoritative database clock. On SQLite it runs the equivalent conditional upsert
/// against `laravel::now()`.
///
/// Returns `Ok(true)` if the request is within budget or `Ok(false)` when the bucket is full.
///
/// # Errors
///
/// Returns [`CommentsError::InvalidInput`] if `key`, `max`, or `window_secs` is invalid, or
/// [`CommentsError::Database`] on unexpected database errors.
pub async fn consume_limit(key: &str, max: i32, window_secs: i64) -> Result<bool, CommentsError> {
    if key.is_empty() || key.len() > 255 || key.chars().any(char::is_control) {
        return Err(CommentsError::InvalidInput(
            "Rate limit key must be 1..=255 non-control characters.".into(),
        ));
    }
    if max <= 0 {
        return Err(CommentsError::InvalidInput(
            "Rate limit max must be > 0.".into(),
        ));
    }
    if window_secs <= 0 {
        return Err(CommentsError::InvalidInput(
            "Rate limit window_secs must be > 0.".into(),
        ));
    }

    let conn = db::default_connection()?;
    let row = if conn.driver() == Driver::Postgres {
        db::query!(
            conn,
            "INSERT INTO \"community_limits\" (\"key\", \"count\", \"expiresAt\")
             VALUES ({key}, 1, (clock_timestamp() AT TIME ZONE 'UTC') + ({window_secs} * interval '1 second'))
             ON CONFLICT (\"key\") DO UPDATE SET
               \"count\" = CASE
                 WHEN \"community_limits\".\"expiresAt\" <= (clock_timestamp() AT TIME ZONE 'UTC') THEN 1
                 ELSE \"community_limits\".\"count\" + 1
               END,
               \"expiresAt\" = CASE
                 WHEN \"community_limits\".\"expiresAt\" <= (clock_timestamp() AT TIME ZONE 'UTC')
                   THEN (clock_timestamp() AT TIME ZONE 'UTC') + ({window_secs} * interval '1 second')
                 ELSE \"community_limits\".\"expiresAt\"
               END
             WHERE \"community_limits\".\"expiresAt\" <= (clock_timestamp() AT TIME ZONE 'UTC')
                OR \"community_limits\".\"count\" < {max}
             RETURNING \"count\""
        )
        .select_one()
        .await?
    } else {
        let now = laravel::now().timestamp();
        let now_dt = utc_datetime(now);
        let expires_at = utc_datetime(
            now.checked_add(SignedDuration::from_secs(window_secs))
                .map_err(|_| CommentsError::InvalidInput("window_secs out of range.".into()))?,
        );
        db::query!(
            conn,
            "INSERT INTO \"community_limits\" (\"key\", \"count\", \"expiresAt\")
             VALUES ({key}, 1, {expires_at})
             ON CONFLICT (\"key\") DO UPDATE SET
               \"count\" = CASE
                 WHEN \"community_limits\".\"expiresAt\" <= {now_dt} THEN 1
                 ELSE \"community_limits\".\"count\" + 1
               END,
               \"expiresAt\" = CASE
                 WHEN \"community_limits\".\"expiresAt\" <= {now_dt} THEN {expires_at}
                 ELSE \"community_limits\".\"expiresAt\"
               END
             WHERE \"community_limits\".\"expiresAt\" <= {now_dt}
                OR \"community_limits\".\"count\" < {max}
             RETURNING \"count\""
        )
        .select_one()
        .await?
    };

    Ok(row.is_some())
}

/// Deletes up to `limit` (clamped `1..=5000`) expired `community_limits` rows using the database's
/// authoritative clock on PostgreSQL (`clock_timestamp() AT TIME ZONE 'UTC'`) or `laravel::now()`
/// on SQLite.
///
/// Schedule this periodically (for example via `laravel::schedule`) to bound `community_limits`
/// table size under high-cardinality read/write traffic.
///
/// # Errors
///
/// Returns [`CommentsError::Database`] if deletion fails.
pub async fn prune_expired_limits(limit: i64) -> Result<u64, CommentsError> {
    let batch_limit = limit.clamp(1, MAX_LIMIT_PRUNE_BATCH);
    let conn = db::default_connection()?;

    let deleted = if conn.driver() == Driver::Postgres {
        db::query!(
            conn,
            "DELETE FROM \"community_limits\"
             WHERE \"key\" IN (
               SELECT \"key\" FROM \"community_limits\"
               WHERE \"expiresAt\" <= (clock_timestamp() AT TIME ZONE 'UTC')
               ORDER BY \"expiresAt\" ASC
               LIMIT {batch_limit}
             )"
        )
        .delete()
        .await?
    } else {
        let now_dt = utc_datetime(laravel::now().timestamp());
        db::query!(
            conn,
            "DELETE FROM \"community_limits\"
             WHERE \"key\" IN (
               SELECT \"key\" FROM \"community_limits\"
               WHERE \"expiresAt\" <= {now_dt}
               ORDER BY \"expiresAt\" ASC
               LIMIT {batch_limit}
             )"
        )
        .delete()
        .await?
    };

    Ok(deleted)
}

/// Full SQL-backed comments, reactions, moderation, and rate-limiting service compatible with
/// Prisma PostgreSQL tables (`comment_threads`, `comments`, `comment_reactions`,
/// `comment_reports`, `community_limits`, and `users`) as well as SQLite for fast testing.
#[derive(Debug, Clone)]
pub struct CommentsService {
    config: CommentsConfig,
}

impl CommentsService {
    /// Creates a new [`CommentsService`] from `config`.
    ///
    /// Prefer [`Self::try_new`] when constructing from untrusted or environment-supplied settings
    /// so invalid bounds fail closed immediately.
    #[must_use]
    pub fn new(config: CommentsConfig) -> Self {
        Self { config }
    }

    /// Validates `config` and constructs a new [`CommentsService`].
    ///
    /// # Errors
    ///
    /// Returns [`CommentsError::InvalidConfig`] if any limit or threshold is out of bounds.
    pub fn try_new(config: CommentsConfig) -> Result<Self, CommentsError> {
        config.validate()?;
        Ok(Self { config })
    }

    /// Returns the active [`CommentsConfig`].
    #[must_use]
    pub fn config(&self) -> &CommentsConfig {
        &self.config
    }

    /// Creates the five comment tables (`comment_threads`, `comments`, `comment_reactions`,
    /// `comment_reports`, `community_limits`) and their indexes if they do not already exist.
    ///
    /// Uses exact Prisma camelCase quoted column names (`"articleId"`, `"userId"`, `"parentId"`,
    /// `"bodyHash"`, `"createdAt"`, `"updatedAt"`, `"commentId"`, `"expiresAt"`) so greenfield apps
    /// and integration tests match existing Prisma PostgreSQL databases 1-to-1 without colliding
    /// with existing Prisma migrations.
    ///
    /// # Errors
    ///
    /// Returns [`CommentsError::Database`] if DDL execution fails.
    pub async fn create_schema_if_not_exists(&self) -> Result<(), CommentsError> {
        run_tx(async move |tx| {
            let is_pg = tx.driver() == Driver::Postgres;

            let statements: &[&str] = if is_pg {
                &[
                    r#"CREATE TABLE IF NOT EXISTS "comment_threads" (
                        "articleId" TEXT NOT NULL PRIMARY KEY,
                        "closed" BOOLEAN NOT NULL DEFAULT false
                    )"#,
                    r#"CREATE TABLE IF NOT EXISTS "comments" (
                        "id" TEXT NOT NULL PRIMARY KEY,
                        "articleId" TEXT NOT NULL REFERENCES "comment_threads"("articleId") ON DELETE CASCADE ON UPDATE CASCADE,
                        "userId" TEXT REFERENCES "users"("id") ON DELETE SET NULL ON UPDATE CASCADE,
                        "parentId" TEXT REFERENCES "comments"("id") ON DELETE RESTRICT ON UPDATE CASCADE,
                        "body" TEXT NOT NULL CHECK (length("body") <= 2000),
                        "bodyHash" TEXT NOT NULL,
                        "state" TEXT NOT NULL DEFAULT 'visible' CHECK ("state" IN ('visible', 'hidden', 'deleted')),
                        "createdAt" TIMESTAMP(3) NOT NULL DEFAULT (CURRENT_TIMESTAMP AT TIME ZONE 'UTC'),
                        "updatedAt" TIMESTAMP(3) NOT NULL
                    )"#,
                    r#"CREATE INDEX IF NOT EXISTS "comments_articleId_parentId_createdAt_id_idx"
                       ON "comments"("articleId", "parentId", "createdAt", "id")"#,
                    r#"CREATE INDEX IF NOT EXISTS "comments_userId_bodyHash_createdAt_idx"
                       ON "comments"("userId", "bodyHash", "createdAt")"#,
                    r#"CREATE TABLE IF NOT EXISTS "comment_reactions" (
                        "commentId" TEXT NOT NULL REFERENCES "comments"("id") ON DELETE CASCADE ON UPDATE CASCADE,
                        "userId" TEXT NOT NULL REFERENCES "users"("id") ON DELETE CASCADE ON UPDATE CASCADE,
                        "emoji" TEXT NOT NULL CHECK (length("emoji") BETWEEN 1 AND 24),
                        PRIMARY KEY ("commentId", "userId")
                    )"#,
                    r#"CREATE INDEX IF NOT EXISTS "comment_reactions_userId_idx"
                       ON "comment_reactions"("userId")"#,
                    r#"CREATE TABLE IF NOT EXISTS "comment_reports" (
                        "id" TEXT NOT NULL PRIMARY KEY,
                        "commentId" TEXT NOT NULL REFERENCES "comments"("id") ON DELETE CASCADE ON UPDATE CASCADE,
                        "userId" TEXT NOT NULL REFERENCES "users"("id") ON DELETE CASCADE ON UPDATE CASCADE,
                        "reason" TEXT NOT NULL,
                        "createdAt" TIMESTAMP(3) NOT NULL DEFAULT (CURRENT_TIMESTAMP AT TIME ZONE 'UTC')
                    )"#,
                    r#"CREATE UNIQUE INDEX IF NOT EXISTS "comment_reports_commentId_userId_key"
                       ON "comment_reports"("commentId", "userId")"#,
                    r#"CREATE INDEX IF NOT EXISTS "comment_reports_createdAt_id_idx"
                       ON "comment_reports"("createdAt", "id")"#,
                    r#"CREATE TABLE IF NOT EXISTS "community_limits" (
                        "key" TEXT NOT NULL PRIMARY KEY,
                        "count" INTEGER NOT NULL,
                        "expiresAt" TIMESTAMP(3) NOT NULL
                    )"#,
                    r#"CREATE INDEX IF NOT EXISTS "community_limits_expiresAt_idx"
                       ON "community_limits"("expiresAt")"#,
                ]
            } else {
                &[
                    r#"CREATE TABLE IF NOT EXISTS "comment_threads" (
                        "articleId" TEXT NOT NULL PRIMARY KEY,
                        "closed" BOOLEAN NOT NULL DEFAULT 0
                    )"#,
                    r#"CREATE TABLE IF NOT EXISTS "comments" (
                        "id" TEXT NOT NULL PRIMARY KEY,
                        "articleId" TEXT NOT NULL REFERENCES "comment_threads"("articleId") ON DELETE CASCADE ON UPDATE CASCADE,
                        "userId" TEXT REFERENCES "users"("id") ON DELETE SET NULL ON UPDATE CASCADE,
                        "parentId" TEXT REFERENCES "comments"("id") ON DELETE RESTRICT ON UPDATE CASCADE,
                        "body" TEXT NOT NULL CHECK (length("body") <= 2000),
                        "bodyHash" TEXT NOT NULL,
                        "state" TEXT NOT NULL DEFAULT 'visible' CHECK ("state" IN ('visible', 'hidden', 'deleted')),
                        "createdAt" TEXT NOT NULL,
                        "updatedAt" TEXT NOT NULL
                    )"#,
                    r#"CREATE INDEX IF NOT EXISTS "comments_articleId_parentId_createdAt_id_idx"
                       ON "comments"("articleId", "parentId", "createdAt", "id")"#,
                    r#"CREATE INDEX IF NOT EXISTS "comments_userId_bodyHash_createdAt_idx"
                       ON "comments"("userId", "bodyHash", "createdAt")"#,
                    r#"CREATE TABLE IF NOT EXISTS "comment_reactions" (
                        "commentId" TEXT NOT NULL REFERENCES "comments"("id") ON DELETE CASCADE ON UPDATE CASCADE,
                        "userId" TEXT NOT NULL REFERENCES "users"("id") ON DELETE CASCADE ON UPDATE CASCADE,
                        "emoji" TEXT NOT NULL CHECK (length("emoji") BETWEEN 1 AND 24),
                        PRIMARY KEY ("commentId", "userId")
                    )"#,
                    r#"CREATE INDEX IF NOT EXISTS "comment_reactions_userId_idx"
                       ON "comment_reactions"("userId")"#,
                    r#"CREATE TABLE IF NOT EXISTS "comment_reports" (
                        "id" TEXT NOT NULL PRIMARY KEY,
                        "commentId" TEXT NOT NULL REFERENCES "comments"("id") ON DELETE CASCADE ON UPDATE CASCADE,
                        "userId" TEXT NOT NULL REFERENCES "users"("id") ON DELETE CASCADE ON UPDATE CASCADE,
                        "reason" TEXT NOT NULL,
                        "createdAt" TEXT NOT NULL
                    )"#,
                    r#"CREATE UNIQUE INDEX IF NOT EXISTS "comment_reports_commentId_userId_key"
                       ON "comment_reports"("commentId", "userId")"#,
                    r#"CREATE INDEX IF NOT EXISTS "comment_reports_createdAt_id_idx"
                       ON "comment_reports"("createdAt", "id")"#,
                    r#"CREATE TABLE IF NOT EXISTS "community_limits" (
                        "key" TEXT NOT NULL PRIMARY KEY,
                        "count" INTEGER NOT NULL,
                        "expiresAt" TEXT NOT NULL
                    )"#,
                    r#"CREATE INDEX IF NOT EXISTS "community_limits_expiresAt_idx"
                       ON "community_limits"("expiresAt")"#,
                ]
            };

            for sql in statements {
                tx.query(*sql).statement().await?;
            }
            Ok(())
        })
        .await
    }

    /// Consumes one unit from the `community_limits` bucket `key` (delegates to [`consume_limit`]).
    ///
    /// # Errors
    ///
    /// Returns [`CommentsError::InvalidInput`] or [`CommentsError::Database`].
    pub async fn consume_limit(
        &self,
        key: &str,
        max: i32,
        window_secs: i64,
    ) -> Result<bool, CommentsError> {
        consume_limit(key, max, window_secs).await
    }

    /// Deletes up to `limit` (clamped `1..=5000`) expired `community_limits` rows (delegates to
    /// [`prune_expired_limits`]).
    ///
    /// # Errors
    ///
    /// Returns [`CommentsError::Database`] if deletion fails.
    pub async fn prune_expired_limits(&self, limit: i64) -> Result<u64, CommentsError> {
        prune_expired_limits(limit).await
    }

    async fn enforce_limit(
        &self,
        key: &str,
        max: i32,
        window_secs: i64,
    ) -> Result<(), CommentsError> {
        if !self.config.enforce_rate_limits {
            return Ok(());
        }
        if !consume_limit(key, max, window_secs).await? {
            return Err(CommentsError::RateLimited {
                key: key.to_owned(),
                limit: max,
                window_secs,
            });
        }
        Ok(())
    }

    async fn enforce_read_limits(&self, article_id: &str) -> Result<(), CommentsError> {
        self.enforce_limit(
            "comments:read",
            self.config.read_global_limit,
            self.config.read_window_secs,
        )
        .await?;
        let article_key = format!("comments:read:{article_id}");
        self.enforce_limit(
            &article_key,
            self.config.read_article_limit,
            self.config.read_window_secs,
        )
        .await
    }

    async fn enforce_write_limits(&self, actor_id: &str) -> Result<(), CommentsError> {
        let minute_key = format!("user:{actor_id}:minute");
        self.enforce_limit(&minute_key, self.config.write_minute_limit, MINUTE_SECS)
            .await?;
        let day_key = format!("user:{actor_id}:day");
        self.enforce_limit(&day_key, self.config.write_day_limit, DAY_SECS)
            .await
    }

    async fn enforce_reaction_limits(&self, actor_id: &str) -> Result<(), CommentsError> {
        let minute_key = format!("user:{actor_id}:reactions:minute");
        self.enforce_limit(&minute_key, self.config.reaction_minute_limit, MINUTE_SECS)
            .await?;
        let day_key = format!("user:{actor_id}:reactions:day");
        self.enforce_limit(&day_key, self.config.reaction_day_limit, DAY_SECS)
            .await
    }

    /// Lists cursor-paginated top-level comments for `article_id`, including reply counts,
    /// reaction summaries, author display info, and thread closure state.
    ///
    /// # Errors
    ///
    /// Returns [`CommentsError::InvalidInput`], [`CommentsError::RateLimited`], or
    /// [`CommentsError::Database`].
    pub async fn list_comments(
        &self,
        article_id: &str,
        cursor: Option<&CommentCursor>,
        viewer: Option<&CommentViewer>,
    ) -> Result<CommentPage, CommentsError> {
        let input = ListCommentsInput::top_level(article_id).with_cursor(cursor.cloned());
        self.list_comments_with(&input, viewer).await
    }

    /// Lists cursor-paginated direct replies to `parent_id` inside `article_id`, including each
    /// reply's nested reply count, reaction summary, and author info.
    ///
    /// # Errors
    ///
    /// Returns [`CommentsError::InvalidInput`], [`CommentsError::RateLimited`], or
    /// [`CommentsError::Database`].
    pub async fn list_replies(
        &self,
        article_id: &str,
        parent_id: &str,
        cursor: Option<&CommentCursor>,
        viewer: Option<&CommentViewer>,
    ) -> Result<CommentPage, CommentsError> {
        let input = ListCommentsInput::replies(article_id, parent_id).with_cursor(cursor.cloned());
        self.list_comments_with(&input, viewer).await
    }

    /// Lists cursor-paginated top-level comments or replies configured by [`ListCommentsInput`].
    ///
    /// # Errors
    ///
    /// Returns [`CommentsError::InvalidInput`], [`CommentsError::RateLimited`], or
    /// [`CommentsError::Database`].
    pub async fn list_comments_with(
        &self,
        input: &ListCommentsInput,
        viewer: Option<&CommentViewer>,
    ) -> Result<CommentPage, CommentsError> {
        let article_id = validate_identifier("articleId", &input.article_id)?;
        let parent_id = match &input.parent_id {
            Some(pid) => Some(validate_identifier("parentId", pid)?),
            None => None,
        };
        if let Some(cur) = &input.cursor {
            validate_identifier("cursor.id", &cur.id)?;
            validate_cursor_timestamp(cur.created_at)?;
        }

        // Rate limits run before any catalogue/thread/comment query.
        self.enforce_read_limits(&article_id).await?;

        let page_size = self.config.effective_page_size(input.page_size);
        let take = i64::from(page_size) + 1;
        let cursor = input.cursor.clone();
        let viewer_owned = viewer.cloned();

        run_tx(async move |tx| {
            if tx.driver() == Driver::Postgres {
                tx.query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ, READ ONLY")
                    .statement()
                    .await?;
            }

            let thread_row = db::query!(
                tx,
                "SELECT \"closed\" FROM \"comment_threads\" WHERE \"articleId\" = {article_id}"
            )
            .select_one()
            .await?;
            let closed = match thread_row {
                Some(row) => row.try_get::<bool>("closed")?,
                None => false,
            };

            let rows = match (&parent_id, &cursor) {
                (None, None) => {
                    db::query!(
                        tx,
                        "SELECT c.\"id\", c.\"articleId\", c.\"userId\", c.\"parentId\",
                                c.\"body\", c.\"state\", c.\"createdAt\", c.\"updatedAt\",
                                u.\"name\" AS \"userName\", u.\"image\" AS \"userImage\", u.\"isOwner\" AS \"userIsOwner\"
                         FROM \"comments\" c
                         LEFT JOIN \"users\" u ON u.\"id\" = c.\"userId\"
                         WHERE c.\"articleId\" = {article_id}
                           AND c.\"parentId\" IS NULL
                         ORDER BY c.\"createdAt\" ASC, c.\"id\" ASC
                         LIMIT {take}"
                    )
                    .select()
                    .await?
                }
                (None, Some(cur)) => {
                    let cursor_dt = utc_datetime(cur.created_at);
                    let cursor_id = cur.id.as_str();
                    db::query!(
                        tx,
                        "SELECT c.\"id\", c.\"articleId\", c.\"userId\", c.\"parentId\",
                                c.\"body\", c.\"state\", c.\"createdAt\", c.\"updatedAt\",
                                u.\"name\" AS \"userName\", u.\"image\" AS \"userImage\", u.\"isOwner\" AS \"userIsOwner\"
                         FROM \"comments\" c
                         LEFT JOIN \"users\" u ON u.\"id\" = c.\"userId\"
                         WHERE c.\"articleId\" = {article_id}
                           AND c.\"parentId\" IS NULL
                           AND (c.\"createdAt\" > {cursor_dt} OR (c.\"createdAt\" = {cursor_dt} AND c.\"id\" > {cursor_id}))
                         ORDER BY c.\"createdAt\" ASC, c.\"id\" ASC
                         LIMIT {take}"
                    )
                    .select()
                    .await?
                }
                (Some(pid), None) => {
                    db::query!(
                        tx,
                        "SELECT c.\"id\", c.\"articleId\", c.\"userId\", c.\"parentId\",
                                c.\"body\", c.\"state\", c.\"createdAt\", c.\"updatedAt\",
                                u.\"name\" AS \"userName\", u.\"image\" AS \"userImage\", u.\"isOwner\" AS \"userIsOwner\"
                         FROM \"comments\" c
                         LEFT JOIN \"users\" u ON u.\"id\" = c.\"userId\"
                         WHERE c.\"articleId\" = {article_id}
                           AND c.\"parentId\" = {pid}
                         ORDER BY c.\"createdAt\" ASC, c.\"id\" ASC
                         LIMIT {take}"
                    )
                    .select()
                    .await?
                }
                (Some(pid), Some(cur)) => {
                    let cursor_dt = utc_datetime(cur.created_at);
                    let cursor_id = cur.id.as_str();
                    db::query!(
                        tx,
                        "SELECT c.\"id\", c.\"articleId\", c.\"userId\", c.\"parentId\",
                                c.\"body\", c.\"state\", c.\"createdAt\", c.\"updatedAt\",
                                u.\"name\" AS \"userName\", u.\"image\" AS \"userImage\", u.\"isOwner\" AS \"userIsOwner\"
                         FROM \"comments\" c
                         LEFT JOIN \"users\" u ON u.\"id\" = c.\"userId\"
                         WHERE c.\"articleId\" = {article_id}
                           AND c.\"parentId\" = {pid}
                           AND (c.\"createdAt\" > {cursor_dt} OR (c.\"createdAt\" = {cursor_dt} AND c.\"id\" > {cursor_id}))
                         ORDER BY c.\"createdAt\" ASC, c.\"id\" ASC
                         LIMIT {take}"
                    )
                    .select()
                    .await?
                }
            };

            let page_limit = page_size as usize;
            let has_more = rows.len() > page_limit;
            let page_rows = &rows[..rows.len().min(page_limit)];

            struct RawListedRow {
                id: String,
                article_id: String,
                user_id: Option<String>,
                parent_id: Option<String>,
                body: String,
                state: CommentState,
                created_at: Timestamp,
                updated_at: Timestamp,
                user_name: Option<String>,
                user_image: Option<String>,
                user_is_owner: bool,
            }

            let mut parsed = Vec::with_capacity(page_rows.len());
            for row in page_rows {
                let state_str: String = row.try_get("state")?;
                let state = CommentState::from_str_db(&state_str)?;
                parsed.push(RawListedRow {
                    id: row.try_get("id")?,
                    article_id: row.try_get("articleId")?,
                    user_id: row.try_get("userId")?,
                    parent_id: row.try_get("parentId")?,
                    body: row.try_get("body")?,
                    state,
                    created_at: row.try_get("createdAt")?,
                    updated_at: row.try_get("updatedAt")?,
                    user_name: row.try_get("userName")?,
                    user_image: row.try_get("userImage")?,
                    user_is_owner: row.try_get::<Option<bool>>("userIsOwner")?.unwrap_or(false),
                });
            }

            let all_ids: Vec<String> = parsed.iter().map(|r| r.id.clone()).collect();
            let visible_ids: Vec<String> = parsed
                .iter()
                .filter(|r| r.state.is_visible())
                .map(|r| r.id.clone())
                .collect();

            let reply_counts = fetch_reply_counts_in_tx(tx, &article_id, &all_ids).await?;
            let mut reaction_map = fetch_reaction_summaries_in_tx(
                tx,
                &visible_ids,
                viewer_owned.as_ref().map(|v| v.id.as_str()),
            )
            .await?;

            let viewer_ref = viewer_owned.as_ref();
            let items: Vec<CommentItem> = parsed
                .into_iter()
                .map(|row| {
                    let visible = row.state.is_visible();
                    let exposed_user_id = match (viewer_ref, row.user_id) {
                        (Some(v), Some(uid)) if v.is_admin() || v.id == uid => Some(uid),
                        _ => None,
                    };
                    let summary = if visible {
                        reaction_map.remove(&row.id).unwrap_or_default()
                    } else {
                        ReactionSummary::default()
                    };
                    let reply_count = reply_counts.get(&row.id).copied().unwrap_or(0);
                    CommentItem {
                        id: row.id,
                        article_id: row.article_id,
                        parent_id: row.parent_id,
                        user_id: exposed_user_id,
                        name: if visible {
                            Some(
                                row.user_name
                                    .unwrap_or_else(|| DELETED_ACCOUNT_NAME.to_owned()),
                            )
                        } else {
                            None
                        },
                        author_image: if visible { row.user_image } else { None },
                        author: visible && row.user_is_owner,
                        body: if visible { row.body } else { String::new() },
                        state: row.state,
                        created_at: row.created_at,
                        updated_at: row.updated_at,
                        reply_count,
                        reactions: summary.reactions,
                        my_reaction: summary.my_reaction,
                    }
                })
                .collect();

            let next_cursor = if has_more {
                items
                    .last()
                    .map(|last| CommentCursor::new(last.created_at, last.id.clone()))
            } else {
                None
            };
            let next_cursor_token = next_cursor.as_ref().map(encode_cursor);

            Ok(CommentPage {
                items,
                closed,
                next_cursor,
                next_cursor_token,
            })
        })
        .await
    }

    /// Creates a new top-level comment or reply.
    ///
    /// Enforces:
    /// - Body validation (trimmed `1..=max_body_chars`, no disallowed control chars, `<= max_links`)
    /// - Per-user write rate limits (`user:{actor}:minute` and `user:{actor}:day`) committed even
    ///   when transactional guards reject the write
    /// - Verified, non-banned actor check
    /// - Closed thread guard
    /// - Duplicate `bodyHash` guard within `duplicate_window_secs`
    /// - Reply target validation (same article, visible parent, optional `max_reply_depth` cap)
    ///
    /// # Errors
    ///
    /// Returns [`CommentsError::InvalidInput`], [`CommentsError::RateLimited`],
    /// [`CommentsError::Unauthorized`], [`CommentsError::ThreadClosed`],
    /// [`CommentsError::DuplicateComment`], or [`CommentsError::Database`].
    pub async fn create_comment(
        &self,
        actor_id: &str,
        input: &CreateCommentInput,
    ) -> Result<CommentRecord, CommentsError> {
        let actor_id = validate_identifier("actorId", actor_id)?;
        let article_id = validate_identifier("articleId", &input.article_id)?;
        let parent_id = match &input.parent_id {
            Some(pid) => Some(validate_identifier("parentId", pid)?),
            None => None,
        };
        let effective_max_body_chars = self.config.max_body_chars.clamp(1, DEFAULT_MAX_BODY_CHARS);
        let body = validate_comment_body_with_limits(
            &input.body,
            effective_max_body_chars,
            self.config.max_links,
        )?;
        let body_hash = compute_body_hash(&body);

        // Rate limit budget is committed before the transaction so rejected writes still count.
        self.enforce_write_limits(&actor_id).await?;

        let duplicate_window_secs = self.config.duplicate_window_secs;
        let max_reply_depth = self.config.max_reply_depth;

        run_tx(async move |tx| {
            ensure_and_lock_thread(tx, &article_id).await?;
            lock_user_row(tx, &actor_id).await?;
            let actor = fetch_user_in_tx(tx, &actor_id).await?;
            assert_actor(actor.as_ref())?;

            if fetch_thread_closed_in_tx(tx, &article_id).await? {
                return Err(CommentsError::ThreadClosed);
            }

            let now = truncate_to_millis(laravel::now().timestamp());
            let now_dt = utc_datetime(now);

            if duplicate_window_secs > 0 {
                let cutoff = now
                    .checked_sub(SignedDuration::from_secs(duplicate_window_secs))
                    .unwrap_or(now);
                let cutoff_dt = utc_datetime(cutoff);
                let dup = db::query!(
                    tx,
                    "SELECT \"id\" FROM \"comments\"
                     WHERE \"userId\" = {actor_id}
                       AND \"bodyHash\" = {body_hash}
                       AND \"createdAt\" > {cutoff_dt}
                     LIMIT 1"
                )
                .select_one()
                .await?;
                if dup.is_some() {
                    return Err(CommentsError::DuplicateComment);
                }
            }

            if let Some(pid) = &parent_id {
                validate_reply_parent_in_tx(tx, &article_id, pid, max_reply_depth).await?;
            }

            let id = laravel::str::uuid().to_string();
            let state = CommentState::Visible;
            let state_str = state.as_str();

            db::query!(
                tx,
                "INSERT INTO \"comments\"
                    (\"id\", \"articleId\", \"userId\", \"parentId\", \"body\", \"bodyHash\", \"state\", \"createdAt\", \"updatedAt\")
                 VALUES
                    ({id}, {article_id}, {actor_id}, {parent_id}, {body}, {body_hash}, {state_str}, {now_dt}, {now_dt})"
            )
            .insert()
            .await?;

            Ok(CommentRecord {
                id,
                article_id,
                user_id: Some(actor_id),
                parent_id,
                body,
                body_hash,
                state,
                created_at: now,
                updated_at: now,
            })
        })
        .await
    }

    /// Edits an existing visible comment (author-only).
    ///
    /// Rejects edits from non-authors (including admins), edits on hidden/deleted comments, edits
    /// on closed threads, and edits that duplicate another recent comment by the same user.
    ///
    /// # Errors
    ///
    /// Returns [`CommentsError::InvalidInput`], [`CommentsError::RateLimited`],
    /// [`CommentsError::Unauthorized`], [`CommentsError::ThreadClosed`],
    /// [`CommentsError::NotFound`], [`CommentsError::Forbidden`],
    /// [`CommentsError::DuplicateComment`], or [`CommentsError::Database`].
    pub async fn edit_comment(
        &self,
        actor_id: &str,
        input: &EditCommentInput,
    ) -> Result<CommentRecord, CommentsError> {
        let actor_id = validate_identifier("actorId", actor_id)?;
        let article_id = validate_identifier("articleId", &input.article_id)?;
        let comment_id = validate_identifier("commentId", &input.comment_id)?;
        let effective_max_body_chars = self.config.max_body_chars.clamp(1, DEFAULT_MAX_BODY_CHARS);
        let body = validate_comment_body_with_limits(
            &input.body,
            effective_max_body_chars,
            self.config.max_links,
        )?;
        let body_hash = compute_body_hash(&body);

        self.enforce_write_limits(&actor_id).await?;

        let duplicate_window_secs = self.config.duplicate_window_secs;

        run_tx(async move |tx| {
            lock_existing_thread_row(tx, &article_id).await?;
            lock_user_row(tx, &actor_id).await?;
            let actor = fetch_user_in_tx(tx, &actor_id).await?;
            assert_actor(actor.as_ref())?;

            let Some(closed) = try_fetch_thread_closed_in_tx(tx, &article_id).await? else {
                return Err(CommentsError::NotFound("Comment thread not found.".into()));
            };
            if closed {
                return Err(CommentsError::ThreadClosed);
            }

            lock_comment_row(tx, &comment_id).await?;
            let Some(existing) = fetch_comment_in_tx(tx, &comment_id).await? else {
                return Err(CommentsError::NotFound("Comment not found.".into()));
            };
            if existing.article_id != article_id {
                return Err(CommentsError::NotFound("Comment not found.".into()));
            }

            assert_owner(&actor_id, existing.user_id.as_deref())?;
            if !existing.state.is_visible() {
                return Err(CommentsError::Forbidden(
                    "Only visible comments can be edited.".into(),
                ));
            }

            let now = truncate_to_millis(laravel::now().timestamp());
            let now_dt = utc_datetime(now);

            if duplicate_window_secs > 0 {
                let cutoff = now
                    .checked_sub(SignedDuration::from_secs(duplicate_window_secs))
                    .unwrap_or(now);
                let cutoff_dt = utc_datetime(cutoff);
                let dup = db::query!(
                    tx,
                    "SELECT \"id\" FROM \"comments\"
                     WHERE \"userId\" = {actor_id}
                       AND \"bodyHash\" = {body_hash}
                       AND \"createdAt\" > {cutoff_dt}
                       AND \"id\" <> {comment_id}
                     LIMIT 1"
                )
                .select_one()
                .await?;
                if dup.is_some() {
                    return Err(CommentsError::DuplicateComment);
                }
            }

            db::query!(
                tx,
                "UPDATE \"comments\"
                 SET \"body\" = {body}, \"bodyHash\" = {body_hash}, \"updatedAt\" = {now_dt}
                 WHERE \"id\" = {comment_id}"
            )
            .update()
            .await?;

            Ok(CommentRecord {
                body,
                body_hash,
                updated_at: now,
                ..existing
            })
        })
        .await
    }

    /// Soft-deletes a comment (`state = 'deleted'`), permitted for the comment's author or an admin.
    ///
    /// Preserves reply topology while permanently erasing `body`, `bodyHash`, `userId`, reports,
    /// and reactions on the comment.
    ///
    /// # Errors
    ///
    /// Returns [`CommentsError::InvalidInput`], [`CommentsError::RateLimited`],
    /// [`CommentsError::Unauthorized`], [`CommentsError::NotFound`], [`CommentsError::Forbidden`],
    /// or [`CommentsError::Database`].
    pub async fn delete_comment(
        &self,
        actor_id: &str,
        article_id: &str,
        comment_id: &str,
    ) -> Result<CommentRecord, CommentsError> {
        let actor_id = validate_identifier("actorId", actor_id)?;
        let article_id = validate_identifier("articleId", article_id)?;
        let comment_id = validate_identifier("commentId", comment_id)?;

        self.enforce_write_limits(&actor_id).await?;

        run_tx(async move |tx| {
            lock_existing_thread_row(tx, &article_id).await?;
            lock_user_row(tx, &actor_id).await?;
            let actor = fetch_user_in_tx(tx, &actor_id).await?;
            let actor = assert_actor(actor.as_ref())?;

            lock_comment_row(tx, &comment_id).await?;
            let Some(existing) = fetch_comment_in_tx(tx, &comment_id).await? else {
                return Err(CommentsError::NotFound("Comment not found.".into()));
            };
            if existing.article_id != article_id {
                return Err(CommentsError::NotFound("Comment not found.".into()));
            }

            if !actor.is_admin() {
                assert_owner(&actor_id, existing.user_id.as_deref())?;
            }

            let now = truncate_to_millis(laravel::now().timestamp());
            let now_dt = utc_datetime(now);

            db::query!(
                tx,
                "UPDATE \"comments\"
                 SET \"body\" = '', \"bodyHash\" = '', \"userId\" = NULL, \"state\" = 'deleted', \"updatedAt\" = {now_dt}
                 WHERE \"id\" = {comment_id}"
            )
            .update()
            .await?;

            db::query!(
                tx,
                "DELETE FROM \"comment_reports\" WHERE \"commentId\" = {comment_id}"
            )
            .delete()
            .await?;

            db::query!(
                tx,
                "DELETE FROM \"comment_reactions\" WHERE \"commentId\" = {comment_id}"
            )
            .delete()
            .await?;

            Ok(CommentRecord {
                user_id: None,
                body: String::new(),
                body_hash: String::new(),
                state: CommentState::Deleted,
                updated_at: now,
                ..existing
            })
        })
        .await
    }

    /// Toggles `emoji` as the actor's single reaction on a visible comment:
    /// - If the actor already reacted with the same `emoji`, removes their reaction (allowed even
    ///   when the thread is closed).
    /// - Otherwise sets or switches the actor's reaction to `emoji` (requires an open thread).
    ///
    /// Returns the updated [`ReactionSummary`] for the comment.
    ///
    /// # Errors
    ///
    /// Returns [`CommentsError::InvalidInput`], [`CommentsError::RateLimited`],
    /// [`CommentsError::Unauthorized`], [`CommentsError::NotFound`],
    /// [`CommentsError::ThreadClosed`], or [`CommentsError::Database`].
    pub async fn toggle_reaction(
        &self,
        actor_id: &str,
        article_id: &str,
        comment_id: &str,
        emoji: &str,
    ) -> Result<ReactionSummary, CommentsError> {
        let actor_id = validate_identifier("actorId", actor_id)?;
        let article_id = validate_identifier("articleId", article_id)?;
        let comment_id = validate_identifier("commentId", comment_id)?;
        let validated_emoji = ReactionEmoji::parse(emoji)?.into_inner();

        self.enforce_reaction_limits(&actor_id).await?;

        run_tx(async move |tx| {
            lock_existing_thread_row(tx, &article_id).await?;
            lock_user_row(tx, &actor_id).await?;
            let actor = fetch_user_in_tx(tx, &actor_id).await?;
            assert_actor(actor.as_ref())?;

            lock_comment_row(tx, &comment_id).await?;
            let Some(comment) = fetch_comment_in_tx(tx, &comment_id).await? else {
                return Err(CommentsError::NotFound("Comment not found.".into()));
            };
            if comment.article_id != article_id || !comment.state.is_visible() {
                return Err(CommentsError::NotFound("Comment not found.".into()));
            }

            let closed = try_fetch_thread_closed_in_tx(tx, &article_id)
                .await?
                .unwrap_or(false);

            let current = db::query!(
                tx,
                "SELECT \"emoji\" FROM \"comment_reactions\"
                 WHERE \"commentId\" = {comment_id} AND \"userId\" = {actor_id}"
            )
            .select_one()
            .await?;
            let current_emoji: Option<String> = match current {
                Some(row) => Some(row.try_get("emoji")?),
                None => None,
            };

            if current_emoji.as_deref() == Some(validated_emoji.as_str()) {
                db::query!(
                    tx,
                    "DELETE FROM \"comment_reactions\"
                     WHERE \"commentId\" = {comment_id} AND \"userId\" = {actor_id}"
                )
                .delete()
                .await?;
            } else {
                if closed {
                    return Err(CommentsError::ThreadClosed);
                }
                db::query!(
                    tx,
                    "INSERT INTO \"comment_reactions\" (\"commentId\", \"userId\", \"emoji\")
                     VALUES ({comment_id}, {actor_id}, {validated_emoji})
                     ON CONFLICT (\"commentId\", \"userId\") DO UPDATE SET \"emoji\" = EXCLUDED.\"emoji\""
                )
                .insert()
                .await?;
            }

            fetch_single_reaction_summary_in_tx(tx, &comment_id, &actor_id).await
        })
        .await
    }

    /// Explicitly sets (`Some(emoji)`) or clears (`None`) the actor's single reaction on a visible
    /// comment (exact counterpart to `community.react`).
    ///
    /// Clearing a reaction (`None`) is permitted even on a closed thread; setting a reaction on a
    /// closed thread returns [`CommentsError::ThreadClosed`].
    ///
    /// # Errors
    ///
    /// Returns [`CommentsError::InvalidInput`], [`CommentsError::RateLimited`],
    /// [`CommentsError::Unauthorized`], [`CommentsError::NotFound`],
    /// [`CommentsError::ThreadClosed`], or [`CommentsError::Database`].
    pub async fn set_reaction(
        &self,
        actor_id: &str,
        article_id: &str,
        comment_id: &str,
        emoji: Option<&str>,
    ) -> Result<ReactionSummary, CommentsError> {
        let actor_id = validate_identifier("actorId", actor_id)?;
        let article_id = validate_identifier("articleId", article_id)?;
        let comment_id = validate_identifier("commentId", comment_id)?;
        let validated_emoji = match emoji {
            Some(raw) => Some(ReactionEmoji::parse(raw)?.into_inner()),
            None => None,
        };

        self.enforce_reaction_limits(&actor_id).await?;

        run_tx(async move |tx| {
            lock_existing_thread_row(tx, &article_id).await?;
            lock_user_row(tx, &actor_id).await?;
            let actor = fetch_user_in_tx(tx, &actor_id).await?;
            assert_actor(actor.as_ref())?;

            lock_comment_row(tx, &comment_id).await?;
            let Some(comment) = fetch_comment_in_tx(tx, &comment_id).await? else {
                return Err(CommentsError::NotFound("Comment not found.".into()));
            };
            if comment.article_id != article_id || !comment.state.is_visible() {
                return Err(CommentsError::NotFound("Comment not found.".into()));
            }

            let closed = try_fetch_thread_closed_in_tx(tx, &article_id)
                .await?
                .unwrap_or(false);

            match validated_emoji {
                Some(emoji_val) => {
                    if closed {
                        return Err(CommentsError::ThreadClosed);
                    }
                    db::query!(
                        tx,
                        "INSERT INTO \"comment_reactions\" (\"commentId\", \"userId\", \"emoji\")
                         VALUES ({comment_id}, {actor_id}, {emoji_val})
                         ON CONFLICT (\"commentId\", \"userId\") DO UPDATE SET \"emoji\" = EXCLUDED.\"emoji\""
                    )
                    .insert()
                    .await?;
                }
                None => {
                    db::query!(
                        tx,
                        "DELETE FROM \"comment_reactions\"
                         WHERE \"commentId\" = {comment_id} AND \"userId\" = {actor_id}"
                    )
                    .delete()
                    .await?;
                }
            }

            fetch_single_reaction_summary_in_tx(tx, &comment_id, &actor_id).await
        })
        .await
    }

    /// Reports a visible comment for moderator review.
    ///
    /// Enforces uniqueness per `(commentId, userId)`: reporting the same comment twice by the same
    /// user is idempotent and returns the existing report with `created = false`.
    ///
    /// # Errors
    ///
    /// Returns [`CommentsError::InvalidInput`], [`CommentsError::RateLimited`],
    /// [`CommentsError::Unauthorized`], [`CommentsError::NotFound`], or
    /// [`CommentsError::Database`].
    pub async fn report_comment(
        &self,
        actor_id: &str,
        input: &ReportCommentInput,
    ) -> Result<CommentReportRecord, CommentsError> {
        let actor_id = validate_identifier("actorId", actor_id)?;
        let article_id = validate_identifier("articleId", &input.article_id)?;
        let comment_id = validate_identifier("commentId", &input.comment_id)?;
        let reason =
            validate_report_reason_with_max(&input.reason, self.config.max_report_reason_chars)?;

        self.enforce_write_limits(&actor_id).await?;

        run_tx(async move |tx| {
            lock_existing_thread_row(tx, &article_id).await?;
            lock_user_row(tx, &actor_id).await?;
            let actor = fetch_user_in_tx(tx, &actor_id).await?;
            assert_actor(actor.as_ref())?;

            lock_comment_row(tx, &comment_id).await?;
            let Some(comment) = fetch_comment_in_tx(tx, &comment_id).await? else {
                return Err(CommentsError::NotFound("Comment not found.".into()));
            };
            if comment.article_id != article_id || !comment.state.is_visible() {
                return Err(CommentsError::NotFound("Comment not found.".into()));
            }

            let report_id = laravel::str::uuid().to_string();
            let now = truncate_to_millis(laravel::now().timestamp());
            let now_dt = utc_datetime(now);

            let inserted = db::query!(
                tx,
                "INSERT INTO \"comment_reports\" (\"id\", \"commentId\", \"userId\", \"reason\", \"createdAt\")
                 VALUES ({report_id}, {comment_id}, {actor_id}, {reason}, {now_dt})
                 ON CONFLICT (\"commentId\", \"userId\") DO NOTHING"
            )
            .insert()
            .await?;

            let created = inserted.rows_affected() > 0;
            if created {
                return Ok(CommentReportRecord {
                    id: report_id,
                    comment_id,
                    user_id: actor_id,
                    reason,
                    created_at: now,
                    created: true,
                });
            }

            let existing = db::query!(
                tx,
                "SELECT \"id\", \"commentId\", \"userId\", \"reason\", \"createdAt\"
                 FROM \"comment_reports\"
                 WHERE \"commentId\" = {comment_id} AND \"userId\" = {actor_id}"
            )
            .select_one()
            .await?
            .ok_or(CommentsError::Database)?;

            Ok(CommentReportRecord {
                id: existing.try_get("id")?,
                comment_id: existing.try_get("commentId")?,
                user_id: existing.try_get("userId")?,
                reason: existing.try_get("reason")?,
                created_at: existing.try_get("createdAt")?,
                created: false,
            })
        })
        .await
    }

    /// Opens or closes an article's comment thread (admin-only).
    ///
    /// Creates the `comment_threads` row if it does not yet exist.
    ///
    /// # Errors
    ///
    /// Returns [`CommentsError::InvalidInput`], [`CommentsError::RateLimited`],
    /// [`CommentsError::Unauthorized`], [`CommentsError::Forbidden`], or
    /// [`CommentsError::Database`].
    pub async fn set_thread_closed(
        &self,
        actor_id: &str,
        article_id: &str,
        closed: bool,
    ) -> Result<CommentThread, CommentsError> {
        let actor_id = validate_identifier("actorId", actor_id)?;
        let article_id = validate_identifier("articleId", article_id)?;

        self.enforce_write_limits(&actor_id).await?;

        run_tx(async move |tx| {
            ensure_and_lock_thread(tx, &article_id).await?;
            lock_user_row(tx, &actor_id).await?;
            let actor = fetch_user_in_tx(tx, &actor_id).await?;
            let actor = assert_actor(actor.as_ref())?;
            assert_admin(&actor.role)?;

            db::query!(
                tx,
                "UPDATE \"comment_threads\" SET \"closed\" = {closed} WHERE \"articleId\" = {article_id}"
            )
            .update()
            .await?;

            Ok(CommentThread { article_id, closed })
        })
        .await
    }

    /// Lists cursor-paginated open moderation reports (admin-only), ordered ascending by
    /// `(createdAt, id)`.
    ///
    /// # Errors
    ///
    /// Returns [`CommentsError::InvalidInput`], [`CommentsError::Unauthorized`],
    /// [`CommentsError::Forbidden`], or [`CommentsError::Database`].
    pub async fn list_reports(
        &self,
        actor_id: &str,
        cursor: Option<&CommentCursor>,
    ) -> Result<CommentReportPage, CommentsError> {
        self.list_reports_with(actor_id, cursor, None).await
    }

    /// Lists cursor-paginated open moderation reports with an optional page-size override (admin-only).
    ///
    /// # Errors
    ///
    /// Returns [`CommentsError::InvalidInput`], [`CommentsError::Unauthorized`],
    /// [`CommentsError::Forbidden`], or [`CommentsError::Database`].
    pub async fn list_reports_with(
        &self,
        actor_id: &str,
        cursor: Option<&CommentCursor>,
        page_size: Option<u32>,
    ) -> Result<CommentReportPage, CommentsError> {
        let actor_id = validate_identifier("actorId", actor_id)?;
        if let Some(cur) = cursor {
            validate_identifier("cursor.id", &cur.id)?;
            validate_cursor_timestamp(cur.created_at)?;
        }

        let actor_row = db::query!(
            "SELECT \"id\", \"name\", \"image\", \"role\", \"banned\", \"emailVerified\", \"isOwner\"
             FROM \"users\" WHERE \"id\" = {actor_id}"
        )
        .select_one()
        .await?;
        let actor = match actor_row {
            Some(row) => Some(decode_user_row(&row)?),
            None => None,
        };
        let actor = assert_actor(actor.as_ref())?;
        assert_admin(&actor.role)?;

        let effective_size = self.config.effective_page_size(page_size);
        let take = i64::from(effective_size) + 1;

        let rows = match cursor {
            None => {
                db::query!(
                    "SELECT r.\"id\", r.\"commentId\", r.\"userId\" AS \"reporterId\",
                            r.\"reason\", r.\"createdAt\",
                            c.\"articleId\", c.\"body\", c.\"state\", c.\"userId\" AS \"commentUserId\"
                     FROM \"comment_reports\" r
                     INNER JOIN \"comments\" c ON c.\"id\" = r.\"commentId\"
                     ORDER BY r.\"createdAt\" ASC, r.\"id\" ASC
                     LIMIT {take}"
                )
                .select()
                .await?
            }
            Some(cur) => {
                let cursor_dt = utc_datetime(cur.created_at);
                let cursor_id = cur.id.as_str();
                db::query!(
                    "SELECT r.\"id\", r.\"commentId\", r.\"userId\" AS \"reporterId\",
                            r.\"reason\", r.\"createdAt\",
                            c.\"articleId\", c.\"body\", c.\"state\", c.\"userId\" AS \"commentUserId\"
                     FROM \"comment_reports\" r
                     INNER JOIN \"comments\" c ON c.\"id\" = r.\"commentId\"
                     WHERE r.\"createdAt\" > {cursor_dt}
                        OR (r.\"createdAt\" = {cursor_dt} AND r.\"id\" > {cursor_id})
                     ORDER BY r.\"createdAt\" ASC, r.\"id\" ASC
                     LIMIT {take}"
                )
                .select()
                .await?
            }
        };

        let page_limit = effective_size as usize;
        let has_more = rows.len() > page_limit;
        let page_rows = &rows[..rows.len().min(page_limit)];

        let mut items = Vec::with_capacity(page_rows.len());
        for row in page_rows {
            let state_str: String = row.try_get("state")?;
            let state = CommentState::from_str_db(&state_str)?;
            let comment_id: String = row.try_get("commentId")?;
            items.push(CommentReportItem {
                id: row.try_get("id")?,
                comment_id: comment_id.clone(),
                user_id: row.try_get("reporterId")?,
                reason: row.try_get("reason")?,
                created_at: row.try_get("createdAt")?,
                comment: ReportedCommentSnippet {
                    id: comment_id,
                    article_id: row.try_get("articleId")?,
                    body: row.try_get("body")?,
                    state,
                    user_id: row.try_get("commentUserId")?,
                },
            });
        }

        let next_cursor = if has_more {
            items
                .last()
                .map(|last| CommentCursor::new(last.created_at, last.id.clone()))
        } else {
            None
        };
        let next_cursor_token = next_cursor.as_ref().map(encode_cursor);

        Ok(CommentReportPage {
            items,
            next_cursor,
            next_cursor_token,
        })
    }

    /// Moderates a comment by hiding, restoring, or permanently deleting it (admin-only).
    ///
    /// Accepts either [`crate::ModerationAction`] (`Hide`, `Restore`, `Delete`) or [`CommentState`]
    /// directly.
    ///
    /// - Once a comment is in `deleted` state, further moderation is rejected (`Deletion is permanent.`).
    /// - Resolving a comment clears all pending `comment_reports` for that comment.
    /// - Hiding or deleting clears all `comment_reactions` on that comment so erased/hidden content
    ///   never retains reaction counts.
    /// - Deleting additionally clears `body`, `bodyHash`, and `userId`.
    ///
    /// # Errors
    ///
    /// Returns [`CommentsError::InvalidInput`], [`CommentsError::RateLimited`],
    /// [`CommentsError::Unauthorized`], [`CommentsError::Forbidden`],
    /// [`CommentsError::NotFound`], or [`CommentsError::Database`].
    pub async fn moderate_comment(
        &self,
        actor_id: &str,
        article_id: &str,
        comment_id: &str,
        action: impl Into<CommentState>,
    ) -> Result<CommentRecord, CommentsError> {
        let actor_id = validate_identifier("actorId", actor_id)?;
        let article_id = validate_identifier("articleId", article_id)?;
        let comment_id = validate_identifier("commentId", comment_id)?;
        let target_state = action.into();

        self.enforce_write_limits(&actor_id).await?;

        run_tx(async move |tx| {
            lock_existing_thread_row(tx, &article_id).await?;
            lock_user_row(tx, &actor_id).await?;
            let actor = fetch_user_in_tx(tx, &actor_id).await?;
            let actor = assert_actor(actor.as_ref())?;
            assert_admin(&actor.role)?;

            lock_comment_row(tx, &comment_id).await?;
            let Some(existing) = fetch_comment_in_tx(tx, &comment_id).await? else {
                return Err(CommentsError::NotFound("Comment not found.".into()));
            };
            if existing.article_id != article_id {
                return Err(CommentsError::NotFound("Comment not found.".into()));
            }
            if existing.state == CommentState::Deleted {
                return Err(CommentsError::InvalidInput(
                    "Deletion is permanent.".into(),
                ));
            }

            let now = truncate_to_millis(laravel::now().timestamp());
            let now_dt = utc_datetime(now);
            let state_str = target_state.as_str();

            let updated = if target_state == CommentState::Deleted {
                db::query!(
                    tx,
                    "UPDATE \"comments\"
                     SET \"state\" = 'deleted', \"body\" = '', \"bodyHash\" = '', \"userId\" = NULL, \"updatedAt\" = {now_dt}
                     WHERE \"id\" = {comment_id}"
                )
                .update()
                .await?;
                CommentRecord {
                    user_id: None,
                    body: String::new(),
                    body_hash: String::new(),
                    state: CommentState::Deleted,
                    updated_at: now,
                    ..existing
                }
            } else {
                db::query!(
                    tx,
                    "UPDATE \"comments\"
                     SET \"state\" = {state_str}, \"updatedAt\" = {now_dt}
                     WHERE \"id\" = {comment_id}"
                )
                .update()
                .await?;
                CommentRecord {
                    state: target_state,
                    updated_at: now,
                    ..existing
                }
            };

            db::query!(
                tx,
                "DELETE FROM \"comment_reports\" WHERE \"commentId\" = {comment_id}"
            )
            .delete()
            .await?;

            if !target_state.is_visible() {
                db::query!(
                    tx,
                    "DELETE FROM \"comment_reactions\" WHERE \"commentId\" = {comment_id}"
                )
                .delete()
                .await?;
            }

            Ok(updated)
        })
        .await
    }

    /// Bans or unbans a non-admin, non-owner user in `users` (admin-only).
    ///
    /// Locks actor and target user rows in deterministic sorted order on PostgreSQL to prevent
    /// deadlocks with concurrent account modifications.
    ///
    /// # Errors
    ///
    /// Returns [`CommentsError::InvalidInput`], [`CommentsError::RateLimited`],
    /// [`CommentsError::Unauthorized`], [`CommentsError::Forbidden`], or
    /// [`CommentsError::Database`].
    pub async fn set_user_banned(
        &self,
        actor_id: &str,
        target_user_id: &str,
        banned: bool,
    ) -> Result<(), CommentsError> {
        let actor_id = validate_identifier("actorId", actor_id)?;
        let target_user_id = validate_identifier("targetUserId", target_user_id)?;

        self.enforce_write_limits(&actor_id).await?;

        run_tx(async move |tx| {
            let mut lock_ids = vec![actor_id.clone(), target_user_id.clone()];
            lock_ids.sort();
            lock_ids.dedup();
            for uid in &lock_ids {
                lock_user_row(tx, uid).await?;
            }

            let actor = fetch_user_in_tx(tx, &actor_id).await?;
            let actor = assert_actor(actor.as_ref())?;
            assert_admin(&actor.role)?;

            let target = fetch_user_in_tx(tx, &target_user_id).await?;
            let Some(target) = target else {
                return Err(CommentsError::Forbidden(
                    "Target user cannot be moderated.".into(),
                ));
            };
            if target.is_owner || target.is_admin() {
                return Err(CommentsError::Forbidden(
                    "Cannot ban an administrator or owner.".into(),
                ));
            }

            db::query!(
                tx,
                "UPDATE \"users\" SET \"banned\" = {banned} WHERE \"id\" = {target_user_id}"
            )
            .update()
            .await?;

            Ok(())
        })
        .await
    }
}

impl CommentState {
    fn from_str_db(raw: &str) -> Result<Self, CommentsError> {
        raw.parse::<Self>().map_err(|_| {
            tracing::error!(state = %raw, "Unknown comment state encountered in database");
            CommentsError::Database
        })
    }
}

fn decode_user_row(row: &Row) -> Result<CommentUser, CommentsError> {
    Ok(CommentUser {
        id: row.try_get("id")?,
        name: row.try_get("name")?,
        image: row.try_get("image")?,
        role: row.try_get("role")?,
        banned: row.try_get("banned")?,
        email_verified: row.try_get("emailVerified")?,
        is_owner: row.try_get("isOwner")?,
    })
}

fn decode_comment_row(row: &Row) -> Result<CommentRecord, CommentsError> {
    let state_str: String = row.try_get("state")?;
    Ok(CommentRecord {
        id: row.try_get("id")?,
        article_id: row.try_get("articleId")?,
        user_id: row.try_get("userId")?,
        parent_id: row.try_get("parentId")?,
        body: row.try_get("body")?,
        body_hash: row.try_get("bodyHash")?,
        state: CommentState::from_str_db(&state_str)?,
        created_at: row.try_get("createdAt")?,
        updated_at: row.try_get("updatedAt")?,
    })
}

async fn ensure_and_lock_thread(
    tx: &mut Transaction<'_>,
    article_id: &str,
) -> Result<(), CommentsError> {
    db::query!(
        tx,
        "INSERT INTO \"comment_threads\" (\"articleId\", \"closed\")
         VALUES ({article_id}, false)
         ON CONFLICT (\"articleId\") DO NOTHING"
    )
    .insert()
    .await?;
    lock_existing_thread_row(tx, article_id).await
}

async fn lock_existing_thread_row(
    tx: &mut Transaction<'_>,
    article_id: &str,
) -> Result<(), CommentsError> {
    if tx.driver() != Driver::Sqlite {
        let _ = db::query!(
            tx,
            "SELECT \"articleId\" FROM \"comment_threads\" WHERE \"articleId\" = {article_id} FOR UPDATE"
        )
        .select_one()
        .await?;
    }
    Ok(())
}

async fn lock_user_row(tx: &mut Transaction<'_>, user_id: &str) -> Result<(), CommentsError> {
    if tx.driver() != Driver::Sqlite {
        let _ = db::query!(
            tx,
            "SELECT \"id\" FROM \"users\" WHERE \"id\" = {user_id} FOR UPDATE"
        )
        .select_one()
        .await?;
    }
    Ok(())
}

async fn lock_comment_row(
    tx: &mut Transaction<'_>,
    comment_id: &str,
) -> Result<(), CommentsError> {
    if tx.driver() != Driver::Sqlite {
        let _ = db::query!(
            tx,
            "SELECT \"id\" FROM \"comments\" WHERE \"id\" = {comment_id} FOR UPDATE"
        )
        .select_one()
        .await?;
    }
    Ok(())
}

async fn fetch_user_in_tx(
    tx: &mut Transaction<'_>,
    user_id: &str,
) -> Result<Option<CommentUser>, CommentsError> {
    let row = db::query!(
        tx,
        "SELECT \"id\", \"name\", \"image\", \"role\", \"banned\", \"emailVerified\", \"isOwner\"
         FROM \"users\" WHERE \"id\" = {user_id}"
    )
    .select_one()
    .await?;
    match row {
        Some(row) => Ok(Some(decode_user_row(&row)?)),
        None => Ok(None),
    }
}

async fn try_fetch_thread_closed_in_tx(
    tx: &mut Transaction<'_>,
    article_id: &str,
) -> Result<Option<bool>, CommentsError> {
    let row = db::query!(
        tx,
        "SELECT \"closed\" FROM \"comment_threads\" WHERE \"articleId\" = {article_id}"
    )
    .select_one()
    .await?;
    match row {
        Some(row) => Ok(Some(row.try_get("closed")?)),
        None => Ok(None),
    }
}

async fn fetch_thread_closed_in_tx(
    tx: &mut Transaction<'_>,
    article_id: &str,
) -> Result<bool, CommentsError> {
    try_fetch_thread_closed_in_tx(tx, article_id)
        .await?
        .ok_or(CommentsError::Database)
}

async fn fetch_comment_in_tx(
    tx: &mut Transaction<'_>,
    comment_id: &str,
) -> Result<Option<CommentRecord>, CommentsError> {
    let row = db::query!(
        tx,
        "SELECT \"id\", \"articleId\", \"userId\", \"parentId\", \"body\", \"bodyHash\", \"state\", \"createdAt\", \"updatedAt\"
         FROM \"comments\" WHERE \"id\" = {comment_id}"
    )
    .select_one()
    .await?;
    match row {
        Some(row) => Ok(Some(decode_comment_row(&row)?)),
        None => Ok(None),
    }
}

async fn validate_reply_parent_in_tx(
    tx: &mut Transaction<'_>,
    article_id: &str,
    parent_id: &str,
    max_reply_depth: Option<u32>,
) -> Result<(), CommentsError> {
    let row = db::query!(
        tx,
        "SELECT \"articleId\", \"parentId\", \"state\" FROM \"comments\" WHERE \"id\" = {parent_id}"
    )
    .select_one()
    .await?;

    let Some(row) = row else {
        return assert_reply_target(None, article_id, 0, max_reply_depth);
    };

    let parent_article_id: String = row.try_get("articleId")?;
    let mut next_ancestor: Option<String> = row.try_get("parentId")?;
    let state_str: String = row.try_get("state")?;
    let parent_state = CommentState::from_str_db(&state_str)?;

    // Fast path: verify article & visibility first before walking ancestors.
    assert_reply_target(
        Some((&parent_article_id, parent_state)),
        article_id,
        0,
        None,
    )?;

    let Some(limit) = max_reply_depth else {
        return Ok(());
    };

    const MAX_ANCESTOR_CTE_BATCH: u32 = 1024;

    let mut parent_depth: u32 = 0;
    let mut visited = HashSet::new();
    visited.insert(parent_id.to_owned());

    while let Some(start_id) = next_ancestor {
        if parent_depth.saturating_add(1) >= limit {
            return assert_reply_target(
                Some((&parent_article_id, parent_state)),
                article_id,
                parent_depth.saturating_add(1),
                Some(limit),
            );
        }

        let max_steps = i64::from(limit.saturating_sub(parent_depth).saturating_sub(1).min(MAX_ANCESTOR_CTE_BATCH));
        let rows = db::query!(
            tx,
            "WITH RECURSIVE ancestors(\"id\", \"parentId\", \"depth\") AS (
                 SELECT \"id\", \"parentId\", 1
                 FROM \"comments\"
                 WHERE \"id\" = {start_id}
                 UNION ALL
                 SELECT c.\"id\", c.\"parentId\", a.\"depth\" + 1
                 FROM \"comments\" c
                 INNER JOIN ancestors a ON c.\"id\" = a.\"parentId\"
                 WHERE a.\"parentId\" IS NOT NULL AND a.\"depth\" < {max_steps}
             )
             SELECT \"id\", \"parentId\"
             FROM ancestors
             ORDER BY \"depth\" ASC"
        )
        .select()
        .await?;

        if rows.is_empty() {
            parent_depth = parent_depth.saturating_add(1);
            if !visited.insert(start_id) {
                return Err(CommentsError::InvalidInput(
                    "Invalid reply ancestry cycle detected.".into(),
                ));
            }
            break;
        }

        let mut trailing_parent: Option<String> = None;
        for anc_row in rows {
            let anc_id: String = anc_row.try_get("id")?;
            let anc_parent: Option<String> = anc_row.try_get("parentId")?;
            parent_depth = parent_depth.saturating_add(1);
            if parent_depth.saturating_add(1) > limit {
                return assert_reply_target(
                    Some((&parent_article_id, parent_state)),
                    article_id,
                    parent_depth,
                    Some(limit),
                );
            }
            if !visited.insert(anc_id) {
                return Err(CommentsError::InvalidInput(
                    "Invalid reply ancestry cycle detected.".into(),
                ));
            }
            trailing_parent = anc_parent;
        }
        next_ancestor = trailing_parent;
    }

    assert_reply_target(
        Some((&parent_article_id, parent_state)),
        article_id,
        parent_depth,
        Some(limit),
    )
}

async fn fetch_reply_counts_in_tx(
    tx: &mut Transaction<'_>,
    article_id: &str,
    ids: &[String],
) -> Result<HashMap<String, i64>, CommentsError> {
    if ids.is_empty() {
        return Ok(HashMap::new());
    }
    let rows = db::query!(
        tx,
        "SELECT \"parentId\", COUNT(*) AS \"cnt\"
         FROM \"comments\"
         WHERE \"articleId\" = {article_id}
           AND \"parentId\" IN ({...ids})
         GROUP BY \"parentId\""
    )
    .select()
    .await?;

    let mut map = HashMap::with_capacity(rows.len());
    for row in rows {
        let parent_id: String = row.try_get("parentId")?;
        let count: i64 = row.try_get("cnt")?;
        map.insert(parent_id, count);
    }
    Ok(map)
}

async fn fetch_reaction_summaries_in_tx(
    tx: &mut Transaction<'_>,
    ids: &[String],
    viewer_id: Option<&str>,
) -> Result<HashMap<String, ReactionSummary>, CommentsError> {
    let mut map: HashMap<String, ReactionSummary> = ids
        .iter()
        .map(|id| (id.clone(), ReactionSummary::default()))
        .collect();
    if ids.is_empty() {
        return Ok(map);
    }

    if let Some(vid) = viewer_id {
        let rows = db::query!(
            tx,
            "SELECT \"commentId\", \"emoji\", COUNT(*) AS \"cnt\",
                    COUNT(CASE WHEN \"userId\" = {vid} THEN 1 END) AS \"mine\"
             FROM \"comment_reactions\"
             WHERE \"commentId\" IN ({...ids})
             GROUP BY \"commentId\", \"emoji\""
        )
        .select()
        .await?;

        for row in rows {
            let comment_id: String = row.try_get("commentId")?;
            let emoji: String = row.try_get("emoji")?;
            let count: i64 = row.try_get("cnt")?;
            let mine: i64 = row.try_get("mine")?;
            if let Some(summary) = map.get_mut(&comment_id) {
                if mine > 0 {
                    summary.my_reaction = Some(emoji.clone());
                }
                summary.reactions.push(ReactionCount { emoji, count });
            }
        }
    } else {
        let count_rows = db::query!(
            tx,
            "SELECT \"commentId\", \"emoji\", COUNT(*) AS \"cnt\"
             FROM \"comment_reactions\"
             WHERE \"commentId\" IN ({...ids})
             GROUP BY \"commentId\", \"emoji\""
        )
        .select()
        .await?;

        for row in count_rows {
            let comment_id: String = row.try_get("commentId")?;
            let emoji: String = row.try_get("emoji")?;
            let count: i64 = row.try_get("cnt")?;
            if let Some(summary) = map.get_mut(&comment_id) {
                summary.reactions.push(ReactionCount { emoji, count });
            }
        }
    }

    for summary in map.values_mut() {
        summary
            .reactions
            .sort_unstable_by(|a, b| a.emoji.cmp(&b.emoji));
    }

    Ok(map)
}

async fn fetch_single_reaction_summary_in_tx(
    tx: &mut Transaction<'_>,
    comment_id: &str,
    viewer_id: &str,
) -> Result<ReactionSummary, CommentsError> {
    let rows = db::query!(
        tx,
        "SELECT \"emoji\", COUNT(*) AS \"cnt\",
                COUNT(CASE WHEN \"userId\" = {viewer_id} THEN 1 END) AS \"mine\"
         FROM \"comment_reactions\"
         WHERE \"commentId\" = {comment_id}
         GROUP BY \"emoji\""
    )
    .select()
    .await?;

    let mut reactions = Vec::with_capacity(rows.len());
    let mut my_reaction = None;
    for row in rows {
        let emoji: String = row.try_get("emoji")?;
        let count: i64 = row.try_get("cnt")?;
        let mine: i64 = row.try_get("mine")?;
        if mine > 0 {
            my_reaction = Some(emoji.clone());
        }
        reactions.push(ReactionCount { emoji, count });
    }
    reactions.sort_unstable_by(|a, b| a.emoji.cmp(&b.emoji));

    Ok(ReactionSummary {
        reactions,
        my_reaction,
    })
}
