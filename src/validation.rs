use std::collections::BTreeMap;
use std::fmt;
use std::str::FromStr;
use std::sync::OnceLock;

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use laravel::time::Timestamp;
use laravel::time::tz::Offset;
use regex::Regex;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use sha2::{Digest, Sha256};
use unicode_segmentation::UnicodeSegmentation;

use crate::config::{DEFAULT_MAX_BODY_CHARS, DEFAULT_MAX_LINKS, DEFAULT_MAX_REPORT_REASON_CHARS};
use crate::error::CommentsError;
use crate::models::{CommentCursor, CommentState, CommentUser, ReactionCount, ReactionSummary};

/// Maximum length of an emoji reaction string (in both Unicode scalar values and UTF-16 code units),
/// matching both `comment_reactions_emoji_length` (`length(emoji) BETWEEN 1 AND 24`) and Zod `.max(24)`.
pub const MAX_REACTION_EMOJI_LEN: usize = 24;

/// Maximum accepted byte length for an encoded base64url cursor token.
pub const MAX_CURSOR_TOKEN_LEN: usize = 512;

/// Maximum accepted byte length for identifiers (`articleId`, `commentId`, `userId`).
pub const MAX_IDENTIFIER_LEN: usize = 128;

/// Built-in quick reaction preset (matching `packages/shared/src/reactions.ts`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QuickReaction {
    pub emoji: &'static str,
    pub label: &'static str,
}

/// Default quick reactions displayed in the reaction bar (10 presets matching `reactions.ts`).
pub const QUICK_REACTIONS: &[QuickReaction] = &[
    QuickReaction {
        emoji: "❤️",
        label: "Love",
    },
    QuickReaction {
        emoji: "👍",
        label: "Like",
    },
    QuickReaction {
        emoji: "😂",
        label: "Funny",
    },
    QuickReaction {
        emoji: "🔥",
        label: "Fire",
    },
    QuickReaction {
        emoji: "🎉",
        label: "Celebrate",
    },
    QuickReaction {
        emoji: "👏",
        label: "Applause",
    },
    QuickReaction {
        emoji: "🤯",
        label: "Mind blown",
    },
    QuickReaction {
        emoji: "👀",
        label: "Interesting",
    },
    QuickReaction {
        emoji: "🚀",
        label: "Ship it",
    },
    QuickReaction {
        emoji: "💯",
        label: "One hundred",
    },
];

fn link_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)https?://(?:www\.)?|www\.")
            .expect("link detection regex is statically valid")
    })
}

fn contains_emoji_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"[\p{Extended_Pictographic}\p{Regional_Indicator}\u{20E3}]")
            .expect("emoji detection regex is statically valid")
    })
}

fn contains_disallowed_control_chars(value: &str) -> bool {
    value
        .chars()
        .any(|c| c.is_control() && !matches!(c, '\t' | '\n' | '\r'))
}

/// Validates a non-empty identifier (`articleId`, `commentId`, `userId`).
///
/// # Errors
///
/// Returns [`CommentsError::InvalidInput`] if empty, longer than 128 bytes, untrimmed, or
/// containing control characters.
pub(crate) fn validate_identifier(field: &str, value: &str) -> Result<String, CommentsError> {
    if value.is_empty() || value.len() > MAX_IDENTIFIER_LEN {
        return Err(CommentsError::InvalidInput(format!(
            "{field} must be 1..={MAX_IDENTIFIER_LEN} bytes."
        )));
    }
    if value.trim() != value || value.chars().any(char::is_control) {
        return Err(CommentsError::InvalidInput(format!(
            "{field} must not contain leading/trailing whitespace or control characters."
        )));
    }
    Ok(value.to_owned())
}

/// Counts case-insensitive link occurrences (`http://`, `https://`, `www.`) in `body`, counting
/// `https://www.example.com` as a single link.
#[must_use]
pub fn count_links(body: &str) -> usize {
    link_regex().find_iter(body).count()
}

/// Validates and trims a comment body using the default policy:
/// - Trimmed length in `1..=2000` Unicode scalar values
/// - Rejects control characters except horizontal tab (`\t`), line feed (`\n`), and carriage return (`\r`)
/// - At most 2 link occurrences (`http://`, `https://`, `www.`)
///
/// # Errors
///
/// Returns [`CommentsError::InvalidInput`] if any validation rule fails.
pub fn validate_comment_body(raw: &str) -> Result<String, CommentsError> {
    validate_comment_body_with_limits(raw, DEFAULT_MAX_BODY_CHARS, DEFAULT_MAX_LINKS)
}

/// Validates and trims a comment body with custom character and link limits.
///
/// # Errors
///
/// Returns [`CommentsError::InvalidInput`] if any validation rule fails.
pub fn validate_comment_body_with_limits(
    raw: &str,
    max_chars: usize,
    max_links: usize,
) -> Result<String, CommentsError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(CommentsError::InvalidInput(
            "Comment body cannot be empty.".into(),
        ));
    }
    let char_count = trimmed.chars().count();
    if char_count > max_chars {
        return Err(CommentsError::InvalidInput(format!(
            "Comment body must be at most {max_chars} characters."
        )));
    }
    if contains_disallowed_control_chars(trimmed) {
        return Err(CommentsError::InvalidInput(
            "Comment body contains invalid control characters.".into(),
        ));
    }
    if count_links(trimmed) > max_links {
        return Err(CommentsError::InvalidInput(format!(
            "Comment body may contain at most {max_links} links."
        )));
    }
    Ok(trimmed.to_owned())
}

/// Validates and trims a moderation report reason (`1..=500` chars, no disallowed control chars).
///
/// # Errors
///
/// Returns [`CommentsError::InvalidInput`] if empty, too long, or containing control characters.
pub fn validate_report_reason(raw: &str) -> Result<String, CommentsError> {
    validate_report_reason_with_max(raw, DEFAULT_MAX_REPORT_REASON_CHARS)
}

/// Validates and trims a moderation report reason with a custom maximum character count.
///
/// # Errors
///
/// Returns [`CommentsError::InvalidInput`] if empty, too long, or containing control characters.
pub fn validate_report_reason_with_max(
    raw: &str,
    max_chars: usize,
) -> Result<String, CommentsError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(CommentsError::InvalidInput(
            "Report reason cannot be empty.".into(),
        ));
    }
    if trimmed.chars().count() > max_chars {
        return Err(CommentsError::InvalidInput(format!(
            "Report reason must be at most {max_chars} characters."
        )));
    }
    if contains_disallowed_control_chars(trimmed) {
        return Err(CommentsError::InvalidInput(
            "Report reason contains invalid control characters.".into(),
        ));
    }
    Ok(trimmed.to_owned())
}

/// Computes the normalized SHA-256 hex digest of a comment body for duplicate detection.
///
/// Normalizes whitespace by collapsing all whitespace runs into a single ASCII space and
/// lowercasing, matching `createHash('sha256').update(body.toLowerCase().replace(/\s+/g, ' ')).digest('hex')`
/// for trimmed comment bodies.
#[must_use]
pub fn compute_body_hash(body: &str) -> String {
    let normalized = body
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase();
    hex::encode(Sha256::digest(normalized.as_bytes()))
}

/// A validated single-grapheme emoji reaction (matching `packages/shared/src/reactions.ts`).
///
/// Accepts any single Unicode extended grapheme cluster (up to 24 characters / UTF-16 code units)
/// that contains an `Extended_Pictographic`, `Regional_Indicator`, or combining enclosing keycap
/// (`U+20E3`) code point — including all 10 [`QUICK_REACTIONS`], skin-tone variants, flags,
/// keycaps, and ZWJ emoji sequences.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ReactionEmoji(String);

impl ReactionEmoji {
    /// Parses and validates a reaction emoji string.
    ///
    /// # Errors
    ///
    /// Returns [`CommentsError::InvalidInput`] if `raw` is not a single valid emoji grapheme.
    pub fn parse(raw: &str) -> Result<Self, CommentsError> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err(CommentsError::InvalidInput("Choose one emoji.".into()));
        }
        if trimmed.chars().count() > MAX_REACTION_EMOJI_LEN
            || trimmed.encode_utf16().count() > MAX_REACTION_EMOJI_LEN
        {
            return Err(CommentsError::InvalidInput(format!(
                "Emoji must be at most {MAX_REACTION_EMOJI_LEN} characters."
            )));
        }
        if trimmed.chars().any(|c| c.is_control() || c.is_whitespace()) {
            return Err(CommentsError::InvalidInput("Choose one emoji.".into()));
        }
        let grapheme_count = UnicodeSegmentation::graphemes(trimmed, true).count();
        if grapheme_count != 1 || !contains_emoji_regex().is_match(trimmed) {
            return Err(CommentsError::InvalidInput("Choose one emoji.".into()));
        }
        Ok(Self(trimmed.to_owned()))
    }

    /// Returns the validated emoji as a string slice.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Consumes the wrapper and returns the inner `String`.
    #[must_use]
    pub fn into_inner(self) -> String {
        self.0
    }

    /// Returns `true` when this emoji is one of the 10 built-in [`QUICK_REACTIONS`].
    #[must_use]
    pub fn is_quick_reaction(&self) -> bool {
        QUICK_REACTIONS.iter().any(|item| item.emoji == self.0)
    }
}

impl AsRef<str> for ReactionEmoji {
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

impl fmt::Display for ReactionEmoji {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl FromStr for ReactionEmoji {
    type Err = CommentsError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::parse(value)
    }
}

impl TryFrom<&str> for ReactionEmoji {
    type Error = CommentsError;

    fn try_from(value: &str) -> Result<Self, Self::Error> {
        Self::parse(value)
    }
}

impl TryFrom<String> for ReactionEmoji {
    type Error = CommentsError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::parse(&value)
    }
}

impl Serialize for ReactionEmoji {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for ReactionEmoji {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        Self::parse(&raw).map_err(serde::de::Error::custom)
    }
}

/// Validates a reaction emoji string and returns a [`ReactionEmoji`].
///
/// # Errors
///
/// Returns [`CommentsError::InvalidInput`] if `raw` is not a single valid emoji grapheme.
pub fn validate_reaction_emoji(raw: &str) -> Result<ReactionEmoji, CommentsError> {
    ReactionEmoji::parse(raw)
}

/// Summarizes raw `(user_id, emoji)` reaction pairs for a single comment into sorted
/// [`ReactionCount`] entries plus the optional viewer's own reaction.
#[must_use]
pub fn summarize_reactions<'a>(
    rows: impl IntoIterator<Item = (&'a str, &'a str)>,
    viewer_id: Option<&str>,
) -> ReactionSummary {
    let mut counts: BTreeMap<&'a str, i64> = BTreeMap::new();
    let mut my_reaction: Option<String> = None;

    for (user_id, emoji) in rows {
        let entry = counts.entry(emoji).or_insert(0);
        *entry = entry.saturating_add(1);
        if viewer_id == Some(user_id) {
            my_reaction = Some(emoji.to_owned());
        }
    }

    let reactions = counts
        .into_iter()
        .filter(|(_, count)| *count > 0)
        .map(|(emoji, count)| ReactionCount {
            emoji: emoji.to_owned(),
            count,
        })
        .collect();

    ReactionSummary {
        reactions,
        my_reaction,
    }
}

/// Optimistically updates an existing reaction count list when a user changes their reaction from
/// `previous` to `next`, pruning emojis whose count reaches zero (matching `updateReactionCounts`
/// in `reactions.ts`).
#[must_use]
pub fn update_reaction_counts(
    counts: &[ReactionCount],
    previous: Option<&str>,
    next: Option<&str>,
) -> Vec<ReactionCount> {
    let mut map: BTreeMap<String, i64> = counts
        .iter()
        .map(|item| (item.emoji.clone(), item.count))
        .collect();

    if let Some(prev) = previous
        && let Some(entry) = map.get_mut(prev)
    {
        *entry = entry.saturating_sub(1).max(0);
    }
    if let Some(nxt) = next {
        let entry = map.entry(nxt.to_owned()).or_insert(0);
        *entry = entry.saturating_add(1);
    }

    map.into_iter()
        .filter(|(_, count)| *count > 0)
        .map(|(emoji, count)| ReactionCount { emoji, count })
        .collect()
}

/// Encodes a [`CommentCursor`] `(created_at, id)` as an opaque URL-safe base64 token.
#[must_use]
pub fn encode_cursor(cursor: &CommentCursor) -> String {
    let json = serde_json::to_vec(cursor).expect("CommentCursor serialization is infallible");
    URL_SAFE_NO_PAD.encode(json)
}

/// Validates that a pagination cursor timestamp falls within `1970-01-01..=9999-12-31` UTC and
/// uses exact millisecond precision, guaranteeing compatibility with PostgreSQL `TIMESTAMP(3)`
/// bounds, SQLite lexicographical ordering, and exact keyset pagination boundaries.
pub(crate) fn validate_cursor_timestamp(ts: Timestamp) -> Result<(), CommentsError> {
    let year = Offset::UTC.to_datetime(ts).year();
    if !(1970..=9999).contains(&year) {
        return Err(CommentsError::InvalidInput(
            "Invalid pagination cursor.".into(),
        ));
    }
    if ts.as_nanosecond().rem_euclid(1_000_000) != 0 {
        return Err(CommentsError::InvalidInput(
            "Pagination cursor must use millisecond precision.".into(),
        ));
    }
    Ok(())
}

/// Decodes an opaque URL-safe base64 cursor token back into a [`CommentCursor`].
///
/// # Errors
///
/// Returns [`CommentsError::InvalidInput`] if the token is empty, oversized, malformed base64url,
/// invalid JSON, or contains an invalid identifier or out-of-range timestamp.
pub fn decode_cursor(token: &str) -> Result<CommentCursor, CommentsError> {
    let trimmed = token.trim();
    if trimmed.is_empty() || trimmed.len() > MAX_CURSOR_TOKEN_LEN {
        return Err(CommentsError::InvalidInput(
            "Invalid pagination cursor.".into(),
        ));
    }
    let bytes = URL_SAFE_NO_PAD
        .decode(trimmed)
        .map_err(|_| CommentsError::InvalidInput("Invalid pagination cursor.".into()))?;
    let cursor: CommentCursor = serde_json::from_slice(&bytes)
        .map_err(|_| CommentsError::InvalidInput("Invalid pagination cursor.".into()))?;
    validate_identifier("cursor.id", &cursor.id)?;
    validate_cursor_timestamp(cursor.created_at)?;
    Ok(cursor)
}

/// Ensures the acting user exists, is not banned, and has a verified email address.
///
/// # Errors
///
/// Returns [`CommentsError::Unauthorized`] if any precondition fails.
pub fn assert_actor(user: Option<&CommentUser>) -> Result<&CommentUser, CommentsError> {
    let Some(user) = user else {
        return Err(CommentsError::Unauthorized(
            "Authentication required.".into(),
        ));
    };
    if user.banned {
        return Err(CommentsError::Unauthorized("Account is banned.".into()));
    }
    if !user.email_verified {
        return Err(CommentsError::Unauthorized(
            "Verified email address required.".into(),
        ));
    }
    Ok(user)
}

/// Ensures `actor_id` matches `owner_id`.
///
/// # Errors
///
/// Returns [`CommentsError::Forbidden`] if `owner_id` is `None` or does not match `actor_id`.
pub fn assert_owner(actor_id: &str, owner_id: Option<&str>) -> Result<(), CommentsError> {
    if owner_id != Some(actor_id) {
        return Err(CommentsError::Forbidden(
            "Only the comment author can perform this action.".into(),
        ));
    }
    Ok(())
}

/// Ensures `role` is `"admin"`.
///
/// # Errors
///
/// Returns [`CommentsError::Forbidden`] if `role != "admin"`.
pub fn assert_admin(role: &str) -> Result<(), CommentsError> {
    if role != "admin" {
        return Err(CommentsError::Forbidden(
            "Administrator privileges required.".into(),
        ));
    }
    Ok(())
}

/// Validates a reply target against same-article ownership, visibility, and optional depth limit.
///
/// `parent_depth` is `0` for a top-level comment, `1` for a direct reply to a top-level comment,
/// and so on. A new reply to `parent` will have depth `parent_depth + 1`.
///
/// # Errors
///
/// Returns [`CommentsError::InvalidInput`] if the parent is missing, belongs to another article,
/// is not visible, or exceeds `max_reply_depth`.
pub fn assert_reply_target(
    parent: Option<(&str, CommentState)>,
    article_id: &str,
    parent_depth: u32,
    max_reply_depth: Option<u32>,
) -> Result<(), CommentsError> {
    let Some((parent_article_id, parent_state)) = parent else {
        return Err(CommentsError::InvalidInput("Invalid reply target.".into()));
    };
    if parent_article_id != article_id || !parent_state.is_visible() {
        return Err(CommentsError::InvalidInput("Invalid reply target.".into()));
    }
    if let Some(limit) = max_reply_depth {
        let next_depth = parent_depth.saturating_add(1);
        if next_depth > limit {
            return Err(CommentsError::InvalidInput(format!(
                "Maximum reply depth of {limit} exceeded."
            )));
        }
    }
    Ok(())
}
