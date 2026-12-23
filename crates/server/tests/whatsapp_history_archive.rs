//! Durable full-history archive and progress against a live, migrated database.

mod common;

use chrono::{Duration as ChronoDuration, TimeZone, Utc};
use sqlx::PgPool;
use strands_server::whatsapp::bridge::{BufferedMessage, ChatSummary, Jid};
use strands_server::whatsapp::store::{self, HistoryChunkSync};
use uuid::Uuid;

async fn connect() -> Option<PgPool> {
    common::connect("whatsapp_history_archive").await
}

async fn user(pool: &PgPool) -> Uuid {
    let id = Uuid::new_v4();
    sqlx::query("INSERT INTO users (id, google_sub, email, name) VALUES ($1, $2, $3, 'Test')")
        .bind(id)
        .bind(format!("whatsapp-archive-subject-{id}"))
        .bind(format!("whatsapp-archive-{id}@example.com"))
        .execute(pool)
        .await
        .expect("insert test user");
    id
}

fn message(chat: &Jid, id: &str, offset_seconds: i64) -> BufferedMessage {
    BufferedMessage {
        jid: chat.clone(),
        message_id: id.to_owned(),
        sent_at: Utc.with_ymd_and_hms(2024, 1, 1, 0, 0, 0).unwrap()
            + ChronoDuration::seconds(offset_seconds),
        from_me: false,
        sender: None,
        body: format!("body {id}"),
        media: None,
    }
}

#[tokio::test]
async fn archive_keeps_messages_beyond_the_buffer_and_upserts_idempotently() {
    let Some(pool) = connect().await else {
        return;
    };
    let user_id = user(&pool).await;
    let chat = Jid::parse("15550100@s.whatsapp.net").expect("jid parses");
    let messages: Vec<BufferedMessage> = (0..5001)
        .map(|n| message(&chat, &format!("M{n:04}"), n))
        .collect();

    store::upsert_history_messages(&pool, user_id, &messages)
        .await
        .expect("archive messages");
    // A repeated sync drains overlapping chunks; the archive must not duplicate.
    store::upsert_history_messages(&pool, user_id, &messages[..100])
        .await
        .expect("repeat archive messages");

    let archived = store::archived_messages(&pool, user_id)
        .await
        .expect("read archived ids");
    assert_eq!(
        archived
            .get(chat.as_str())
            .map(std::collections::HashSet::len),
        Some(5001),
        "all 5001 messages are archived once"
    );

    let loaded = store::history_messages_for_jids(&pool, user_id, &[chat.as_str().to_owned()])
        .await
        .expect("read archived messages");
    assert_eq!(loaded.len(), 5001);
    assert_eq!(loaded[0].message_id, "M0000", "oldest message survives");
    assert_eq!(loaded[5000].message_id, "M5000");
    assert_eq!(loaded[0].body, "body M0000");
}

#[tokio::test]
async fn archive_keeps_chat_metadata_and_progress_accumulates_across_chunks() {
    let Some(pool) = connect().await else {
        return;
    };
    let user_id = user(&pool).await;
    let group = ChatSummary {
        jid: Jid::parse("120363000000000001@g.us").expect("jid parses"),
        display_name: Some("Archive Group".to_owned()),
        is_group: true,
    };
    store::save_history_chats(&pool, user_id, std::slice::from_ref(&group))
        .await
        .expect("archive chat");
    let stored = store::chats(&pool, user_id).await.expect("read chats");
    assert!(
        stored
            .iter()
            .any(|chat| chat.jid == group.jid
                && chat.display_name.as_deref() == Some("Archive Group")),
        "history chat metadata persisted"
    );

    let update = |state, percent, messages, chats| HistoryChunkSync {
        state,
        percent,
        chunk_order: Some(0),
        sync_type: Some(1),
        messages,
        chats,
        last_error: None,
    };
    store::record_history_chunk(&pool, user_id, update("running", 0, 100, 2))
        .await
        .expect("first chunk");
    store::record_history_chunk(&pool, user_id, update("running", 0, 50, 1))
        .await
        .expect("second zero-percent chunk");
    let progress = store::history_sync(&pool, user_id)
        .await
        .expect("read progress")
        .expect("sync row exists");
    assert_eq!(progress.state, "running");
    assert_eq!(
        progress.messages_received, 150,
        "counts accumulate across chunks"
    );
    assert_eq!(progress.chats_received, 3);

    store::record_history_chunk(&pool, user_id, update("running", 40, 10, 1))
        .await
        .expect("progress update");
    let progress = store::history_sync(&pool, user_id)
        .await
        .expect("read progress")
        .expect("sync row exists");
    assert_eq!(progress.percent, 40);
    assert_eq!(progress.messages_received, 160);

    store::record_history_chunk(&pool, user_id, update("completed", 100, 5, 1))
        .await
        .expect("final chunk");
    let progress = store::history_sync(&pool, user_id)
        .await
        .expect("read progress")
        .expect("sync row exists");
    assert_eq!(progress.state, "completed");
    assert_eq!(progress.percent, 100);
    assert_eq!(progress.messages_received, 165);

    store::record_history_chunk(&pool, user_id, update("running", 10, 7, 1))
        .await
        .expect("new sync starts");
    let progress = store::history_sync(&pool, user_id)
        .await
        .expect("read progress")
        .expect("sync row exists");
    assert_eq!(progress.state, "running");
    assert_eq!(
        progress.messages_received, 7,
        "a new sync resets old totals"
    );
    assert_eq!(progress.chats_received, 1);

    store::record_history_sync_error(&pool, user_id, "disk full")
        .await
        .expect("record archive error");
    let progress = store::history_sync(&pool, user_id)
        .await
        .expect("read progress")
        .expect("sync row exists");
    assert_eq!(progress.state, "error");
    assert_eq!(progress.last_error.as_deref(), Some("disk full"));
    assert_eq!(
        progress.messages_received, 7,
        "recording an error does not discard earlier counts"
    );
}

#[tokio::test]
async fn save_chats_merges_a_partial_live_list_without_deleting_stored_chats() {
    let Some(pool) = connect().await else {
        return;
    };
    let user_id = user(&pool).await;
    let stored_only = ChatSummary {
        jid: Jid::parse("15550111@s.whatsapp.net").expect("jid parses"),
        display_name: Some("Stored Only".to_owned()),
        is_group: false,
    };
    let kept_name = ChatSummary {
        jid: Jid::parse("15550222@s.whatsapp.net").expect("jid parses"),
        display_name: Some("Keep Me".to_owned()),
        is_group: false,
    };
    let updated = ChatSummary {
        jid: Jid::parse("15550333@s.whatsapp.net").expect("jid parses"),
        display_name: Some("Old Name".to_owned()),
        is_group: false,
    };
    store::save_chats(
        &pool,
        user_id,
        &[stored_only.clone(), kept_name.clone(), updated.clone()],
    )
    .await
    .expect("store initial chats");

    let inserted = ChatSummary {
        jid: Jid::parse("15550444@s.whatsapp.net").expect("jid parses"),
        display_name: Some("Live Only".to_owned()),
        is_group: false,
    };
    store::save_chats(
        &pool,
        user_id,
        &[
            ChatSummary {
                display_name: None,
                ..kept_name.clone()
            },
            ChatSummary {
                display_name: Some("New Name".to_owned()),
                is_group: true,
                ..updated.clone()
            },
            inserted.clone(),
        ],
    )
    .await
    .expect("merge partial live chats");

    let chats = store::chats(&pool, user_id).await.expect("read chats");
    let find = |jid: &str| {
        chats
            .iter()
            .find(|chat| chat.jid.as_str() == jid)
            .unwrap_or_else(|| panic!("stored chat {jid} missing"))
    };
    let stored = find(stored_only.jid.as_str());
    assert_eq!(
        stored.display_name.as_deref(),
        Some("Stored Only"),
        "a chat absent from the live list survives"
    );
    let kept = find(kept_name.jid.as_str());
    assert_eq!(
        kept.display_name.as_deref(),
        Some("Keep Me"),
        "a missing live name does not erase the stored one"
    );
    let changed = find(updated.jid.as_str());
    assert_eq!(changed.display_name.as_deref(), Some("New Name"));
    assert!(changed.is_group, "a provided group flag updates the chat");
    let fresh = find(inserted.jid.as_str());
    assert_eq!(fresh.display_name.as_deref(), Some("Live Only"));
    assert_eq!(chats.len(), 4, "one row per chat");
}
