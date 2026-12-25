//! Durable per-chat WhatsApp backfill jobs against a live, migrated database.

mod common;

use sqlx::PgPool;
use strands_server::whatsapp::store::{self, BackfillPageAdvance};
use uuid::Uuid;

async fn user(pool: &PgPool, label: &str) -> Uuid {
    let id = Uuid::new_v4();
    sqlx::query("INSERT INTO users (id, google_sub, email, name) VALUES ($1, $2, $3, 'Test')")
        .bind(id)
        .bind(format!("whatsapp-backfill-{label}-{id}"))
        .bind(format!("whatsapp-backfill-{label}-{id}@example.com"))
        .execute(pool)
        .await
        .expect("insert test user");
    id
}

fn page<'a>(cursor_jid: &'a str, message_id: &'a str, added: i32) -> BackfillPageAdvance<'a> {
    BackfillPageAdvance {
        cursor_jid,
        cursor_message_id: message_id,
        cursor_from_me: true,
        cursor_sent_at_ms: 1_700_000_000_000,
        added_delta: added,
    }
}

#[tokio::test]
async fn enqueue_is_idempotent_follows_alias_and_lists_newest_first() {
    let Some(pool) = common::connect("whatsapp_backfill_store").await else {
        return;
    };
    let user_a = user(&pool, "a").await;
    let user_b = user(&pool, "b").await;

    let first = store::enqueue_backfill_job(&pool, user_a, "identity-a", "111@s.whatsapp.net")
        .await
        .expect("enqueue");
    assert_eq!(first.state, "queued");

    let advanced = store::advance_backfill_page(
        &pool,
        user_a,
        "identity-a",
        page("111@s.whatsapp.net", "M1", 7),
    )
    .await
    .expect("advance")
    .expect("job exists");
    assert_eq!(advanced.state, "running");
    assert_eq!(advanced.pages, 1);
    assert_eq!(advanced.added, 7);

    // Keep ordering deterministic regardless of adjacent timestamps.
    sqlx::query(
        "UPDATE whatsapp_backfill_jobs SET updated_at = now() - interval '1 hour' \
         WHERE user_id = $1 AND identity_id = 'identity-a'",
    )
    .bind(user_a)
    .execute(&pool)
    .await
    .expect("age first job");

    store::enqueue_backfill_job(&pool, user_a, "identity-b", "222@s.whatsapp.net")
        .await
        .expect("enqueue second job");

    let ordered = store::backfill_jobs(&pool, user_a)
        .await
        .expect("list jobs");
    assert_eq!(
        ordered
            .iter()
            .map(|job| job.identity_id.as_str())
            .collect::<Vec<_>>(),
        vec!["identity-b", "identity-a"]
    );

    let merged = store::enqueue_backfill_job(&pool, user_a, "identity-a", "112@s.whatsapp.net")
        .await
        .expect("enqueue alias");
    assert_eq!(merged.id, first.id, "alias shares the existing job");
    assert_eq!(merged.current_jid, "112@s.whatsapp.net");
    assert_eq!(merged.state, "running");
    assert_eq!(merged.cursor_jid.as_deref(), Some("111@s.whatsapp.net"));
    assert_eq!(merged.cursor_message_id.as_deref(), Some("M1"));
    assert_eq!(merged.pages, 1);
    assert_eq!(merged.added, 7);

    let listed_again = store::backfill_jobs(&pool, user_a)
        .await
        .expect("list jobs");
    assert_eq!(
        listed_again[0].identity_id, "identity-a",
        "touching the alias moves it to the front"
    );
    assert!(
        store::backfill_jobs(&pool, user_b)
            .await
            .expect("list other user")
            .is_empty()
    );
}

#[tokio::test]
async fn state_transitions_preserve_cursor_counts_and_user_scope() {
    let Some(pool) = common::connect("whatsapp_backfill_store").await else {
        return;
    };
    let user_a = user(&pool, "a").await;
    let user_b = user(&pool, "b").await;
    let jid = "111@s.whatsapp.net";
    let identity = "identity-a";

    store::enqueue_backfill_job(&pool, user_a, identity, jid)
        .await
        .expect("enqueue");

    assert_eq!(
        store::claim_next_backfill_job(&pool, user_b)
            .await
            .expect("claim other user"),
        None
    );
    let running = store::claim_next_backfill_job(&pool, user_a)
        .await
        .expect("claim")
        .expect("queued job");
    assert_eq!(running.state, "running");
    assert!(running.started_at.is_some());

    store::advance_backfill_page(&pool, user_a, identity, page(jid, "M1", 4))
        .await
        .expect("advance first page")
        .expect("job exists");
    let progressed = store::advance_backfill_page(&pool, user_a, identity, page(jid, "M2", 3))
        .await
        .expect("advance second page")
        .expect("job exists");
    assert_eq!(progressed.state, "running");
    assert_eq!(progressed.pages, 2);
    assert_eq!(progressed.added, 7);
    assert_eq!(progressed.cursor_message_id.as_deref(), Some("M2"));
    assert_eq!(progressed.cursor_from_me, Some(true));
    assert_eq!(
        progressed.cursor_sent_at.map(|at| at.timestamp_millis()),
        Some(1_700_000_000_000)
    );

    assert_eq!(
        store::error_backfill_job(&pool, user_b, identity, "wrong user")
            .await
            .expect("fail other user"),
        None
    );
    let failed = store::error_backfill_job(&pool, user_a, identity, "phone unreachable")
        .await
        .expect("fail")
        .expect("job exists");
    assert_eq!(failed.state, "error");
    assert_eq!(failed.last_error.as_deref(), Some("phone unreachable"));
    assert_eq!(failed.cursor_message_id.as_deref(), Some("M2"));
    assert_eq!(failed.pages, 2);
    assert_eq!(failed.added, 7);

    assert_eq!(
        store::retry_backfill_job(&pool, user_b, identity)
            .await
            .expect("retry other user"),
        None
    );
    let retried = store::retry_backfill_job(&pool, user_a, identity)
        .await
        .expect("retry")
        .expect("errored job");
    assert_eq!(retried.state, "queued");
    assert_eq!(retried.last_error, None);
    assert_eq!(retried.cursor_message_id.as_deref(), Some("M2"));
    assert_eq!(retried.pages, 2);
    assert_eq!(retried.added, 7);

    store::claim_next_backfill_job(&pool, user_a)
        .await
        .expect("reclaim")
        .expect("queued job");
    let paused = store::pause_backfill_job(&pool, user_a, identity)
        .await
        .expect("pause")
        .expect("job exists");
    assert_eq!(paused.state, "paused");
    assert_eq!(paused.cursor_message_id.as_deref(), Some("M2"));
    assert_eq!(paused.pages, 2);
    assert_eq!(paused.added, 7);

    store::retry_backfill_job(&pool, user_a, identity)
        .await
        .expect("resume")
        .expect("paused job");
    store::claim_next_backfill_job(&pool, user_a)
        .await
        .expect("claim resumed")
        .expect("queued job");
    let completed = store::complete_backfill_job(&pool, user_a, identity, None)
        .await
        .expect("complete")
        .expect("job exists");
    assert_eq!(completed.state, "completed");
    assert!(completed.completed_at.is_some());
    assert_eq!(
        completed.last_error, None,
        "no reason clears the error field"
    );
    assert_eq!(completed.cursor_message_id.as_deref(), Some("M2"));
    assert_eq!(completed.pages, 2);
    assert_eq!(completed.added, 7);
    assert_eq!(
        store::pause_backfill_job(&pool, user_a, identity)
            .await
            .expect("pause completed"),
        None
    );
    assert_eq!(
        store::retry_backfill_job(&pool, user_a, identity)
            .await
            .expect("retry completed"),
        None
    );

    let after_complete = store::enqueue_backfill_job(&pool, user_a, identity, "112@s.whatsapp.net")
        .await
        .expect("enqueue completed");
    assert_eq!(after_complete.state, "completed");
    assert_eq!(after_complete.current_jid, "112@s.whatsapp.net");
    assert_eq!(after_complete.completed_at, completed.completed_at);
    assert_eq!(after_complete.pages, 2);
    assert_eq!(after_complete.added, 7);
}
