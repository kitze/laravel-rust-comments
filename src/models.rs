use std::fmt;
use std::str::FromStr;

use laravel::time::Timestamp;
use serde::{Deserialize, Serialize};

use crate::error::CommentsError;

/// Visibility lifecycle state of a comment stored in `comments.state`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CommentState {
    Visible,
    Hidden,
    Deleted,
}

impl CommentState {
    /// Returns the canonical database string (`"visible"`, `"hidden"`, or `"deleted"`).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Visible => "visible",
            Self::Hidden => "hidden",
            Self::Deleted => "deleted",
        }
    }

    /// Returns `true` when the comment is publicly visible.
    #[must_use]
    pub const fn is_visible(self) -> bool {
        matches!(self, Self::Visible)
    }
}

impl fmt::Display for CommentState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for CommentState {
    type Err = CommentsError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "visible" => Ok(Self::Visible),
            "hidden" => Ok(Self::Hidden),
            "deleted" => Ok(Self::Deleted),
            other => Err(CommentsError::InvalidInput(format!(
                "Invalid comment state `{other}`; expected visible, hidden, or deleted."
            ))),
        }
    }
}

/// Moderation action an admin can apply to a comment via [`crate::CommentsService::moderate_comment`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ModerationAction {
    /// Hide a comment from readers without erasing its stored text (reversible).
    Hide,
    /// Restore a previously hidden comment back to `visible`.
    Restore,
    /// Permanently soft-delete a comment, erasing body, hash, author reference, reports, and reactions.
    Delete,
}

impl ModerationAction {
    /// Maps this moderation action to the resulting [`CommentState`].
    #[must_use]
    pub const fn target_state(self) -> CommentState {
        match self {
            Self::Hide => CommentState::Hidden,
            Self::Restore => CommentState::Visible,
            Self::Delete => CommentState::Deleted,
        }
    }
}

impl From<ModerationAction> for CommentState {
    fn from(action: ModerationAction) -> Self {
        action.target_state()
    }
}

/// Viewer identity passed when listing comments so the service can project `myReaction` and
/// conditionally expose `userId` (only to the author themselves or an admin).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CommentViewer {
    pub id: String,
    pub role: String,
}

impl CommentViewer {
    /// Creates a standard non-admin viewer.
    #[must_use]
    pub fn user(id: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            role: "user".to_owned(),
        }
    }

    /// Creates an administrator viewer.
    #[must_use]
    pub fn admin(id: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            role: "admin".to_owned(),
        }
    }

    /// Returns `true` when this viewer holds the `"admin"` role.
    #[must_use]
    pub fn is_admin(&self) -> bool {
        self.role == "admin"
    }
}

/// Authoritative user snapshot read from `users` for access-control guards.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommentUser {
    pub id: String,
    pub name: String,
    pub image: Option<String>,
    pub role: String,
    pub banned: bool,
    pub email_verified: bool,
    pub is_owner: bool,
}

impl CommentUser {
    /// Returns `true` when this user holds the `"admin"` role.
    #[must_use]
    pub fn is_admin(&self) -> bool {
        self.role == "admin"
    }
}

/// Comment thread metadata from `comment_threads`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CommentThread {
    pub article_id: String,
    pub closed: bool,
}

/// Raw persisted comment record from `comments` returned by write operations.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CommentRecord {
    pub id: String,
    pub article_id: String,
    pub user_id: Option<String>,
    pub parent_id: Option<String>,
    pub body: String,
    pub body_hash: String,
    pub state: CommentState,
    pub created_at: Timestamp,
    pub updated_at: Timestamp,
}

/// Aggregated count for a single emoji reaction on a comment.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReactionCount {
    pub emoji: String,
    pub count: i64,
}

/// Reaction counts for a comment together with the current viewer's reaction (at most one per user).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReactionSummary {
    pub reactions: Vec<ReactionCount>,
    pub my_reaction: Option<String>,
}

/// Keyset pagination cursor ordered ascending by `(created_at, id)`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CommentCursor {
    pub created_at: Timestamp,
    pub id: String,
}

impl CommentCursor {
    /// Constructs a new cursor from `(created_at, id)`.
    #[must_use]
    pub fn new(created_at: Timestamp, id: impl Into<String>) -> Self {
        Self {
            created_at,
            id: id.into(),
        }
    }

    /// Encodes this cursor into an opaque URL-safe base64 token.
    #[must_use]
    pub fn encode(&self) -> String {
        crate::validation::encode_cursor(self)
    }

    /// Decodes an opaque URL-safe base64 cursor token back into a [`CommentCursor`].
    ///
    /// # Errors
    ///
    /// Returns [`CommentsError::InvalidInput`] if the token is malformed or contains invalid fields.
    pub fn decode(token: &str) -> Result<Self, CommentsError> {
        crate::validation::decode_cursor(token)
    }
}

/// Publicly projected comment item returned by `list_comments` and `list_replies`.
///
/// Moderated (`hidden` / `deleted`) comments automatically redact `body`, `name`, `author_image`,
/// `author`, `reactions`, and `my_reaction`. `user_id` is only populated when the viewer is the
/// author or an admin; private fields such as email are never exposed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CommentItem {
    pub id: String,
    pub article_id: String,
    pub parent_id: Option<String>,
    pub user_id: Option<String>,
    pub name: Option<String>,
    pub author_image: Option<String>,
    pub author: bool,
    pub body: String,
    pub state: CommentState,
    pub created_at: Timestamp,
    pub updated_at: Timestamp,
    pub reply_count: i64,
    pub reactions: Vec<ReactionCount>,
    pub my_reaction: Option<String>,
}

/// Paginated list of comments (or replies) together with thread closure state and next cursor.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CommentPage {
    pub items: Vec<CommentItem>,
    pub closed: bool,
    pub next_cursor: Option<CommentCursor>,
    pub next_cursor_token: Option<String>,
}

/// Result of reporting a comment via [`crate::CommentsService::report_comment`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CommentReportRecord {
    pub id: String,
    pub comment_id: String,
    pub user_id: String,
    pub reason: String,
    pub created_at: Timestamp,
    /// `true` when this call inserted a new report; `false` when the user had already reported this comment.
    pub created: bool,
}

/// Comment excerpt attached to each item in the admin moderation report queue.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReportedCommentSnippet {
    pub id: String,
    pub article_id: String,
    pub body: String,
    pub state: CommentState,
    pub user_id: Option<String>,
}

/// Single report row in the admin moderation report queue.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CommentReportItem {
    pub id: String,
    pub comment_id: String,
    pub user_id: String,
    pub reason: String,
    pub created_at: Timestamp,
    pub comment: ReportedCommentSnippet,
}

/// Paginated moderation report queue returned by [`crate::CommentsService::list_reports`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CommentReportPage {
    pub items: Vec<CommentReportItem>,
    pub next_cursor: Option<CommentCursor>,
    pub next_cursor_token: Option<String>,
}

/// Input parameters for listing comments or replies.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListCommentsInput {
    pub article_id: String,
    pub parent_id: Option<String>,
    pub cursor: Option<CommentCursor>,
    pub page_size: Option<u32>,
}

impl ListCommentsInput {
    /// Creates a top-level comment listing request for `article_id`.
    #[must_use]
    pub fn top_level(article_id: impl Into<String>) -> Self {
        Self {
            article_id: article_id.into(),
            parent_id: None,
            cursor: None,
            page_size: None,
        }
    }

    /// Creates a reply listing request for `parent_id` inside `article_id`.
    #[must_use]
    pub fn replies(article_id: impl Into<String>, parent_id: impl Into<String>) -> Self {
        Self {
            article_id: article_id.into(),
            parent_id: Some(parent_id.into()),
            cursor: None,
            page_size: None,
        }
    }

    /// Sets the pagination cursor.
    #[must_use]
    pub fn with_cursor(mut self, cursor: Option<CommentCursor>) -> Self {
        self.cursor = cursor;
        self
    }

    /// Overrides the configured page size (still clamped to `1..=MAX_PAGE_SIZE`).
    #[must_use]
    pub fn with_page_size(mut self, page_size: u32) -> Self {
        self.page_size = Some(page_size);
        self
    }
}

/// Input parameters for creating a top-level comment or reply.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreateCommentInput {
    pub article_id: String,
    pub parent_id: Option<String>,
    pub body: String,
}

impl CreateCommentInput {
    /// Creates a top-level comment request.
    #[must_use]
    pub fn new(article_id: impl Into<String>, body: impl Into<String>) -> Self {
        Self {
            article_id: article_id.into(),
            parent_id: None,
            body: body.into(),
        }
    }

    /// Creates a reply request targeting `parent_id`.
    #[must_use]
    pub fn reply(
        article_id: impl Into<String>,
        parent_id: impl Into<String>,
        body: impl Into<String>,
    ) -> Self {
        Self {
            article_id: article_id.into(),
            parent_id: Some(parent_id.into()),
            body: body.into(),
        }
    }
}

/// Input parameters for editing an existing comment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EditCommentInput {
    pub article_id: String,
    pub comment_id: String,
    pub body: String,
}

impl EditCommentInput {
    /// Creates a comment edit request.
    #[must_use]
    pub fn new(
        article_id: impl Into<String>,
        comment_id: impl Into<String>,
        body: impl Into<String>,
    ) -> Self {
        Self {
            article_id: article_id.into(),
            comment_id: comment_id.into(),
            body: body.into(),
        }
    }
}

/// Input parameters for reporting a visible comment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReportCommentInput {
    pub article_id: String,
    pub comment_id: String,
    pub reason: String,
}

impl ReportCommentInput {
    /// Creates a comment report request.
    #[must_use]
    pub fn new(
        article_id: impl Into<String>,
        comment_id: impl Into<String>,
        reason: impl Into<String>,
    ) -> Self {
        Self {
            article_id: article_id.into(),
            comment_id: comment_id.into(),
            reason: reason.into(),
        }
    }
}
