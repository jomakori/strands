//! WhatsApp connector acceptance: allowlisted chats import, nothing else does.
//!
//! The bridge is exercised through its fake transport so the import rules can
//! be checked without a phone: the fake session is the same trait the live
//! client implements, so what passes here is the code the live path runs.

mod common;

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use chrono::{Duration, TimeZone, Utc};
use sqlx::PgPool;
use tower::ServiceExt;
use uuid::Uuid;

use strands_api_types::{
    WhatsAppAddChat, WhatsAppAllowlist, WhatsAppImportReport, WhatsAppLinkState, WhatsAppStatus,
};
use strands_core::{Registry as CoreRegistry, UserId};
use strands_server::app::{AppState, router};
use strands_server::auth::identity::BoxFuture;
use strands_server::auth::{AuthError, ConsentRequest, Identity, IdentityProvider};
use strands_server::config::AuthConfig;
use strands_server::whatsapp::bridge::{
    BufferedMessage, ChatSummary, Jid, LinkState, MediaKind, Registry, SessionFactory,
    WhatsAppError, WhatsAppSession,
};
use strands_server::whatsapp::store::SessionCipher;

const ALLOWED: &str = "15550100@s.whatsapp.net";
const OTHER: &str = "15550200@s.whatsapp.net";

/// A session that answers from a buffer the test controls.
struct FakeSession {
    state: Mutex<LinkState>,
    chats: Mutex<Vec<ChatSummary>>,
    buffer: Mutex<Vec<BufferedMessage>>,
    /// The number this client was built for, then the one a request named.
    pair_phone: Mutex<Option<String>>,
}

impl FakeSession {
    fn linked() -> Self {
        Self {
            state: Mutex::new(LinkState::Linked),
            chats: Mutex::new(Vec::new()),
            buffer: Mutex::new(Vec::new()),
            pair_phone: Mutex::new(None),
        }
    }

    /// The number pairing is working with: the configured one until a request
    /// supplied another.
    fn paired_with(&self) -> Option<String> {
        self.pair_phone.lock().expect("pair phone lock").clone()
    }

    fn push(&self, messages: Vec<BufferedMessage>) {
        self.buffer.lock().expect("buffer lock").extend(messages);
    }

    /// Make the transport report that it died, the way a logout from the phone
    /// reaches the running client.
    fn fail(&self, reason: &str) {
        *self.state.lock().expect("state lock") = LinkState::Failed {
            reason: reason.to_owned(),
        };
    }
}

impl WhatsAppSession for FakeSession {
    fn state(&self) -> LinkState {
        self.state.lock().expect("state lock").clone()
    }

    fn chats(&self) -> Vec<ChatSummary> {
        self.chats.lock().expect("chats lock").clone()
    }

    fn peek(&self) -> Vec<BufferedMessage> {
        self.buffer.lock().expect("buffer lock").clone()
    }

    fn drain(&self) -> Vec<BufferedMessage> {
        std::mem::take(&mut *self.buffer.lock().expect("buffer lock"))
    }

    fn sync(&self) -> BoxFuture<'_, Result<(), WhatsAppError>> {
        Box::pin(async { Ok(()) })
    }

    fn pair_with_phone(&self, phone: String) -> BoxFuture<'_, Result<(), WhatsAppError>> {
        Box::pin(async {
            *self.pair_phone.lock().expect("pair phone lock") = Some(phone);
            Ok(())
        })
    }

    fn pair_refusal(&self) -> Option<String> {
        None
    }

    fn unlink(&self) -> BoxFuture<'_, Result<(), WhatsAppError>> {
        Box::pin(async {
            *self.state.lock().expect("state lock") = LinkState::Unlinked;
            Ok(())
        })
    }

    fn park(&self) -> BoxFuture<'_, Result<Option<Vec<u8>>, WhatsAppError>> {
        Box::pin(async { Ok(None) })
    }
}

/// Hands every account the same fake session, keyed by user.
struct FakeFactory {
    sessions: Mutex<HashMap<UserId, Arc<FakeSession>>>,
    /// The number a client is built to pair with, as the deploy configures it.
    configured: Mutex<Option<String>>,
    opens: AtomicUsize,
    fail_opens: AtomicBool,
    open_delay_ms: AtomicU64,
}

impl FakeFactory {
    fn new() -> Self {
        Self {
            sessions: Mutex::new(HashMap::new()),
            configured: Mutex::new(None),
            opens: AtomicUsize::new(0),
            fail_opens: AtomicBool::new(false),
            open_delay_ms: AtomicU64::new(0),
        }
    }

    fn configure(&self, number: &str) {
        *self.configured.lock().expect("factory lock") = Some(number.to_owned());
    }

    fn session(&self, user_id: UserId) -> Arc<FakeSession> {
        self.sessions
            .lock()
            .expect("factory lock")
            .entry(user_id)
            .or_insert_with(|| Arc::new(FakeSession::linked()))
            .clone()
    }
}

impl SessionFactory for FakeFactory {
    fn open(
        &self,
        user_id: UserId,
        _restore: Option<Vec<u8>>,
    ) -> BoxFuture<'_, Result<Arc<dyn WhatsAppSession>, WhatsAppError>> {
        let delay = self.open_delay_ms.load(Ordering::SeqCst);
        Box::pin(async move {
            self.opens.fetch_add(1, Ordering::SeqCst);
            if self.fail_opens.load(Ordering::SeqCst) {
                return Err(WhatsAppError::Transport("boom".to_owned()));
            }
            if delay > 0 {
                tokio::time::sleep(std::time::Duration::from_millis(delay)).await;
            }
            let session = self.session(user_id);
            // A client is built for the configured number, the way the live factory
            // passes it to `with_pair_code`.
            let configured = self.configured.lock().expect("factory lock").clone();
            {
                let mut pair_phone = session.pair_phone.lock().expect("pair phone lock");
                if pair_phone.is_none() {
                    *pair_phone = configured;
                }
            }
            // Opening a session is how a retry starts: a fresh client is live, so a
            // previously failed one comes back healthy.
            {
                let mut state = session.state.lock().expect("state lock");
                if state.is_dead() {
                    *state = LinkState::Linked;
                }
            }
            Ok(session as Arc<dyn WhatsAppSession>)
        })
    }
}

struct Harness {
    pool: PgPool,
    app: Router,
    factory: Arc<FakeFactory>,
    whatsapp: Arc<Registry>,
}

/// Stands in for the browser-facing provider; no route here reaches it.
struct UnusedIdentity;

impl IdentityProvider for UnusedIdentity {
    fn consent_url(&self, _request: &ConsentRequest<'_>) -> String {
        "https://identity.example/unused".to_owned()
    }

    fn exchange_code<'a>(
        &'a self,
        _code: &'a str,
        _code_verifier: &'a str,
        _redirect_uri: &'a str,
    ) -> BoxFuture<'a, Result<Identity, AuthError>> {
        Box::pin(async { Err(AuthError::InvalidCode) })
    }
}

impl Harness {
    async fn connect() -> Option<Self> {
        let pool = common::connect("whatsapp_import").await?;
        let factory = Arc::new(FakeFactory::new());
        let whatsapp = Arc::new(Registry::new(factory.clone()));
        let cipher =
            Arc::new(SessionCipher::from_bytes(&[7u8; 32]).expect("32-byte test key is valid"));
        let state = AppState::new(
            pool.clone(),
            AuthConfig {
                client_id: "test-client".into(),
                issuer: "https://identity.example".into(),
                public_base_url: "https://strands.test".into(),
                cookie_secure: true,
                session_ttl_days: 30,
            },
            Arc::new(UnusedIdentity),
            Arc::new(CoreRegistry::new()),
            Arc::new(strands_server::summary::LiteLlmSummarizer::new(
                strands_server::llm::LiteLlmClient::new("http://unused.invalid", "unused"),
            )),
        )
        .with_whatsapp(whatsapp.clone(), cipher);
        Some(Self {
            pool,
            app: router(state),
            factory,
            whatsapp,
        })
    }

    async fn user(&self) -> User {
        let user_id = Uuid::new_v4();
        let session_id = Uuid::new_v4();
        sqlx::query("INSERT INTO users (id, google_sub, email, name) VALUES ($1, $2, $3, 'Test')")
            .bind(user_id)
            .bind(format!("whatsapp-test-subject-{user_id}"))
            .bind(format!("whatsapp-test-{user_id}@example.com"))
            .execute(&self.pool)
            .await
            .expect("insert test user");
        sqlx::query("INSERT INTO sessions (id, user_id, expires_at) VALUES ($1, $2, $3)")
            .bind(session_id)
            .bind(user_id)
            .bind(Utc::now() + Duration::hours(1))
            .execute(&self.pool)
            .await
            .expect("insert test session");
        sqlx::query(
            "INSERT INTO categories (id, user_id, name, color, position) \
             VALUES ($1, $2, 'Personal', '#123456', 0)",
        )
        .bind(Uuid::new_v4())
        .bind(user_id)
        .execute(&self.pool)
        .await
        .expect("insert test category");
        User {
            id: user_id,
            cookie: format!("strands_session={session_id}"),
        }
    }

    /// Open the account's session the way a paired client would.
    async fn open_session(&self, user: &User) -> Arc<FakeSession> {
        let session = self.factory.session(user.id);
        self.whatsapp
            .connect(user.id, None)
            .await
            .expect("open fake session");
        session
    }

    async fn status(&self, user: &User) -> (StatusCode, WhatsAppStatus) {
        let request = Request::builder()
            .uri("/api/v1/whatsapp")
            .header(header::COOKIE, &user.cookie)
            .body(Body::empty())
            .expect("build status request");
        let response = self
            .app
            .clone()
            .oneshot(request)
            .await
            .expect("router response");
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
            .await
            .expect("read status body");
        let status_body = serde_json::from_slice(&bytes).unwrap_or_else(|error| {
            panic!(
                "decode status ({status}): {error}: {}",
                String::from_utf8_lossy(&bytes)
            )
        });
        (status, status_body)
    }

    /// Press the row's connect/retry action.
    async fn pair(&self, user: &User) -> StatusCode {
        let request = Request::builder()
            .method("POST")
            .uri("/api/v1/whatsapp/pair")
            .header(header::COOKIE, &user.cookie)
            .body(Body::empty())
            .expect("build pair request");
        self.app
            .clone()
            .oneshot(request)
            .await
            .expect("router response")
            .status()
    }

    /// Press the row's action with a number in the body.
    async fn pair_with_body(&self, user: &User, body: &str) -> StatusCode {
        let request = Request::builder()
            .method("POST")
            .uri("/api/v1/whatsapp/pair")
            .header(header::COOKIE, &user.cookie)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(body.to_owned()))
            .expect("build pair request");
        self.app
            .clone()
            .oneshot(request)
            .await
            .expect("router response")
            .status()
    }

    async fn set_allowlist(&self, user: &User, jids: &[&str]) -> StatusCode {
        let body = serde_json::to_vec(&WhatsAppAllowlist {
            jids: jids.iter().map(|jid| (*jid).to_owned()).collect(),
        })
        .expect("encode allowlist");
        let request = Request::builder()
            .method("PUT")
            .uri("/api/v1/whatsapp/allowlist")
            .header(header::COOKIE, &user.cookie)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(body))
            .expect("build allowlist request");
        self.app
            .clone()
            .oneshot(request)
            .await
            .expect("router response")
            .status()
    }

    async fn add_chat(
        &self,
        user: &User,
        number: &str,
        display_name: Option<&str>,
    ) -> (StatusCode, WhatsAppStatus) {
        let body = serde_json::to_vec(&WhatsAppAddChat {
            number: number.to_owned(),
            display_name: display_name.map(str::to_owned),
        })
        .expect("encode add chat");
        let request = Request::builder()
            .method("POST")
            .uri("/api/v1/whatsapp/chats")
            .header(header::COOKIE, &user.cookie)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(body))
            .expect("build add chat request");
        let response = self
            .app
            .clone()
            .oneshot(request)
            .await
            .expect("router response");
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
            .await
            .expect("read add chat body");
        let status_body = serde_json::from_slice(&bytes).unwrap_or_else(|error| {
            panic!(
                "decode add chat response ({status}): {error}: {}",
                String::from_utf8_lossy(&bytes)
            )
        });
        (status, status_body)
    }

    async fn disconnect(&self, user: &User) -> StatusCode {
        let request = Request::builder()
            .method("POST")
            .uri("/api/v1/whatsapp/disconnect")
            .header(header::COOKIE, &user.cookie)
            .body(Body::empty())
            .expect("build disconnect request");
        self.app
            .clone()
            .oneshot(request)
            .await
            .expect("router response")
            .status()
    }

    async fn import(&self, user: &User) -> (StatusCode, WhatsAppImportReport) {
        let request = Request::builder()
            .method("POST")
            .uri("/api/v1/whatsapp/import")
            .header(header::COOKIE, &user.cookie)
            .body(Body::empty())
            .expect("build import request");
        let response = self
            .app
            .clone()
            .oneshot(request)
            .await
            .expect("router response");
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
            .await
            .expect("read import body");
        let report = serde_json::from_slice(&bytes).unwrap_or_else(|error| {
            panic!(
                "decode import report ({status}): {error}: {}",
                String::from_utf8_lossy(&bytes)
            )
        });
        (status, report)
    }
}

struct User {
    id: UserId,
    cookie: String,
}

fn message(chat: &str, id: &str, body: &str, minute: u32) -> BufferedMessage {
    BufferedMessage {
        jid: Jid::parse(chat).expect("valid jid"),
        message_id: id.to_owned(),
        sent_at: Utc
            .with_ymd_and_hms(2026, 3, 1, 9, minute, 0)
            .single()
            .expect("valid timestamp"),
        from_me: false,
        sender: Some("Ana".to_owned()),
        body: body.to_owned(),
        media: None,
    }
}

fn attachment(chat: &str, id: &str, kind: MediaKind, minute: u32) -> BufferedMessage {
    BufferedMessage {
        media: Some(kind),
        ..message(chat, id, "", minute)
    }
}

async fn note_count(pool: &PgPool, user_id: UserId) -> i64 {
    sqlx::query_scalar(
        "SELECT count(*) FROM notes WHERE user_id = $1 AND dedupe_key LIKE 'whatsapp:%'",
    )
    .bind(user_id)
    .fetch_one(pool)
    .await
    .expect("count whatsapp notes")
}

#[tokio::test]
async fn allowlisted_chat_imports_once_and_others_never() {
    let Some(harness) = Harness::connect().await else {
        return;
    };
    let user = harness.user().await;
    let session = harness.open_session(&user).await;

    session.push(vec![
        message(ALLOWED, "A1", "Dentist moved to Thursday", 1),
        message(ALLOWED, "A2", "Bring the insurance card", 2),
        message(OTHER, "B1", "not allowlisted", 3),
    ]);
    assert_eq!(
        harness.set_allowlist(&user, &[ALLOWED]).await,
        StatusCode::OK
    );

    let (status, report) = harness.import(&user).await;
    assert_eq!(status, StatusCode::OK, "import failed: {report:?}");
    assert_eq!(report.notes_created, 2, "only allowlisted chat imports");
    assert_eq!(report.chats_imported, 1);
    assert_eq!(
        report.chats_skipped, 1,
        "the other chat is seen and skipped"
    );

    assert_eq!(
        note_count(&harness.pool, user.id).await,
        2,
        "non-allowlisted chat wrote nothing"
    );

    // The same two messages are delivered again, as history sync and live
    // delivery do: the dedupe key must absorb them.
    session.push(vec![
        message(ALLOWED, "A1", "Dentist moved to Thursday", 1),
        message(ALLOWED, "A2", "Bring the insurance card", 2),
    ]);
    let (status, report) = harness.import(&user).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(report.notes_created, 0, "re-delivery must not duplicate");
    assert_eq!(note_count(&harness.pool, user.id).await, 2);

    // The text reached the note, and the note is on the whatsapp source tag, so
    // the import went through the shared tagging path rather than beside it.
    let bodies: Vec<String> = sqlx::query_scalar(
        "SELECT body FROM notes WHERE user_id = $1 AND dedupe_key LIKE 'whatsapp:%' ORDER BY body",
    )
    .bind(user.id)
    .fetch_all(&harness.pool)
    .await
    .expect("read imported notes");
    assert_eq!(
        bodies,
        vec![
            "Bring the insurance card".to_owned(),
            "Dentist moved to Thursday".to_owned()
        ]
    );

    let tag: Option<String> = sqlx::query_scalar(
        "SELECT tags.name FROM notes JOIN tags ON tags.id = notes.tag_id \
         WHERE notes.user_id = $1 AND notes.dedupe_key LIKE 'whatsapp:%' \
         GROUP BY tags.name",
    )
    .bind(user.id)
    .fetch_optional(&harness.pool)
    .await
    .expect("read tag of imported notes");
    assert_eq!(tag.as_deref(), Some("whatsapp"));
}

#[tokio::test]
async fn every_message_becomes_its_own_thread_with_one_note() {
    let Some(harness) = Harness::connect().await else {
        return;
    };
    let user = harness.user().await;
    let session = harness.open_session(&user).await;

    session.push(vec![
        message(ALLOWED, "S1", "Dinner at seven", 1),
        // Same text, different message: a second strand, not a second note in
        // the first strand, and its title must not collide.
        message(ALLOWED, "S2", "Dinner at seven", 2),
        message(ALLOWED, "S3", "See you there", 3),
        message(ALLOWED, "S4", "   ", 4),
    ]);
    assert_eq!(
        harness.set_allowlist(&user, &[ALLOWED]).await,
        StatusCode::OK
    );

    let (status, report) = harness.import(&user).await;
    assert_eq!(status, StatusCode::OK, "import failed: {report:?}");
    assert_eq!(report.notes_created, 3, "blank message is skipped");

    let threads: Vec<(Uuid, String, i64)> = sqlx::query_as(
        "SELECT t.id, t.title, count(n.id) \
         FROM threads t JOIN notes n ON n.thread_id = t.id \
         JOIN tags g ON g.id = t.tag_id \
         WHERE t.user_id = $1 AND g.name = 'whatsapp' \
         GROUP BY t.id, t.title ORDER BY t.title",
    )
    .bind(user.id)
    .fetch_all(&harness.pool)
    .await
    .expect("read imported threads");
    assert_eq!(threads.len(), 3, "one thread per non-empty message");
    assert!(
        threads.iter().all(|(_, _, notes)| *notes == 1),
        "each thread holds exactly one note: {threads:?}"
    );
    let mut titles: Vec<&str> = threads.iter().map(|(_, title, _)| title.as_str()).collect();
    titles.sort_unstable();
    assert_eq!(
        titles,
        vec!["Dinner at seven", "Dinner at seven (2)", "See you there"]
    );

    let tag_rows: i64 =
        sqlx::query_scalar("SELECT count(*) FROM tags WHERE user_id = $1 AND name = 'whatsapp'")
            .bind(user.id)
            .fetch_one(&harness.pool)
            .await
            .expect("count the source tag");
    assert_eq!(tag_rows, 1, "tag creation is idempotent and case-exact");

    // Re-delivery creates no extra note and no orphan thread.
    session.push(vec![
        message(ALLOWED, "S1", "Dinner at seven", 1),
        message(ALLOWED, "S3", "See you there", 3),
    ]);
    let (status, report) = harness.import(&user).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(report.notes_created, 0);
    let thread_count: i64 = sqlx::query_scalar("SELECT count(*) FROM threads WHERE user_id = $1")
        .bind(user.id)
        .fetch_one(&harness.pool)
        .await
        .expect("count threads");
    assert_eq!(thread_count, 3);
}

#[tokio::test]
async fn inbound_text_is_attributed_and_attachments_are_skipped_visibly() {
    let Some(harness) = Harness::connect().await else {
        return;
    };
    let user = harness.user().await;
    let session = harness.open_session(&user).await;

    session.push(vec![
        message(ALLOWED, "T1", "Pick up the parcel before 6", 7),
        attachment(ALLOWED, "T2", MediaKind::Image, 8),
        attachment(ALLOWED, "T3", MediaKind::Document, 9),
        // The same message again, as history sync and live delivery repeat it.
        message(ALLOWED, "T1", "Pick up the parcel before 6", 7),
    ]);
    assert_eq!(
        harness.set_allowlist(&user, &[ALLOWED]).await,
        StatusCode::OK
    );

    let (status, report) = harness.import(&user).await;
    assert_eq!(status, StatusCode::OK, "import failed: {report:?}");
    assert_eq!(
        report.notes_created, 1,
        "the duplicate creates no second note"
    );
    assert_eq!(
        report.media_skipped, 2,
        "attachment-only messages are counted, not dropped in silence"
    );
    assert_eq!(note_count(&harness.pool, user.id).await, 1);

    // The note belongs to the linking user, keeps the sender and the WhatsApp
    // timestamp, and carries the message text as its body.
    let row: (String, chrono::DateTime<Utc>, String, Option<String>) = sqlx::query_as(
        "SELECT body, occurred_at, user_id::text, meta->>'sender' FROM notes \
         WHERE user_id = $1 AND dedupe_key LIKE 'whatsapp:%'",
    )
    .bind(user.id)
    .fetch_one(&harness.pool)
    .await
    .expect("read the imported note");
    assert_eq!(row.0, "Pick up the parcel before 6");
    assert_eq!(
        row.1,
        Utc.with_ymd_and_hms(2026, 3, 1, 9, 7, 0)
            .single()
            .expect("valid timestamp")
    );
    assert_eq!(row.2, user.id.to_string());
    assert_eq!(row.3.as_deref(), Some("Ana"));

    // A second pass over the same buffer still writes nothing new.
    session.push(vec![
        message(ALLOWED, "T1", "Pick up the parcel before 6", 7),
        attachment(ALLOWED, "T2", MediaKind::Image, 8),
    ]);
    let (status, report) = harness.import(&user).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(report.notes_created, 0);
    assert_eq!(note_count(&harness.pool, user.id).await, 1);
}

#[tokio::test]
async fn disconnect_purges_the_stored_session_and_revokes_the_link() {
    let Some(harness) = Harness::connect().await else {
        return;
    };
    let user = harness.user().await;
    let session = harness.open_session(&user).await;
    session.push(vec![message(ALLOWED, "D1", "unrelated", 11)]);
    assert_eq!(
        harness.set_allowlist(&user, &[ALLOWED]).await,
        StatusCode::OK
    );

    // A linked account has session material at rest: the encrypted blob the
    // next start would restore from.
    sqlx::query(
        "INSERT INTO connector_secrets (connector_id, user_id, ciphertext) \
         SELECT id, user_id, '\\x00'::bytea FROM connectors \
         WHERE user_id = $1 AND kind = 'whatsapp'",
    )
    .bind(user.id)
    .execute(&harness.pool)
    .await
    .expect("seed a stored session");

    assert_eq!(harness.disconnect(&user).await, StatusCode::OK);

    // Read the database afterwards: the tokens are gone, and the row says so.
    let stored: i64 =
        sqlx::query_scalar("SELECT count(*) FROM connector_secrets WHERE user_id = $1")
            .bind(user.id)
            .fetch_one(&harness.pool)
            .await
            .expect("count stored sessions");
    assert_eq!(stored, 0, "disconnect must purge the session material");

    let (status, last_error): (String, Option<String>) = sqlx::query_as(
        "SELECT status::text, last_error FROM connectors \
         WHERE user_id = $1 AND kind = 'whatsapp'",
    )
    .bind(user.id)
    .fetch_one(&harness.pool)
    .await
    .expect("read connector row");
    assert_eq!(status, "disconnected");
    assert!(last_error.is_none(), "a clean disconnect clears the error");

    // The forgotten session cannot be used to import: the next call finds no
    // live link.
    let request = Request::builder()
        .method("POST")
        .uri("/api/v1/whatsapp/import")
        .header(header::COOKIE, &user.cookie)
        .body(Body::empty())
        .expect("build import request");
    let status = harness
        .app
        .clone()
        .oneshot(request)
        .await
        .expect("router response")
        .status();
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn a_failed_bridge_marks_the_row_and_retry_recovers_it() {
    let Some(harness) = Harness::connect().await else {
        return;
    };
    let user = harness.user().await;
    let session = harness.open_session(&user).await;
    session.push(vec![message(ALLOWED, "F1", "keep me", 12)]);
    assert_eq!(
        harness.set_allowlist(&user, &[ALLOWED]).await,
        StatusCode::OK
    );
    let (status, report) = harness.import(&user).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(report.notes_created, 1);

    // The transport dies on its own: the phone unlinked this device.
    let reason = "the phone unlinked this device";
    session.fail(reason);

    let (status, body) = harness.status(&user).await;
    assert_eq!(status, StatusCode::OK);
    match &body.state {
        WhatsAppLinkState::Failed { reason: said } => assert_eq!(said, reason),
        other => panic!("expected a failure state, got {other:?}"),
    }
    assert_eq!(body.last_error.as_deref(), Some(reason));
    // Nothing else degrades: the allowlist, the chat list and the notes stay.
    assert_eq!(body.allowlist, vec![ALLOWED.to_owned()]);
    assert_eq!(note_count(&harness.pool, user.id).await, 1);

    // The row records the failure, so a restart cannot silently look healthy.
    let (row_status, row_error): (String, Option<String>) = sqlx::query_as(
        "SELECT status::text, last_error FROM connectors \
         WHERE user_id = $1 AND kind = 'whatsapp'",
    )
    .bind(user.id)
    .fetch_one(&harness.pool)
    .await
    .expect("read connector row");
    assert_eq!(row_status, "error");
    assert_eq!(row_error.as_deref(), Some(reason));

    // Retry pairing replaces the dead session and the row comes back healthy.
    assert_eq!(harness.pair(&user).await, StatusCode::OK);
    let (status, body) = harness.status(&user).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body.state, WhatsAppLinkState::Linked);
    let (row_status, row_error): (String, Option<String>) = sqlx::query_as(
        "SELECT status::text, last_error FROM connectors \
         WHERE user_id = $1 AND kind = 'whatsapp'",
    )
    .bind(user.id)
    .fetch_one(&harness.pool)
    .await
    .expect("read connector row");
    assert_eq!(row_status, "connected");
    assert!(row_error.is_none(), "a recovered link clears the error");
}

#[tokio::test]
async fn a_pair_request_without_a_phone_keeps_the_configured_number() {
    let Some(harness) = Harness::connect().await else {
        return;
    };
    let user = harness.user().await;
    harness.factory.configure("15551230000");
    let session = harness.open_session(&user).await;

    assert_eq!(harness.pair(&user).await, StatusCode::OK);
    assert_eq!(
        session.paired_with().as_deref(),
        Some("15551230000"),
        "a bodyless request pairs with the number the deploy configured"
    );
}

#[tokio::test]
async fn a_pair_request_pairs_with_the_number_it_names() {
    let Some(harness) = Harness::connect().await else {
        return;
    };
    let user = harness.user().await;
    harness.factory.configure("15551230000");
    let session = harness.open_session(&user).await;

    assert_eq!(
        harness
            .pair_with_body(&user, r#"{"phone": "+1 (612) 555-0100"}"#)
            .await,
        StatusCode::OK
    );
    assert_eq!(
        session.paired_with().as_deref(),
        Some("16125550100"),
        "the number in the body wins, in digits"
    );
}

#[tokio::test]
async fn a_pair_request_refuses_a_number_that_is_not_one() {
    let Some(harness) = Harness::connect().await else {
        return;
    };
    let user = harness.user().await;
    harness.factory.configure("15551230000");
    let session = harness.open_session(&user).await;

    assert_eq!(
        harness.pair_with_body(&user, r#"{"phone": "abc"}"#).await,
        StatusCode::BAD_REQUEST,
        "a number that cannot be dialled is the caller's mistake"
    );
    assert_eq!(
        session.paired_with().as_deref(),
        Some("15551230000"),
        "a refused number leaves the pairing alone"
    );
}

#[tokio::test]
async fn a_stored_link_survives_a_restart_as_needs_sign_in() {
    let Some(harness) = Harness::connect().await else {
        return;
    };
    let user = harness.user().await;
    assert_eq!(
        harness.set_allowlist(&user, &[ALLOWED]).await,
        StatusCode::OK
    );
    // What the previous process left behind: a row that said connected, and no
    // live session in this one, because the transport lived in memory.
    sqlx::query(
        "UPDATE connectors SET status = 'connected', last_error = NULL \
         WHERE user_id = $1 AND kind = 'whatsapp'",
    )
    .bind(user.id)
    .execute(&harness.pool)
    .await
    .expect("seed the stored link state");

    let (status, body) = harness.status(&user).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body.state,
        WhatsAppLinkState::Unlinked,
        "without a session the row must not claim to be linked"
    );
    let error = body.last_error.expect("the row explains what happened");
    assert!(
        error.contains("restart"),
        "the explanation names the restart: {error}"
    );

    // The repair is written once, so the next read does not say connected again.
    let row_status: String = sqlx::query_scalar(
        "SELECT status::text FROM connectors WHERE user_id = $1 AND kind = 'whatsapp'",
    )
    .bind(user.id)
    .fetch_one(&harness.pool)
    .await
    .expect("read connector row");
    assert_eq!(row_status, "needs_sign_in");
}

#[tokio::test]
async fn a_parked_session_reopens_once_on_status() {
    let Some(harness) = Harness::connect().await else {
        return;
    };
    let user = harness.user().await;
    let row = strands_server::whatsapp::store::connector(&harness.pool, user.id)
        .await
        .expect("connector row");
    let cipher = SessionCipher::from_bytes(&[7u8; 32]).expect("valid test key");
    strands_server::whatsapp::store::save_session(
        &harness.pool,
        row.id,
        user.id,
        &cipher,
        b"parked",
    )
    .await
    .expect("store parked session");
    strands_server::whatsapp::store::set_status(
        &harness.pool,
        row.id,
        "connected",
        Some("stale error"),
    )
    .await
    .expect("seed connected row");
    strands_server::whatsapp::store::upsert_chat(
        &harness.pool,
        user.id,
        &ChatSummary {
            jid: Jid::parse(ALLOWED).expect("valid jid"),
            display_name: Some("Ana".to_owned()),
            is_group: false,
        },
    )
    .await
    .expect("store chat");
    // Simulate a restart: the row and parked session survive, the map does not.
    harness.whatsapp.forget(user.id);

    harness.factory.open_delay_ms.store(50, Ordering::SeqCst);
    let (first, second) = tokio::join!(harness.status(&user), harness.status(&user));
    harness.factory.open_delay_ms.store(0, Ordering::SeqCst);

    assert_eq!(first.0, StatusCode::OK);
    assert_eq!(second.0, StatusCode::OK);
    assert_eq!(
        first.1.state,
        WhatsAppLinkState::Linked,
        "a parked session reopens as linked"
    );
    assert_eq!(second.1.state, WhatsAppLinkState::Linked);
    assert!(
        first.1.chats.iter().any(|chat| chat.jid == ALLOWED),
        "stored chats survive the restart"
    );
    assert_eq!(
        harness.factory.opens.load(Ordering::SeqCst),
        1,
        "concurrent status polls open the parked session once"
    );

    let after = strands_server::whatsapp::store::connector(&harness.pool, user.id)
        .await
        .expect("connector row");
    assert_eq!(after.status, "connected");
    assert_eq!(after.last_error, None, "stale error is cleared");
}

#[tokio::test]
async fn a_session_blob_round_trips_through_the_store() {
    let Some(harness) = Harness::connect().await else {
        return;
    };
    let user = harness.user().await;
    let row = strands_server::whatsapp::store::connector(&harness.pool, user.id)
        .await
        .expect("connector row");
    let cipher = SessionCipher::from_bytes(&[7u8; 32]).expect("valid test key");
    let first = b"first parked session image";
    let second = b"second parked session image";

    strands_server::whatsapp::store::save_session(&harness.pool, row.id, user.id, &cipher, first)
        .await
        .expect("store first session");
    assert_eq!(
        strands_server::whatsapp::store::load_session(&harness.pool, row.id, &cipher)
            .await
            .expect("load first session"),
        Some(first.to_vec())
    );

    strands_server::whatsapp::store::save_session(&harness.pool, row.id, user.id, &cipher, second)
        .await
        .expect("replace session");
    assert_eq!(
        strands_server::whatsapp::store::load_session(&harness.pool, row.id, &cipher)
            .await
            .expect("load replaced session"),
        Some(second.to_vec()),
        "the latest parked session replaces the previous one"
    );
}

#[tokio::test]
async fn a_pair_retry_that_cannot_reopen_the_parked_session_marks_the_row_error() {
    let Some(harness) = Harness::connect().await else {
        return;
    };
    let user = harness.user().await;
    let row = strands_server::whatsapp::store::connector(&harness.pool, user.id)
        .await
        .expect("connector row");
    let cipher = SessionCipher::from_bytes(&[7u8; 32]).expect("valid test key");
    strands_server::whatsapp::store::save_session(
        &harness.pool,
        row.id,
        user.id,
        &cipher,
        b"parked",
    )
    .await
    .expect("store parked session");
    strands_server::whatsapp::store::set_status(&harness.pool, row.id, "connected", None)
        .await
        .expect("seed connected row");
    harness.whatsapp.forget(user.id);
    harness.factory.fail_opens.store(true, Ordering::SeqCst);

    let status = harness.pair(&user).await;
    harness.factory.fail_opens.store(false, Ordering::SeqCst);

    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    let after = strands_server::whatsapp::store::connector(&harness.pool, user.id)
        .await
        .expect("connector row");
    assert_eq!(after.status, "error");
    assert_eq!(
        after.last_error.as_deref(),
        Some("WhatsApp transport failed: boom"),
        "the reopen failure is persisted before the request returns"
    );
}

#[tokio::test]
async fn import_without_allowlist_writes_nothing() {
    let Some(harness) = Harness::connect().await else {
        return;
    };
    let user = harness.user().await;
    let session = harness.open_session(&user).await;
    session.push(vec![message(ALLOWED, "C1", "unrequested", 4)]);

    let (status, report) = harness.import(&user).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(report.notes_created, 0, "default allowlist is empty");
    assert!(
        report.allowlist_empty,
        "no chat has ever been picked, so the report says so plainly"
    );
    assert_eq!(
        report.chats_skipped, 0,
        "a truly empty allowlist reads as \"nothing picked yet\", not a skip headline"
    );
    assert_eq!(note_count(&harness.pool, user.id).await, 0);
}

#[tokio::test]
async fn allowlist_empty_flag_is_true_only_when_the_allowlist_is_truly_empty() {
    let Some(harness) = Harness::connect().await else {
        return;
    };
    let user = harness.user().await;
    let session = harness.open_session(&user).await;

    // Nothing has been picked yet: the report says so, and the skip count
    // does not read like a fault.
    session.push(vec![message(ALLOWED, "E1", "unpicked", 10)]);
    let (status, report) = harness.import(&user).await;
    assert_eq!(status, StatusCode::OK);
    assert!(report.allowlist_empty, "the allowlist has no entries yet");
    assert_eq!(report.chats_skipped, 0);
    assert_eq!(report.notes_created, 0);

    // One chat picked, another seen but not picked: the allowlist is no
    // longer empty, so the real skip count comes back.
    assert_eq!(
        harness.set_allowlist(&user, &[ALLOWED]).await,
        StatusCode::OK
    );
    session.push(vec![
        message(ALLOWED, "E2", "picked", 11),
        message(OTHER, "E3", "not picked", 12),
    ]);
    let (status, report) = harness.import(&user).await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        !report.allowlist_empty,
        "a chat has been picked, so this is a real skip, not an empty allowlist"
    );
    assert_eq!(report.chats_skipped, 1);
    assert_eq!(report.notes_created, 1);
}

#[tokio::test]
async fn allowlist_put_then_get_returns_the_same_set() {
    let Some(harness) = Harness::connect().await else {
        return;
    };
    let user = harness.user().await;
    let _session = harness.open_session(&user).await;

    assert_eq!(
        harness.set_allowlist(&user, &[ALLOWED, OTHER]).await,
        StatusCode::OK
    );
    let (status, body) = harness.status(&user).await;
    assert_eq!(status, StatusCode::OK);
    let mut listed = body.allowlist.clone();
    listed.sort();
    let mut expected = vec![ALLOWED.to_owned(), OTHER.to_owned()];
    expected.sort();
    assert_eq!(listed, expected, "PUT then GET keeps both jids");

    assert_eq!(harness.set_allowlist(&user, &[OTHER]).await, StatusCode::OK);
    let (_, body) = harness.status(&user).await;
    assert_eq!(body.allowlist, vec![OTHER.to_owned()]);

    assert_eq!(harness.set_allowlist(&user, &[]).await, StatusCode::OK);
    let (_, body) = harness.status(&user).await;
    assert!(body.allowlist.is_empty());
}

#[tokio::test]
async fn two_chat_selection_imports_only_those_chats() {
    let Some(harness) = Harness::connect().await else {
        return;
    };
    let user = harness.user().await;
    let session = harness.open_session(&user).await;
    let unpicked = "15550300@s.whatsapp.net";

    session.push(vec![
        message(ALLOWED, "P1", "picked direct", 20),
        message(OTHER, "P2", "picked other", 21),
        message(unpicked, "P3", "never picked", 22),
    ]);
    assert_eq!(
        harness.set_allowlist(&user, &[ALLOWED, OTHER]).await,
        StatusCode::OK
    );

    let (status, report) = harness.import(&user).await;
    assert_eq!(status, StatusCode::OK, "import failed: {report:?}");
    assert_eq!(report.chats_imported, 2);
    assert_eq!(report.chats_skipped, 1);
    assert_eq!(report.notes_created, 2);
    assert!(!report.allowlist_empty);

    let bodies: Vec<String> = sqlx::query_scalar(
        "SELECT body FROM notes WHERE user_id = $1 AND dedupe_key LIKE 'whatsapp:%' ORDER BY body",
    )
    .bind(user.id)
    .fetch_all(&harness.pool)
    .await
    .expect("read imported notes");
    assert_eq!(
        bodies,
        vec!["picked direct".to_owned(), "picked other".to_owned()],
        "only the two selected chats' messages were written"
    );
}

#[tokio::test]
async fn status_lists_every_chat_with_member_count_even_when_the_allowlist_is_empty() {
    let Some(harness) = Harness::connect().await else {
        return;
    };
    let user = harness.user().await;
    let session = harness.open_session(&user).await;

    let group = Jid::parse("120363@g.us").expect("valid group jid");
    session.chats.lock().expect("chats lock").extend([
        ChatSummary {
            jid: Jid::parse(ALLOWED).expect("valid jid"),
            display_name: Some("Direct".to_owned()),
            is_group: false,
        },
        ChatSummary {
            jid: group.clone(),
            display_name: Some("Group".to_owned()),
            is_group: true,
        },
    ]);
    session.push(vec![
        BufferedMessage {
            jid: group.clone(),
            message_id: "G1".to_owned(),
            sent_at: Utc
                .with_ymd_and_hms(2026, 3, 1, 9, 0, 0)
                .single()
                .expect("valid timestamp"),
            from_me: false,
            sender: Some("Alice".to_owned()),
            body: "hi".to_owned(),
            media: None,
        },
        BufferedMessage {
            jid: group.clone(),
            message_id: "G2".to_owned(),
            sent_at: Utc
                .with_ymd_and_hms(2026, 3, 1, 9, 1, 0)
                .single()
                .expect("valid timestamp"),
            from_me: false,
            sender: Some("Bob".to_owned()),
            body: "yo".to_owned(),
            media: None,
        },
    ]);

    // No allowlist has ever been set: the index must still return every chat
    // the phone reports, each with its allowed flag and member_count.
    let (status, body) = harness.status(&user).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body.chats.len(), 2, "every chat is listed, picked or not");

    let direct = body
        .chats
        .iter()
        .find(|chat| chat.jid == ALLOWED)
        .expect("direct chat is listed");
    assert!(!direct.allowed, "nothing is picked yet");
    assert_eq!(direct.member_count, 2, "a direct chat is always two people");

    let group_chat = body
        .chats
        .iter()
        .find(|chat| chat.jid == group.to_string())
        .expect("group chat is listed");
    assert!(!group_chat.allowed, "nothing is picked yet");
    assert_eq!(
        group_chat.member_count, 2,
        "member_count counts the distinct senders observed so far"
    );
}

#[tokio::test]
async fn import_without_a_paired_session_is_rejected() {
    let Some(harness) = Harness::connect().await else {
        return;
    };
    let user = harness.user().await;

    let request = Request::builder()
        .method("POST")
        .uri("/api/v1/whatsapp/import")
        .header(header::COOKIE, &user.cookie)
        .body(Body::empty())
        .expect("build import request");
    let status = harness
        .app
        .clone()
        .oneshot(request)
        .await
        .expect("router response")
        .status();
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn whatsapp_endpoints_require_a_session() {
    let Some(harness) = Harness::connect().await else {
        return;
    };

    // No cookie at all: the extractor answers before any handler runs, on every
    // endpoint, because there is nothing a caller could name to reach another
    // account (no user id or connector id appears in any path).
    for (method, uri) in [
        ("GET", "/api/v1/whatsapp"),
        ("POST", "/api/v1/whatsapp/pair"),
        ("PUT", "/api/v1/whatsapp/allowlist"),
        ("POST", "/api/v1/whatsapp/import"),
        ("POST", "/api/v1/whatsapp/sync"),
        ("POST", "/api/v1/whatsapp/disconnect"),
        ("POST", "/api/v1/whatsapp/chats"),
    ] {
        let request = Request::builder()
            .method(method)
            .uri(uri)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from("{}"))
            .expect("build request");
        let status = harness
            .app
            .clone()
            .oneshot(request)
            .await
            .expect("router response")
            .status();
        assert_eq!(
            status,
            StatusCode::UNAUTHORIZED,
            "{method} {uri} must reject an anonymous caller"
        );
    }
}

#[tokio::test]
async fn add_chat_by_number_allowlists_it_and_is_idempotent() {
    let Some(harness) = Harness::connect().await else {
        return;
    };
    let user = harness.user().await;
    harness.open_session(&user).await;

    let (status, body) = harness.add_chat(&user, "+1 (555) 123-4567", None).await;
    assert_eq!(status, StatusCode::OK, "add chat failed: {body:?}");
    let jid = "15551234567@s.whatsapp.net";
    assert_eq!(body.allowlist, vec![jid.to_owned()]);
    let chat = body
        .chats
        .iter()
        .find(|chat| chat.jid == jid)
        .expect("added chat is listed");
    assert_eq!(chat.display_name.as_deref(), Some("15551234567"));
    assert!(chat.allowed, "an added number is allowlisted immediately");

    // Adding the same number again renames rather than duplicating.
    let (status, body) = harness.add_chat(&user, jid, Some("Ana")).await;
    assert_eq!(status, StatusCode::OK, "re-add failed: {body:?}");
    assert_eq!(body.allowlist, vec![jid.to_owned()], "no duplicate entry");
    let chats: Vec<_> = body.chats.iter().filter(|chat| chat.jid == jid).collect();
    assert_eq!(chats.len(), 1, "re-adding must not duplicate the chat");
    assert_eq!(chats[0].display_name.as_deref(), Some("Ana"));
}

#[tokio::test]
async fn add_chat_rejects_junk_numbers() {
    let Some(harness) = Harness::connect().await else {
        return;
    };
    let user = harness.user().await;
    harness.open_session(&user).await;

    let request = Request::builder()
        .method("POST")
        .uri("/api/v1/whatsapp/chats")
        .header(header::COOKIE, &user.cookie)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            serde_json::to_vec(&WhatsAppAddChat {
                number: "not a number".to_owned(),
                display_name: None,
            })
            .expect("encode add chat"),
        ))
        .expect("build add chat request");
    let status = harness
        .app
        .clone()
        .oneshot(request)
        .await
        .expect("router response")
        .status();
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn allowlist_and_import_are_scoped_to_the_caller() {
    let Some(harness) = Harness::connect().await else {
        return;
    };
    let first = harness.user().await;
    let second = harness.user().await;

    // Both accounts are paired and both see the same chat; only the first
    // allowlists it. If any part of the path leaked the account, the second
    // import would pick up the first account's allowlist.
    let first_session = harness.open_session(&first).await;
    let second_session = harness.open_session(&second).await;
    first_session.push(vec![message(ALLOWED, "S1", "only for the first", 5)]);
    second_session.push(vec![message(ALLOWED, "S2", "only for the second", 6)]);
    assert_eq!(
        harness.set_allowlist(&first, &[ALLOWED]).await,
        StatusCode::OK
    );

    let (status, report) = harness.import(&second).await;
    assert_eq!(status, StatusCode::OK, "import failed: {report:?}");
    assert_eq!(
        report.notes_created, 0,
        "second account allowlisted nothing"
    );
    assert_eq!(note_count(&harness.pool, second.id).await, 0);

    let (status, report) = harness.import(&first).await;
    assert_eq!(status, StatusCode::OK, "import failed: {report:?}");
    assert_eq!(report.notes_created, 1);
    assert_eq!(note_count(&harness.pool, first.id).await, 1);
}
