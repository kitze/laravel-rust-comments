use laravel::db;
use laravel::prelude::*;
use laravel::time::{Timestamp, ToSpan};
use laravel_rust_comments::{
    CommentCursor, CommentState, CommentUser, CommentViewer, CommentsConfig, CommentsError,
    CommentsService, CommentsServiceProvider, CreateCommentInput, EditCommentInput,
    ListCommentsInput, ModerationAction, QUICK_REACTIONS, ReactionCount, ReactionEmoji,
    ReportCommentInput, assert_actor, assert_admin, assert_owner, assert_reply_target,
    compute_body_hash, consume_limit, count_links, decode_cursor, encode_cursor,
    summarize_reactions, update_reaction_counts, validate_comment_body, validate_reaction_emoji,
    validate_report_reason,
};

const ARTICLE_A: &str = "11111111-1111-4111-8111-111111111111";
const ARTICLE_B: &str = "22222222-2222-4222-8222-222222222222";

fn build_app(extra_envs: &[(&str, &str)]) -> Application {
    let mut envs = vec![
        ("DB_CONNECTION", "sqlite"),
        ("DATABASE_URL", "sqlite::memory:"),
    ];
    envs.extend_from_slice(extra_envs);
    Application::configure()
        .for_testing(env!("CARGO_MANIFEST_DIR"))
        .with_envs(envs)
        .with_providers(|providers| {
            providers.add(CommentsServiceProvider);
        })
        .create()
}

fn create() -> Application {
    build_app(&[])
}

fn create_depth_1() -> Application {
    build_app(&[("COMMENTS_MAX_REPLY_DEPTH", "1")])
}

fn create_depth_2() -> Application {
    build_app(&[("COMMENTS_MAX_REPLY_DEPTH", "2")])
}

fn create_tight_limits() -> Application {
    build_app(&[
        ("COMMENTS_READ_GLOBAL_LIMIT", "4"),
        ("COMMENTS_READ_ARTICLE_LIMIT", "2"),
        ("COMMENTS_READ_WINDOW_SECS", "60"),
        ("COMMENTS_WRITE_MINUTE_LIMIT", "2"),
        ("COMMENTS_WRITE_DAY_LIMIT", "10"),
        ("COMMENTS_REACTION_MINUTE_LIMIT", "2"),
        ("COMMENTS_REACTION_DAY_LIMIT", "10"),
    ])
}

async fn setup_schema(service: &CommentsService) -> laravel::Result<()> {
    let conn = db::default_connection()?;
    conn.query(
        r#"CREATE TABLE IF NOT EXISTS "users" (
            "id" TEXT NOT NULL PRIMARY KEY,
            "name" TEXT NOT NULL,
            "email" TEXT NOT NULL UNIQUE,
            "emailVerified" BOOLEAN NOT NULL DEFAULT 0,
            "image" TEXT,
            "createdAt" TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP,
            "updatedAt" TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP,
            "role" TEXT NOT NULL DEFAULT 'user',
            "banned" BOOLEAN NOT NULL DEFAULT 0,
            "isOwner" BOOLEAN NOT NULL DEFAULT 0
        )"#,
    )
    .statement()
    .await?;
    service.create_schema_if_not_exists().await?;
    Ok(())
}

struct SeedUser<'a> {
    id: &'a str,
    name: &'a str,
    email: &'a str,
    role: &'a str,
    verified: bool,
    banned: bool,
    is_owner: bool,
    image: Option<&'a str>,
}

impl<'a> SeedUser<'a> {
    fn user(id: &'a str, name: &'a str, email: &'a str) -> Self {
        Self {
            id,
            name,
            email,
            role: "user",
            verified: true,
            banned: false,
            is_owner: false,
            image: None,
        }
    }

    fn admin(id: &'a str, name: &'a str, email: &'a str) -> Self {
        Self {
            role: "admin",
            is_owner: true,
            ..Self::user(id, name, email)
        }
    }
}

async fn seed_user(u: SeedUser<'_>) -> laravel::Result<()> {
    db::query!(
        "INSERT INTO \"users\" (\"id\", \"name\", \"email\", \"emailVerified\", \"image\", \"role\", \"banned\", \"isOwner\")
         VALUES ({u.id}, {u.name}, {u.email}, {u.verified}, {u.image}, {u.role}, {u.banned}, {u.is_owner})"
    )
    .insert()
    .await?;
    Ok(())
}

// =========================================================================
// Pure-Rust validation, hashing, reactions, cursor & policy guard unit tests
// =========================================================================

#[test]
fn validates_comment_body_length_control_chars_and_links() {
    assert_eq!(
        validate_comment_body("  hello world  ").unwrap(),
        "hello world"
    );
    // Tabs, LF, and CR are permitted; HTML is stored as plain text.
    assert_eq!(
        validate_comment_body("line1\n\tline2\r\n<script>alert(1)</script>").unwrap(),
        "line1\n\tline2\r\n<script>alert(1)</script>"
    );
    // Exact 2000-character boundary (including multi-byte Unicode chars).
    let exact_2000 = "é".repeat(2_000);
    assert_eq!(
        validate_comment_body(&exact_2000).unwrap().chars().count(),
        2_000
    );
    let too_long = "a".repeat(2_001);
    assert!(matches!(
        validate_comment_body(&too_long),
        Err(CommentsError::InvalidInput(_))
    ));

    // Empty / whitespace-only rejected.
    for empty in ["", "   ", "\t\n\r "] {
        assert!(matches!(
            validate_comment_body(empty),
            Err(CommentsError::InvalidInput(_))
        ));
    }

    // Control characters (NUL, BEL, DEL, C1) rejected.
    for bad in [
        "\u{0000}text",
        "hi\u{0007}there",
        "del\u{007f}char",
        "c1\u{0085}char",
    ] {
        assert!(matches!(
            validate_comment_body(bad),
            Err(CommentsError::InvalidInput(_))
        ));
    }

    // Link counting and max-2-links limit (case-insensitive http://, https://, www.).
    assert_eq!(count_links("Check https://a.dev and HTTP://b.dev"), 2);
    assert!(validate_comment_body("Check https://a.dev and http://b.dev").is_ok());
    assert_eq!(count_links("https://a http://b WWW.c"), 3);
    assert!(matches!(
        validate_comment_body("https://a http://b www.c"),
        Err(CommentsError::InvalidInput(_))
    ));

    // Report reason validation.
    assert_eq!(
        validate_report_reason("  spam link  ").unwrap(),
        "spam link"
    );
    assert!(validate_report_reason("   ").is_err());
    assert!(validate_report_reason(&"x".repeat(501)).is_err());
    assert!(validate_report_reason("bad\u{0000}reason").is_err());
}

#[test]
fn computes_normalized_sha256_body_hash() {
    let h1 = compute_body_hash("Hello   WORLD\n\t!");
    let h2 = compute_body_hash("hello world !");
    let h3 = compute_body_hash("  HELLO\r\nworld   !  ");
    assert_eq!(h1, h2);
    assert_eq!(h2, h3);
    assert_eq!(h1.len(), 64);
    assert!(h1.bytes().all(|b| b.is_ascii_hexdigit()));
    // Exact SHA-256 of "hello world".
    assert_eq!(
        compute_body_hash("  Hello   World  "),
        "b94d27b9934d3e08a52e52d7da7dabfac484efe37a5380ee9088f7ace2efcde9"
    );
}

#[test]
fn validates_reaction_emojis_and_quick_reactions() {
    assert_eq!(QUICK_REACTIONS.len(), 10);
    for quick in QUICK_REACTIONS {
        let parsed = ReactionEmoji::parse(quick.emoji)
            .unwrap_or_else(|e| panic!("quick reaction {} should parse: {e}", quick.emoji));
        assert!(parsed.is_quick_reaction());
        assert_eq!(parsed.as_str(), quick.emoji);
    }

    // Complex valid single-grapheme emojis: skin tone, ZWJ family, flag, keycap, trimmed whitespace.
    for valid in ["👍🏽", "👨‍👩‍👧‍👦", "🇺🇸", "1️⃣", "  🔥  "] {
        let parsed = validate_reaction_emoji(valid)
            .unwrap_or_else(|e| panic!("emoji `{valid}` should be valid: {e}"));
        assert_eq!(parsed.as_str(), valid.trim());
    }
    assert!(!ReactionEmoji::parse("🇺🇸").unwrap().is_quick_reaction());

    // Invalid: empty, plain ASCII/letters, multi-emoji, mixed text+emoji, over 24 chars.
    for invalid in [
        "",
        "   ",
        "a",
        "hello",
        "👍🔥",
        "a👍",
        "❤️!",
        "\u{0000}❤️",
        &"👍".repeat(25),
    ] {
        assert!(
            ReactionEmoji::parse(invalid).is_err(),
            "expected `{invalid}` to be rejected"
        );
    }

    // Serde round-trip validates on deserialize too.
    let json = serde_json::to_string(&ReactionEmoji::parse("🚀").unwrap()).unwrap();
    assert_eq!(json, "\"🚀\"");
    let decoded: ReactionEmoji = serde_json::from_str(&json).unwrap();
    assert_eq!(decoded.as_str(), "🚀");
    assert!(serde_json::from_str::<ReactionEmoji>("\"not-an-emoji\"").is_err());
}

#[test]
fn summarizes_and_updates_reaction_counts() {
    let summary = summarize_reactions(
        [("u1", "🚀"), ("u2", "❤️"), ("u3", "🚀"), ("u4", "👍")],
        Some("u3"),
    );
    assert_eq!(summary.my_reaction.as_deref(), Some("🚀"));
    assert_eq!(
        summary.reactions,
        vec![
            ReactionCount {
                emoji: "❤️".into(),
                count: 1
            },
            ReactionCount {
                emoji: "👍".into(),
                count: 1
            },
            ReactionCount {
                emoji: "🚀".into(),
                count: 2
            },
        ]
    );

    // Switching u3 from 🚀 to 🔥 decrements 🚀 and adds 🔥.
    let switched = update_reaction_counts(&summary.reactions, Some("🚀"), Some("🔥"));
    assert_eq!(
        switched,
        vec![
            ReactionCount {
                emoji: "❤️".into(),
                count: 1
            },
            ReactionCount {
                emoji: "👍".into(),
                count: 1
            },
            ReactionCount {
                emoji: "🔥".into(),
                count: 1
            },
            ReactionCount {
                emoji: "🚀".into(),
                count: 1
            },
        ]
    );

    // Removing the last ❤️ prunes it completely.
    let pruned = update_reaction_counts(&switched, Some("❤️"), None);
    assert!(!pruned.iter().any(|r| r.emoji == "❤️"));
}

#[test]
fn encodes_and_decodes_pagination_cursors() {
    let ts: Timestamp = "2026-12-05T20:15:30.123Z".parse().unwrap();
    let cursor = CommentCursor::new(ts, "1ae06646-3d74-4464-880c-d7c661ba4380");
    let token = encode_cursor(&cursor);
    assert!(!token.contains('='));
    assert!(!token.contains('+'));
    assert!(!token.contains('/'));

    let decoded = decode_cursor(&token).unwrap();
    assert_eq!(decoded, cursor);
    assert_eq!(CommentCursor::decode(&cursor.encode()).unwrap(), cursor);

    // Reject malformed, empty, oversized, and empty-id cursors.
    assert!(decode_cursor("").is_err());
    assert!(decode_cursor("not-valid-base64!!!").is_err());
    assert!(decode_cursor(&"a".repeat(600)).is_err());
    let empty_id_token = encode_cursor(&CommentCursor::new(ts, ""));
    assert!(decode_cursor(&empty_id_token).is_err());
}

#[test]
fn enforces_pure_policy_guards_and_config_validation() {
    let verified = CommentUser {
        id: "u1".into(),
        name: "Alice".into(),
        image: None,
        role: "user".into(),
        banned: false,
        email_verified: true,
        is_owner: false,
    };
    assert!(assert_actor(Some(&verified)).is_ok());
    assert!(matches!(
        assert_actor(None),
        Err(CommentsError::Unauthorized(_))
    ));
    assert!(matches!(
        assert_actor(Some(&CommentUser {
            banned: true,
            ..verified.clone()
        })),
        Err(CommentsError::Unauthorized(_))
    ));
    assert!(matches!(
        assert_actor(Some(&CommentUser {
            email_verified: false,
            ..verified
        })),
        Err(CommentsError::Unauthorized(_))
    ));

    assert!(assert_owner("u1", Some("u1")).is_ok());
    assert!(matches!(
        assert_owner("u1", Some("u2")),
        Err(CommentsError::Forbidden(_))
    ));
    assert!(matches!(
        assert_owner("u1", None),
        Err(CommentsError::Forbidden(_))
    ));

    assert!(assert_admin("admin").is_ok());
    assert!(matches!(
        assert_admin("user"),
        Err(CommentsError::Forbidden(_))
    ));

    assert!(
        assert_reply_target(Some((ARTICLE_A, CommentState::Visible)), ARTICLE_A, 0, None).is_ok()
    );
    assert!(
        assert_reply_target(Some((ARTICLE_A, CommentState::Visible)), ARTICLE_A, 5, None).is_ok()
    );
    assert!(
        assert_reply_target(
            Some((ARTICLE_A, CommentState::Visible)),
            ARTICLE_A,
            0,
            Some(1)
        )
        .is_ok()
    );
    assert!(
        assert_reply_target(
            Some((ARTICLE_A, CommentState::Visible)),
            ARTICLE_A,
            1,
            Some(1)
        )
        .is_err()
    );
    assert!(
        assert_reply_target(Some((ARTICLE_B, CommentState::Visible)), ARTICLE_A, 0, None).is_err()
    );
    assert!(
        assert_reply_target(Some((ARTICLE_A, CommentState::Hidden)), ARTICLE_A, 0, None).is_err()
    );
    assert!(assert_reply_target(None, ARTICLE_A, 0, None).is_err());

    let mut cfg = CommentsConfig::new();
    assert!(cfg.validate().is_ok());
    cfg.page_size = 0;
    assert!(matches!(
        cfg.validate(),
        Err(CommentsError::InvalidConfig(_))
    ));
}

// =========================================================================
// Full SQLite integration tests exercising CommentsService end-to-end
// =========================================================================

#[laravel::test(app = create)]
async fn creates_lists_paginates_edits_and_redacts_comments(
    app: Application,
) -> laravel::Result<()> {
    let service = app.resolve::<CommentsService>().await;
    setup_schema(&service).await?;

    seed_user(SeedUser {
        image: Some("https://cdn.example.com/kitze.png"),
        ..SeedUser::admin("owner-1", "Kitze", "owner@kitze.io")
    })
    .await?;
    seed_user(SeedUser::user("user-1", "Alice", "alice@example.com")).await?;
    seed_user(SeedUser {
        verified: false,
        ..SeedUser::user("user-unverified", "Unverified", "unv@example.com")
    })
    .await?;
    seed_user(SeedUser {
        banned: true,
        ..SeedUser::user("user-banned", "Banned", "banned@example.com")
    })
    .await?;

    // Unverified, banned, and missing actors are rejected.
    for bad_actor in ["user-unverified", "user-banned", "does-not-exist"] {
        let err = service
            .create_comment(bad_actor, &CreateCommentInput::new(ARTICLE_A, "hi"))
            .await
            .unwrap_err();
        assert!(matches!(err, CommentsError::Unauthorized(_)));
    }

    // Freeze clock to verify tie-breaking on identical timestamps + cursor pagination.
    let base: Timestamp = "2026-12-05T12:00:00.000Z".parse().unwrap();
    app.travel_to(base);

    let c1 = service
        .create_comment(
            "owner-1",
            &CreateCommentInput::new(ARTICLE_A, "  First post  "),
        )
        .await?;
    assert_eq!(c1.body, "First post");
    assert_eq!(c1.state, CommentState::Visible);

    // Duplicate normalized body by same user within 24h is rejected.
    let dup_err = service
        .create_comment(
            "owner-1",
            &CreateCommentInput::new(ARTICLE_A, "FIRST   post"),
        )
        .await
        .unwrap_err();
    assert!(matches!(dup_err, CommentsError::DuplicateComment));

    // Different user CAN post the exact same text.
    let c2 = service
        .create_comment(
            "user-1",
            &CreateCommentInput::new(ARTICLE_A, "FIRST   post"),
        )
        .await?;

    app.travel(1.seconds());
    let c3 = service
        .create_comment(
            "user-1",
            &CreateCommentInput::new(ARTICLE_A, "Third top-level"),
        )
        .await?;

    // Same user can post the earlier body again after 24h deduplication window expires.
    app.travel(25.hours());
    let c4 = service
        .create_comment("owner-1", &CreateCommentInput::new(ARTICLE_A, "First post"))
        .await?;

    // Nested replies under c1 (arbitrary depth allowed by default).
    let r1 = service
        .create_comment(
            "user-1",
            &CreateCommentInput::reply(ARTICLE_A, &c1.id, "Reply 1"),
        )
        .await?;
    let r2 = service
        .create_comment(
            "owner-1",
            &CreateCommentInput::reply(ARTICLE_A, &r1.id, "Nested reply 2"),
        )
        .await?;

    // Cross-article reply is rejected.
    let cross_err = service
        .create_comment(
            "user-1",
            &CreateCommentInput::reply(ARTICLE_B, &c1.id, "Wrong article"),
        )
        .await
        .unwrap_err();
    assert!(matches!(cross_err, CommentsError::InvalidInput(_)));

    // Reactions on c1.
    service
        .toggle_reaction("user-1", ARTICLE_A, &c1.id, "🔥")
        .await?;
    service
        .toggle_reaction("owner-1", ARTICLE_A, &c1.id, "🚀")
        .await?;

    // Paginate top-level comments with page_size = 2 across two pages.
    let page1 = service
        .list_comments_with(
            &ListCommentsInput::top_level(ARTICLE_A).with_page_size(2),
            None,
        )
        .await?;
    assert!(!page1.closed);
    assert_eq!(page1.items.len(), 2);
    assert!(page1.next_cursor.is_some());
    assert!(page1.next_cursor_token.is_some());

    // Anonymous viewer never sees userId or email!
    for item in &page1.items {
        assert!(item.user_id.is_none());
    }
    let serialized = serde_json::to_string(&page1)?;
    assert!(!serialized.contains("owner@kitze.io"));
    assert!(!serialized.contains("alice@example.com"));

    // Owner comment has author=true, reply_count=1, reactions populated.
    let owner_item = page1.items.iter().find(|i| i.id == c1.id).unwrap();
    assert!(owner_item.author);
    assert_eq!(owner_item.name.as_deref(), Some("Kitze"));
    assert_eq!(
        owner_item.author_image.as_deref(),
        Some("https://cdn.example.com/kitze.png")
    );
    assert_eq!(owner_item.reply_count, 1);
    assert_eq!(owner_item.reactions.len(), 2);
    assert!(owner_item.my_reaction.is_none());

    // Decode opaque cursor token for page 2.
    let token = page1.next_cursor_token.as_deref().unwrap();
    let decoded_cursor = CommentCursor::decode(token)?;
    let page2 = service
        .list_comments_with(
            &ListCommentsInput::top_level(ARTICLE_A)
                .with_page_size(2)
                .with_cursor(Some(decoded_cursor)),
            Some(&CommentViewer::user("user-1")),
        )
        .await?;
    assert_eq!(page2.items.len(), 2);
    assert!(page2.next_cursor.is_none());
    assert!(page2.next_cursor_token.is_none());

    // Viewer projection: user-1 sees own userId on c3, but NOT owner-1's userId on c4.
    let own_c3 = page2.items.iter().find(|i| i.id == c3.id).unwrap();
    assert_eq!(own_c3.user_id.as_deref(), Some("user-1"));
    let other_c4 = page2.items.iter().find(|i| i.id == c4.id).unwrap();
    assert!(other_c4.user_id.is_none());

    // Admin viewer sees everyone's userId.
    let admin_page = service
        .list_comments(ARTICLE_A, None, Some(&CommentViewer::admin("owner-1")))
        .await?;
    assert_eq!(admin_page.items.len(), 4);
    assert!(admin_page.items.iter().all(|i| i.user_id.is_some()));
    let admin_c1 = admin_page.items.iter().find(|i| i.id == c1.id).unwrap();
    assert_eq!(admin_c1.my_reaction.as_deref(), Some("🚀"));

    // List replies for c1 and nested replies for r1.
    let replies_c1 = service.list_replies(ARTICLE_A, &c1.id, None, None).await?;
    assert_eq!(replies_c1.items.len(), 1);
    assert_eq!(replies_c1.items[0].id, r1.id);
    assert_eq!(replies_c1.items[0].reply_count, 1);

    let replies_r1 = service.list_replies(ARTICLE_A, &r1.id, None, None).await?;
    assert_eq!(replies_r1.items.len(), 1);
    assert_eq!(replies_r1.items[0].id, r2.id);

    // Edit: author succeeds (including re-casing own comment without false self-duplicate).
    let edited = service
        .edit_comment(
            "user-1",
            &EditCommentInput::new(ARTICLE_A, &c2.id, "First post"),
        )
        .await?;
    assert_eq!(edited.body, "First post");

    // Edit: duplicating ANOTHER recent comment by same user (r1 "Reply 1" posted within 24h) fails.
    let edit_dup = service
        .edit_comment(
            "user-1",
            &EditCommentInput::new(ARTICLE_A, &c2.id, "reply   1"),
        )
        .await
        .unwrap_err();
    assert!(matches!(edit_dup, CommentsError::DuplicateComment));

    // Edit: non-author (even admin!) is forbidden.
    let admin_edit = service
        .edit_comment(
            "owner-1",
            &EditCommentInput::new(ARTICLE_A, &c2.id, "Hacked"),
        )
        .await
        .unwrap_err();
    assert!(matches!(admin_edit, CommentsError::Forbidden(_)));

    Ok(())
}

#[laravel::test(app = create_depth_1)]
async fn enforces_max_reply_depth_one(app: Application) -> laravel::Result<()> {
    let service = app.resolve::<CommentsService>().await;
    setup_schema(&service).await?;
    seed_user(SeedUser::user("u1", "Alice", "a@test.com")).await?;

    let top = service
        .create_comment("u1", &CreateCommentInput::new(ARTICLE_A, "Top"))
        .await?;
    let depth1 = service
        .create_comment(
            "u1",
            &CreateCommentInput::reply(ARTICLE_A, &top.id, "Depth 1"),
        )
        .await?;
    let depth2_err = service
        .create_comment(
            "u1",
            &CreateCommentInput::reply(ARTICLE_A, &depth1.id, "Depth 2 rejected"),
        )
        .await
        .unwrap_err();
    assert!(matches!(depth2_err, CommentsError::InvalidInput(_)));
    Ok(())
}

#[laravel::test(app = create_depth_2)]
async fn enforces_max_reply_depth_two(app: Application) -> laravel::Result<()> {
    let service = app.resolve::<CommentsService>().await;
    setup_schema(&service).await?;
    seed_user(SeedUser::user("u1", "Alice", "a@test.com")).await?;

    let top = service
        .create_comment("u1", &CreateCommentInput::new(ARTICLE_A, "Top"))
        .await?;
    let d1 = service
        .create_comment(
            "u1",
            &CreateCommentInput::reply(ARTICLE_A, &top.id, "Depth 1"),
        )
        .await?;
    let d2 = service
        .create_comment(
            "u1",
            &CreateCommentInput::reply(ARTICLE_A, &d1.id, "Depth 2"),
        )
        .await?;
    let d3_err = service
        .create_comment(
            "u1",
            &CreateCommentInput::reply(ARTICLE_A, &d2.id, "Depth 3 rejected"),
        )
        .await
        .unwrap_err();
    assert!(matches!(d3_err, CommentsError::InvalidInput(_)));
    Ok(())
}

#[laravel::test(app = create)]
async fn toggles_switches_clears_reactions_and_respects_closed_threads(
    app: Application,
) -> laravel::Result<()> {
    let service = app.resolve::<CommentsService>().await;
    setup_schema(&service).await?;
    seed_user(SeedUser::admin("admin-1", "Admin", "admin@test.com")).await?;
    seed_user(SeedUser::user("u1", "Alice", "a@test.com")).await?;
    seed_user(SeedUser::user("u2", "Bob", "b@test.com")).await?;

    let c = service
        .create_comment("u1", &CreateCommentInput::new(ARTICLE_A, "React here"))
        .await?;

    // Toggle on ❤️.
    let s1 = service
        .toggle_reaction("u1", ARTICLE_A, &c.id, "❤️")
        .await?;
    assert_eq!(s1.my_reaction.as_deref(), Some("❤️"));
    assert_eq!(
        s1.reactions,
        vec![ReactionCount {
            emoji: "❤️".into(),
            count: 1
        }]
    );

    // Switching u1 to 🚀 replaces ❤️ (one reaction per user per comment).
    let s2 = service
        .toggle_reaction("u1", ARTICLE_A, &c.id, "🚀")
        .await?;
    assert_eq!(s2.my_reaction.as_deref(), Some("🚀"));
    assert_eq!(
        s2.reactions,
        vec![ReactionCount {
            emoji: "🚀".into(),
            count: 1
        }]
    );

    // u2 also adds 🚀 -> count becomes 2.
    let s3 = service
        .toggle_reaction("u2", ARTICLE_A, &c.id, "🚀")
        .await?;
    assert_eq!(s3.my_reaction.as_deref(), Some("🚀"));
    assert_eq!(
        s3.reactions,
        vec![ReactionCount {
            emoji: "🚀".into(),
            count: 2
        }]
    );

    // Toggling same emoji removes u1's reaction.
    let s4 = service
        .toggle_reaction("u1", ARTICLE_A, &c.id, "🚀")
        .await?;
    assert!(s4.my_reaction.is_none());
    assert_eq!(
        s4.reactions,
        vec![ReactionCount {
            emoji: "🚀".into(),
            count: 1
        }]
    );

    // Non-admin cannot close thread.
    assert!(matches!(
        service.set_thread_closed("u1", ARTICLE_A, true).await,
        Err(CommentsError::Forbidden(_))
    ));

    // Admin closes thread -> new comments, edits, and adding reactions fail with ThreadClosed.
    let closed = service
        .set_thread_closed("admin-1", ARTICLE_A, true)
        .await?;
    assert!(closed.closed);
    assert!(matches!(
        service
            .create_comment("u1", &CreateCommentInput::new(ARTICLE_A, "Blocked"))
            .await,
        Err(CommentsError::ThreadClosed)
    ));
    assert!(matches!(
        service
            .edit_comment(
                "u1",
                &EditCommentInput::new(ARTICLE_A, &c.id, "Blocked edit")
            )
            .await,
        Err(CommentsError::ThreadClosed)
    ));
    assert!(matches!(
        service.toggle_reaction("u1", ARTICLE_A, &c.id, "🔥").await,
        Err(CommentsError::ThreadClosed)
    ));

    // Removing an existing reaction IS permitted even on a closed thread!
    let s5 = service
        .toggle_reaction("u2", ARTICLE_A, &c.id, "🚀")
        .await?;
    assert!(s5.my_reaction.is_none());
    assert!(s5.reactions.is_empty());

    // Explicit set_reaction(None) also succeeds on closed thread.
    let s6 = service.set_reaction("u2", ARTICLE_A, &c.id, None).await?;
    assert!(s6.reactions.is_empty());

    // Reopening restores writes.
    let reopened = service
        .set_thread_closed("admin-1", ARTICLE_A, false)
        .await?;
    assert!(!reopened.closed);
    service
        .create_comment("u1", &CreateCommentInput::new(ARTICLE_A, "Back open"))
        .await?;

    Ok(())
}

#[laravel::test(app = create)]
async fn handles_reports_moderation_soft_deletes_and_bans(app: Application) -> laravel::Result<()> {
    let service = app.resolve::<CommentsService>().await;
    setup_schema(&service).await?;
    seed_user(SeedUser::admin("admin-1", "Admin", "admin@test.com")).await?;
    seed_user(SeedUser::user("u1", "Alice", "a@test.com")).await?;
    seed_user(SeedUser::user("u2", "Bob", "b@test.com")).await?;

    let c1 = service
        .create_comment(
            "u1",
            &CreateCommentInput::new(ARTICLE_A, "Controversial take"),
        )
        .await?;
    let reply = service
        .create_comment(
            "u2",
            &CreateCommentInput::reply(ARTICLE_A, &c1.id, "Keep this reply"),
        )
        .await?;
    service
        .toggle_reaction("u2", ARTICLE_A, &c1.id, "👀")
        .await?;

    // Report is unique per (commentId, userId) and idempotent on repeat.
    let r_first = service
        .report_comment(
            "u2",
            &ReportCommentInput::new(ARTICLE_A, &c1.id, "Off-topic"),
        )
        .await?;
    assert!(r_first.created);
    let r_dup = service
        .report_comment(
            "u2",
            &ReportCommentInput::new(ARTICLE_A, &c1.id, "Second try"),
        )
        .await?;
    assert!(!r_dup.created);
    assert_eq!(r_dup.id, r_first.id);
    assert_eq!(r_dup.reason, "Off-topic");

    // Non-admin cannot list reports or moderate.
    assert!(matches!(
        service.list_reports("u2", None).await,
        Err(CommentsError::Forbidden(_))
    ));
    assert!(matches!(
        service
            .moderate_comment("u2", ARTICLE_A, &c1.id, ModerationAction::Hide)
            .await,
        Err(CommentsError::Forbidden(_))
    ));

    // Admin sees report in queue.
    let reports = service.list_reports("admin-1", None).await?;
    assert_eq!(reports.items.len(), 1);
    assert_eq!(reports.items[0].comment.id, c1.id);
    assert_eq!(reports.items[0].comment.body, "Controversial take");

    // Admin hides comment -> clears reports & reactions, redacts in public listing, blocks replies & edits.
    let hidden = service
        .moderate_comment("admin-1", ARTICLE_A, &c1.id, ModerationAction::Hide)
        .await?;
    assert_eq!(hidden.state, CommentState::Hidden);
    assert!(
        service
            .list_reports("admin-1", None)
            .await?
            .items
            .is_empty()
    );

    let listed = service.list_comments(ARTICLE_A, None, None).await?;
    assert_eq!(listed.items[0].state, CommentState::Hidden);
    assert_eq!(listed.items[0].body, "");
    assert!(listed.items[0].name.is_none());
    assert!(listed.items[0].reactions.is_empty());
    assert!(!listed.items[0].author);

    // Replying to, reporting, reacting to, or editing a hidden comment is rejected.
    assert!(matches!(
        service
            .create_comment("u2", &CreateCommentInput::reply(ARTICLE_A, &c1.id, "No"))
            .await,
        Err(CommentsError::InvalidInput(_))
    ));
    assert!(matches!(
        service
            .edit_comment(
                "u1",
                &EditCommentInput::new(ARTICLE_A, &c1.id, "Edit hidden")
            )
            .await,
        Err(CommentsError::Forbidden(_))
    ));
    assert!(matches!(
        service
            .report_comment(
                "u2",
                &ReportCommentInput::new(ARTICLE_A, &c1.id, "Still bad")
            )
            .await,
        Err(CommentsError::NotFound(_))
    ));
    assert!(matches!(
        service.toggle_reaction("u2", ARTICLE_A, &c1.id, "👍").await,
        Err(CommentsError::NotFound(_))
    ));

    // Admin restores hidden comment back to visible -> original body intact!
    let restored = service
        .moderate_comment("admin-1", ARTICLE_A, &c1.id, ModerationAction::Restore)
        .await?;
    assert_eq!(restored.state, CommentState::Visible);
    assert_eq!(restored.body, "Controversial take");

    // Author soft-deletes own comment -> erases body/hash/userId while preserving reply topology!
    let deleted = service.delete_comment("u1", ARTICLE_A, &c1.id).await?;
    assert_eq!(deleted.state, CommentState::Deleted);
    assert_eq!(deleted.body, "");
    assert_eq!(deleted.body_hash, "");
    assert!(deleted.user_id.is_none());

    // Replies under deleted parent remain reachable!
    let replies = service.list_replies(ARTICLE_A, &c1.id, None, None).await?;
    assert_eq!(replies.items.len(), 1);
    assert_eq!(replies.items[0].id, reply.id);

    // Deletion is permanent: admin cannot restore a deleted comment.
    let perm_err = service
        .moderate_comment("admin-1", ARTICLE_A, &c1.id, ModerationAction::Restore)
        .await
        .unwrap_err();
    assert!(matches!(perm_err, CommentsError::InvalidInput(_)));

    // Non-author cannot delete another user's comment, but admin CAN soft-delete it.
    assert!(matches!(
        service.delete_comment("u1", ARTICLE_A, &reply.id).await,
        Err(CommentsError::Forbidden(_))
    ));
    let admin_del = service
        .delete_comment("admin-1", ARTICLE_A, &reply.id)
        .await?;
    assert_eq!(admin_del.state, CommentState::Deleted);

    // Admin can ban regular user, but cannot ban admin/owner.
    assert!(matches!(
        service.set_user_banned("admin-1", "admin-1", true).await,
        Err(CommentsError::Forbidden(_))
    ));
    service.set_user_banned("admin-1", "u2", true).await?;
    assert!(matches!(
        service
            .create_comment("u2", &CreateCommentInput::new(ARTICLE_A, "I am banned"))
            .await,
        Err(CommentsError::Unauthorized(_))
    ));

    Ok(())
}

#[laravel::test(app = create_tight_limits)]
async fn enforces_atomic_rate_limits_and_resets_after_window(
    app: Application,
) -> laravel::Result<()> {
    let service = app.resolve::<CommentsService>().await;
    setup_schema(&service).await?;
    seed_user(SeedUser::user("u1", "Alice", "a@test.com")).await?;

    let start: Timestamp = "2026-12-05T15:00:00.000Z".parse().unwrap();
    app.travel_to(start);

    // Per-article read limit = 2 per 60s.
    service.list_comments(ARTICLE_A, None, None).await?;
    service.list_comments(ARTICLE_A, None, None).await?;
    assert!(matches!(
        service.list_comments(ARTICLE_A, None, None).await,
        Err(CommentsError::RateLimited { .. })
    ));

    // Global read limit = 4 per 60s (3 already spent above incl. the per-article rejection):
    // 4th read on ARTICLE_B succeeds, 5th hits global limit!
    service.list_comments(ARTICLE_B, None, None).await?;
    assert!(matches!(
        service.list_comments(ARTICLE_B, None, None).await,
        Err(CommentsError::RateLimited { .. })
    ));

    // Write minute limit = 2: 1st succeeds, 2nd fails duplicate check inside tx (still spends budget!),
    // 3rd hits RateLimited because rejected transactional writes still count against per-user budget.
    let c1 = service
        .create_comment("u1", &CreateCommentInput::new(ARTICLE_A, "Write 1"))
        .await?;
    assert!(matches!(
        service
            .create_comment("u1", &CreateCommentInput::new(ARTICLE_A, "write 1"))
            .await,
        Err(CommentsError::DuplicateComment)
    ));
    assert!(matches!(
        service
            .create_comment("u1", &CreateCommentInput::new(ARTICLE_A, "Write 3"))
            .await,
        Err(CommentsError::RateLimited { .. })
    ));

    // Reaction minute limit = 2: 2 toggles succeed, 3rd hits RateLimited.
    service
        .toggle_reaction("u1", ARTICLE_A, &c1.id, "👍")
        .await?;
    service
        .toggle_reaction("u1", ARTICLE_A, &c1.id, "🔥")
        .await?;
    assert!(matches!(
        service.toggle_reaction("u1", ARTICLE_A, &c1.id, "🚀").await,
        Err(CommentsError::RateLimited { .. })
    ));

    // Standalone consume_limit helper enforces cap and resets after window expiry.
    assert!(consume_limit("custom:bucket", 1, 60).await?);
    assert!(!consume_limit("custom:bucket", 1, 60).await?);

    // Travel 61 seconds forward -> minute windows expire and allow fresh traffic!
    app.travel(61.seconds());
    assert!(consume_limit("custom:bucket", 1, 60).await?);
    service.list_comments(ARTICLE_A, None, None).await?;
    service
        .create_comment(
            "u1",
            &CreateCommentInput::new(ARTICLE_A, "Write after window"),
        )
        .await?;

    Ok(())
}

#[laravel::test(app = create)]
async fn paginates_reports_and_handles_deleted_account_authors(
    app: Application,
) -> laravel::Result<()> {
    let service = app.resolve::<CommentsService>().await;
    setup_schema(&service).await?;
    seed_user(SeedUser::admin("admin-1", "Admin", "admin@test.com")).await?;
    seed_user(SeedUser::user("u1", "Alice", "a@test.com")).await?;
    seed_user(SeedUser::user("u2", "Bob", "b@test.com")).await?;
    seed_user(SeedUser::user("u3", "Carol", "c@test.com")).await?;

    let t0: Timestamp = "2026-12-05T16:00:00.000Z".parse().unwrap();
    app.travel_to(t0);

    let c1 = service
        .create_comment("u1", &CreateCommentInput::new(ARTICLE_A, "Comment 1"))
        .await?;
    let c2 = service
        .create_comment("u2", &CreateCommentInput::new(ARTICLE_A, "Comment 2"))
        .await?;

    // Simulate user erasure leaving a visible comment with userId = NULL.
    db::query!("UPDATE \"comments\" SET \"userId\" = NULL WHERE \"id\" = {c1.id}")
        .update()
        .await?;
    let listed = service.list_comments(ARTICLE_A, None, None).await?;
    let orphaned = listed.items.iter().find(|i| i.id == c1.id).unwrap();
    assert_eq!(orphaned.name.as_deref(), Some("Deleted account"));
    assert!(!orphaned.author);

    // File 3 distinct reports across 2 comments, then paginate with page_size = 2.
    service
        .report_comment(
            "u2",
            &ReportCommentInput::new(ARTICLE_A, &c1.id, "Report 1"),
        )
        .await?;
    app.travel(1.seconds());
    service
        .report_comment(
            "u3",
            &ReportCommentInput::new(ARTICLE_A, &c1.id, "Report 2"),
        )
        .await?;
    app.travel(1.seconds());
    service
        .report_comment(
            "u3",
            &ReportCommentInput::new(ARTICLE_A, &c2.id, "Report 3"),
        )
        .await?;

    let p1 = service.list_reports_with("admin-1", None, Some(2)).await?;
    assert_eq!(p1.items.len(), 2);
    assert_eq!(p1.items[0].reason, "Report 1");
    assert_eq!(p1.items[1].reason, "Report 2");
    let token = p1.next_cursor_token.as_deref().unwrap();
    let cur = CommentCursor::decode(token)?;

    let p2 = service
        .list_reports_with("admin-1", Some(&cur), Some(2))
        .await?;
    assert_eq!(p2.items.len(), 1);
    assert_eq!(p2.items[0].reason, "Report 3");
    assert!(p2.next_cursor.is_none());

    Ok(())
}

#[test]
fn reaction_counts_saturate_and_cursor_rejects_out_of_range_timestamps_and_config_caps_body_len() {
    // Overflow safety on representable i64 extremes.
    let maxed = update_reaction_counts(
        &[ReactionCount {
            emoji: "👍".into(),
            count: i64::MAX,
        }],
        None,
        Some("👍"),
    );
    assert_eq!(maxed.len(), 1);
    assert_eq!(maxed[0].count, i64::MAX);

    let mined = update_reaction_counts(
        &[ReactionCount {
            emoji: "👍".into(),
            count: i64::MIN,
        }],
        Some("👍"),
        None,
    );
    assert!(mined.is_empty());

    // Pre-1970 cursor timestamps (including <4713 BC outside PostgreSQL TIMESTAMP bounds) are rejected cleanly.
    let ancient_ts: Timestamp = "-005000-01-01T00:00:00Z".parse().unwrap();
    let ancient_token = encode_cursor(&CommentCursor::new(ancient_ts, "c1"));
    assert!(matches!(
        decode_cursor(&ancient_token),
        Err(CommentsError::InvalidInput(_))
    ));
    let min_token = encode_cursor(&CommentCursor::new(Timestamp::MIN, "c1"));
    assert!(matches!(
        decode_cursor(&min_token),
        Err(CommentsError::InvalidInput(_))
    ));

    // Config validation rejects max_body_chars > 2000 (matching schema CHECK length(body) <= 2000).
    let mut cfg = CommentsConfig::new();
    cfg.max_body_chars = 2_001;
    assert!(matches!(
        cfg.validate(),
        Err(CommentsError::InvalidConfig(_))
    ));
    assert!(matches!(
        CommentsService::try_new(cfg),
        Err(CommentsError::InvalidConfig(_))
    ));
}

fn create_invalid_config_app() -> Application {
    build_app(&[("COMMENTS_DUPLICATE_WINDOW_SECS", "-1")])
}

#[laravel::test(app = create_invalid_config_app)]
async fn invalid_config_fails_singleton_resolution(_app: Application) -> laravel::Result<()> {
    let err = laravel::container::resolve::<CommentsService>()
        .await
        .expect_err("invalid COMMENTS_* configuration must fail singleton resolution");
    assert!(err.to_string().contains("COMMENTS_DUPLICATE_WINDOW_SECS"));
    Ok(())
}

#[laravel::test(app = create)]
async fn prunes_expired_rate_limit_buckets_and_rejects_ancient_direct_cursors(
    app: Application,
) -> laravel::Result<()> {
    let service = app.resolve::<CommentsService>().await;
    setup_schema(&service).await?;

    let start: Timestamp = "2026-12-05T18:00:00.000Z".parse().unwrap();
    app.travel_to(start);

    // Direct pre-1970 cursor passed to list_comments fails with InvalidInput (not DB 500).
    let ancient_ts: Timestamp = "-005000-01-01T00:00:00Z".parse().unwrap();
    let ancient_cursor = CommentCursor::new(ancient_ts, "c1");
    assert!(matches!(
        service
            .list_comments(ARTICLE_A, Some(&ancient_cursor), None)
            .await,
        Err(CommentsError::InvalidInput(_))
    ));

    // Create 3 short-lived buckets (60s) and 1 longer-lived bucket (300s).
    assert!(consume_limit("comments:read:art-1", 10, 60).await?);
    assert!(consume_limit("comments:read:art-2", 10, 60).await?);
    assert!(consume_limit("comments:read:art-3", 10, 60).await?);
    assert!(consume_limit("comments:read:art-keep", 10, 300).await?);

    // Nothing expired yet.
    assert_eq!(service.prune_expired_limits(100).await?, 0);

    // Advance 61s: 3 short buckets expire; bounded batch of 2 deletes 2, next call deletes 1,
    // while art-keep stays intact.
    app.travel(61.seconds());
    assert_eq!(service.prune_expired_limits(2).await?, 2);
    assert_eq!(service.prune_expired_limits(2).await?, 1);
    assert_eq!(service.prune_expired_limits(2).await?, 0);

    let remaining: i64 = db::query!("SELECT COUNT(*) AS cnt FROM \"community_limits\"")
        .scalar()
        .await?
        .unwrap_or(0);
    assert_eq!(remaining, 1);

    Ok(())
}

#[test]
fn counts_www_with_scheme_as_single_link_and_rejects_submillisecond_cursors() {
    assert_eq!(count_links("https://www.example.com"), 1);
    assert_eq!(count_links("http://www.a.test www.b.test"), 2);
    assert!(validate_comment_body("https://www.a.test https://www.b.test").is_ok());
    assert!(validate_comment_body("https://www.a.test https://www.b.test www.c.test").is_err());

    let subms: Timestamp = "2026-12-05T12:00:00.123500Z".parse().unwrap();
    let encoded = encode_cursor(&CommentCursor::new(subms, "c1"));
    assert!(matches!(
        decode_cursor(&encoded),
        Err(CommentsError::InvalidInput(_))
    ));
}

#[laravel::test(app = create)]
async fn rejects_submillisecond_cursors_in_listings_and_cascades_sqlite_fks(
    app: Application,
) -> laravel::Result<()> {
    let service = app.resolve::<CommentsService>().await;
    setup_schema(&service).await?;
    let conn = db::default_connection()?;
    conn.query("PRAGMA foreign_keys = ON").statement().await?;

    seed_user(SeedUser::admin("admin-1", "Admin", "admin@test.com")).await?;
    seed_user(SeedUser::user("u1", "Alice", "a@test.com")).await?;

    let subms_cursor = CommentCursor::new("2026-12-05T12:00:00.123500Z".parse().unwrap(), "c1");
    assert!(matches!(
        service
            .list_comments(ARTICLE_A, Some(&subms_cursor), None)
            .await,
        Err(CommentsError::InvalidInput(_))
    ));
    assert!(matches!(
        service.list_reports("admin-1", Some(&subms_cursor)).await,
        Err(CommentsError::InvalidInput(_))
    ));

    // Create comment, reaction, and report for u1, then rename u1 -> u1-renamed and verify CASCADE.
    let c = service
        .create_comment("u1", &CreateCommentInput::new(ARTICLE_A, "Cascade test"))
        .await?;
    service.toggle_reaction("u1", ARTICLE_A, &c.id, "🔥").await?;
    service
        .report_comment("u1", &ReportCommentInput::new(ARTICLE_A, &c.id, "Test"))
        .await?;

    db::query!("UPDATE \"users\" SET \"id\" = 'u1-renamed' WHERE \"id\" = 'u1'")
        .update()
        .await?;

    let listed = service
        .list_comments(ARTICLE_A, None, Some(&CommentViewer::user("u1-renamed")))
        .await?;
    assert_eq!(listed.items.len(), 1);
    assert_eq!(listed.items[0].user_id.as_deref(), Some("u1-renamed"));
    assert_eq!(listed.items[0].my_reaction.as_deref(), Some("🔥"));
    assert_eq!(listed.items[0].reactions.len(), 1);
    assert_eq!(listed.items[0].reactions[0].emoji, "🔥");
    assert_eq!(listed.items[0].reactions[0].count, 1);

    let reports = service.list_reports("admin-1", None).await?;
    assert_eq!(reports.items.len(), 1);
    assert_eq!(reports.items[0].user_id, "u1-renamed");

    Ok(())
}

#[laravel::test(app = create)]
async fn schema_creation_rolls_back_atomically_on_late_ddl_failure(
    app: Application,
) -> laravel::Result<()> {
    let service = app.resolve::<CommentsService>().await;
    let conn = db::default_connection()?;
    // Create a view named community_limits so CREATE INDEX ON "community_limits" fails late in DDL.
    conn.query("CREATE VIEW \"community_limits\" AS SELECT 1 AS \"expiresAt\"")
        .statement()
        .await?;

    let err = service.create_schema_if_not_exists().await;
    assert!(err.is_err());

    // Earlier tables from the failed DDL transaction must have rolled back.
    let tables: i64 = db::query!(
        "SELECT COUNT(*) AS cnt FROM sqlite_master WHERE type = 'table' AND name IN ('comment_threads', 'comments', 'comment_reactions', 'comment_reports')"
    )
    .scalar()
    .await?
    .unwrap_or(0);
    assert_eq!(tables, 0);

    Ok(())
}

fn create_depth_5() -> Application {
    build_app(&[("COMMENTS_MAX_REPLY_DEPTH", "5")])
}

#[laravel::test(app = create_depth_5)]
async fn validates_deep_reply_chain_and_detects_ancestry_cycle_via_cte(
    app: Application,
) -> laravel::Result<()> {
    let service = app.resolve::<CommentsService>().await;
    setup_schema(&service).await?;
    seed_user(SeedUser::user("u1", "Alice", "a@test.com")).await?;

    let mut parent_id = service
        .create_comment("u1", &CreateCommentInput::new(ARTICLE_A, "Depth 0"))
        .await?
        .id;
    let mut chain = vec![parent_id.clone()];
    for depth in 1..=5 {
        let reply = service
            .create_comment(
                "u1",
                &CreateCommentInput::reply(ARTICLE_A, &parent_id, format!("Depth {depth}")),
            )
            .await?;
        parent_id = reply.id.clone();
        chain.push(parent_id.clone());
    }

    // Depth 6 must be rejected.
    assert!(matches!(
        service
            .create_comment(
                "u1",
                &CreateCommentInput::reply(ARTICLE_A, &parent_id, "Depth 6 rejected"),
            )
            .await,
        Err(CommentsError::InvalidInput(_))
    ));

    // Introduce a synthetic cycle (depth0 -> depth1 -> depth0) and verify cycle detection triggers.
    let c0 = &chain[0];
    let c1 = &chain[1];
    db::query!("UPDATE \"comments\" SET \"parentId\" = {c1} WHERE \"id\" = {c0}")
        .update()
        .await?;
    let cycle_err = service
        .create_comment(
            "u1",
            &CreateCommentInput::reply(ARTICLE_A, c1, "Reply to cycle"),
        )
        .await
        .unwrap_err();
    assert!(matches!(cycle_err, CommentsError::InvalidInput(_)));
    assert!(cycle_err.to_string().contains("cycle"));

    // Verify EXPLAIN QUERY PLAN for reply-count query uses the composite index.
    let plan_rows = db::query!(
        "EXPLAIN QUERY PLAN
         SELECT \"parentId\", COUNT(*) AS \"cnt\"
         FROM \"comments\"
         WHERE \"articleId\" = {ARTICLE_A}
           AND \"parentId\" IN ({c0}, {c1})
         GROUP BY \"parentId\""
    )
    .select()
    .await?;
    let plan_text: String = plan_rows
        .iter()
        .filter_map(|r| r.try_get::<String>("detail").ok())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        plan_text.contains("comments_articleId_parentId_createdAt_id_idx"),
        "expected composite index in query plan, got: {plan_text}"
    );

    Ok(())
}
