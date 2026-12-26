//! WhatsApp connector acceptance: allowlisted chats import, nothing else does.
//!
//! The bridge is exercised through its fake transport so the import rules can
//! be checked without a phone: the fake session is the same trait the live
//! client implements, so what passes here is the code the live path runs.

mod common;

use std::collections::{HashMap, HashSet};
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
    IdentityState, ImportJob, ImportJobAccepted, ImportJobIssueLevel, ImportJobStatus,
    WhatsAppAddChat, WhatsAppAllowlist, WhatsAppChatBackfill, WhatsAppLinkState, WhatsAppMembers,
    WhatsAppMembersRequest, WhatsAppMembersState, WhatsAppStatus,
};
use strands_core::{Registry as CoreRegistry, UserId};
use strands_server::app::{AppState, router};
use strands_server::auth::identity::BoxFuture;
use strands_server::auth::{AuthError, ConsentRequest, Identity, IdentityProvider};
use strands_server::config::AuthConfig;
use strands_server::llm::{BoxFuture as LlmFuture, LlmError};
use strands_server::tagging::{ImageInput, TagItem, Tagger};
use strands_server::whatsapp::bridge::{
    BufferedMessage, ChatSummary, GroupMember, Jid, LinkState, MediaKind, Registry, SessionFactory,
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
    /// Preloaded LID→PN mappings this fake bridge can resolve.
    lid_mappings: Mutex<HashMap<Jid, Jid>>,
    /// LIDs whose lookup should fail, simulating an offline transport.
    resolve_failures: Mutex<HashSet<Jid>>,
    resolve_calls: AtomicUsize,
    resolve_in_flight: AtomicUsize,
    resolve_max_in_flight: AtomicUsize,
    /// Optional barrier so a test can observe status while lookup is in flight.
    resolve_gate: Mutex<Option<Arc<tokio::sync::Semaphore>>>,
    /// Canned group rosters this fake bridge reports.
    group_rosters: Mutex<HashMap<Jid, Vec<GroupMember>>>,
    /// Groups whose roster lookup should fail, simulating an offline transport.
    group_failures: Mutex<HashSet<Jid>>,
    group_calls: AtomicUsize,
    group_gate: Mutex<Option<Arc<tokio::sync::Semaphore>>>,
    /// Sync failures and the barrier a test uses to hold a sync in flight.
    sync_failure: Mutex<Option<String>>,
    sync_gate: Mutex<Option<Arc<tokio::sync::Semaphore>>>,
    sync_calls: AtomicUsize,
}

impl FakeSession {
    fn linked() -> Self {
        Self {
            state: Mutex::new(LinkState::Linked),
            chats: Mutex::new(Vec::new()),
            buffer: Mutex::new(Vec::new()),
            pair_phone: Mutex::new(None),
            lid_mappings: Mutex::new(HashMap::new()),
            resolve_failures: Mutex::new(HashSet::new()),
            resolve_calls: AtomicUsize::new(0),
            resolve_in_flight: AtomicUsize::new(0),
            resolve_max_in_flight: AtomicUsize::new(0),
            resolve_gate: Mutex::new(None),
            group_rosters: Mutex::new(HashMap::new()),
            group_failures: Mutex::new(HashSet::new()),
            group_calls: AtomicUsize::new(0),
            group_gate: Mutex::new(None),
            sync_failure: Mutex::new(None),
            sync_gate: Mutex::new(None),
            sync_calls: AtomicUsize::new(0),
        }
    }

    fn fail_sync(&self, reason: Option<&str>) {
        *self.sync_failure.lock().expect("sync failure lock") = reason.map(str::to_owned);
    }

    fn hold_sync(&self) -> Arc<tokio::sync::Semaphore> {
        let gate = Arc::new(tokio::sync::Semaphore::new(0));
        *self.sync_gate.lock().expect("sync gate lock") = Some(Arc::clone(&gate));
        gate
    }

    fn sync_calls(&self) -> usize {
        self.sync_calls.load(Ordering::SeqCst)
    }

    fn preload_group(&self, jid: &str, members: Vec<GroupMember>) {
        self.group_rosters
            .lock()
            .expect("group rosters lock")
            .insert(Jid::parse(jid).expect("valid group jid"), members);
    }

    fn fail_group(&self, jid: &str, should_fail: bool) {
        let jid = Jid::parse(jid).expect("valid group jid");
        let mut failures = self.group_failures.lock().expect("group failures lock");
        if should_fail {
            failures.insert(jid);
        } else {
            failures.remove(&jid);
        }
    }

    fn hold_group(&self) -> Arc<tokio::sync::Semaphore> {
        let gate = Arc::new(tokio::sync::Semaphore::new(0));
        *self.group_gate.lock().expect("group gate lock") = Some(Arc::clone(&gate));
        gate
    }

    fn group_calls(&self) -> usize {
        self.group_calls.load(Ordering::SeqCst)
    }

    fn preload_mapping(&self, lid: &str, pn: &str) {
        self.lid_mappings.lock().expect("lid mappings lock").insert(
            Jid::parse(lid).expect("valid lid"),
            Jid::parse(pn).expect("valid pn"),
        );
    }

    fn fail_resolution(&self, lid: &str, should_fail: bool) {
        let lid = Jid::parse(lid).expect("valid lid");
        let mut failures = self.resolve_failures.lock().expect("resolve failures lock");
        if should_fail {
            failures.insert(lid);
        } else {
            failures.remove(&lid);
        }
    }

    fn hold_resolution(&self) -> Arc<tokio::sync::Semaphore> {
        let gate = Arc::new(tokio::sync::Semaphore::new(0));
        *self.resolve_gate.lock().expect("resolve gate lock") = Some(Arc::clone(&gate));
        gate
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

    fn resolve_lid(&self, jid: Jid) -> BoxFuture<'_, Result<Option<Jid>, WhatsAppError>> {
        Box::pin(async move {
            self.resolve_calls.fetch_add(1, Ordering::SeqCst);
            let in_flight = self.resolve_in_flight.fetch_add(1, Ordering::SeqCst) + 1;
            self.resolve_max_in_flight
                .fetch_max(in_flight, Ordering::SeqCst);
            let gate = self.resolve_gate.lock().expect("resolve gate lock").clone();
            let _permit = if let Some(gate) = gate.as_ref() {
                Some(gate.acquire().await.expect("test gate is never closed"))
            } else {
                None
            };
            let result = if self
                .resolve_failures
                .lock()
                .expect("resolve failures lock")
                .contains(&jid)
            {
                Err(WhatsAppError::Transport("lookup offline".to_owned()))
            } else {
                Ok(self
                    .lid_mappings
                    .lock()
                    .expect("lid mappings lock")
                    .get(&jid)
                    .cloned())
            };
            self.resolve_in_flight.fetch_sub(1, Ordering::SeqCst);
            result
        })
    }

    fn group_members(&self, jid: Jid) -> BoxFuture<'_, Result<Vec<GroupMember>, WhatsAppError>> {
        Box::pin(async move {
            self.group_calls.fetch_add(1, Ordering::SeqCst);
            let gate = self.group_gate.lock().expect("group gate lock").clone();
            let _permit = if let Some(gate) = gate.as_ref() {
                Some(gate.acquire().await.expect("test gate is never closed"))
            } else {
                None
            };
            if self
                .group_failures
                .lock()
                .expect("group failures lock")
                .contains(&jid)
            {
                return Err(WhatsAppError::Transport("group lookup offline".to_owned()));
            }
            Ok(self
                .group_rosters
                .lock()
                .expect("group rosters lock")
                .get(&jid)
                .cloned()
                .unwrap_or_default())
        })
    }

    fn peek(&self) -> Vec<BufferedMessage> {
        self.buffer.lock().expect("buffer lock").clone()
    }

    fn consume(&self, messages: &[(Jid, String)]) -> Vec<BufferedMessage> {
        let targets: HashSet<(&str, &str)> = messages
            .iter()
            .map(|(jid, message_id)| (jid.as_str(), message_id.as_str()))
            .collect();
        let mut buffer = self.buffer.lock().expect("buffer lock");
        let mut consumed = Vec::new();
        buffer.retain(|message| {
            if targets.contains(&(message.jid.as_str(), message.message_id.as_str())) {
                consumed.push(message.clone());
                false
            } else {
                true
            }
        });
        consumed
    }

    fn drain(&self) -> Vec<BufferedMessage> {
        std::mem::take(&mut *self.buffer.lock().expect("buffer lock"))
    }

    fn sync(&self) -> BoxFuture<'_, Result<(), WhatsAppError>> {
        Box::pin(async move {
            self.sync_calls.fetch_add(1, Ordering::SeqCst);
            let gate = self.sync_gate.lock().expect("sync gate lock").clone();
            if let Some(gate) = gate {
                gate.acquire().await.expect("sync gate permit").forget();
            }
            match self.sync_failure.lock().expect("sync failure lock").clone() {
                Some(reason) => Err(WhatsAppError::Transport(reason)),
                None => Ok(()),
            }
        })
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

/// Deterministic stand-in for the model that classifies message text. It
/// records every batch it is handed, so tests can prove a duplicate redelivery
/// never reaches it, and answers a fixed name or numbered names.
struct FakeTagger {
    calls: Mutex<Vec<Vec<String>>>,
    fail: bool,
    numbered: bool,
    fixed: String,
    next_topic: AtomicUsize,
    /// Optional barrier a test drops to hold classification in flight.
    gate: Mutex<Option<Arc<tokio::sync::Semaphore>>>,
}

impl FakeTagger {
    fn new() -> Self {
        Self::named("Food")
    }

    fn named(name: &str) -> Self {
        Self {
            calls: Mutex::new(Vec::new()),
            fail: false,
            numbered: false,
            fixed: name.to_owned(),
            next_topic: AtomicUsize::new(0),
            gate: Mutex::new(None),
        }
    }

    fn failing() -> Self {
        Self {
            fail: true,
            ..Self::new()
        }
    }

    fn numbered() -> Self {
        Self {
            numbered: true,
            ..Self::new()
        }
    }

    fn hold_assignments(&self) -> Arc<tokio::sync::Semaphore> {
        let gate = Arc::new(tokio::sync::Semaphore::new(0));
        *self.gate.lock().expect("tagger gate lock") = Some(Arc::clone(&gate));
        gate
    }

    fn call_count(&self) -> usize {
        self.calls.lock().expect("tagger calls lock").len()
    }

    fn seen(&self) -> Vec<Vec<String>> {
        self.calls.lock().expect("tagger calls lock").clone()
    }
}

impl Tagger for FakeTagger {
    fn model_alias(&self) -> &str {
        "test/fake-tagger"
    }

    fn assign<'a>(
        &'a self,
        _existing: &'a [String],
        items: &'a [TagItem],
    ) -> LlmFuture<'a, Result<Vec<String>, LlmError>> {
        Box::pin(async move {
            self.calls
                .lock()
                .expect("tagger calls lock")
                .push(items.iter().map(|item| item.body.clone()).collect());
            let gate = self.gate.lock().expect("tagger gate lock").clone();
            if let Some(gate) = gate {
                gate.acquire().await.expect("tagger gate permit").forget();
            }
            if self.fail {
                return Err(LlmError::Request("fake tagger unavailable".into()));
            }
            Ok(items
                .iter()
                .map(|_| {
                    if self.numbered {
                        format!(
                            "Topic {}",
                            self.next_topic.fetch_add(1, Ordering::SeqCst) + 1
                        )
                    } else {
                        self.fixed.clone()
                    }
                })
                .collect())
        })
    }

    fn assign_image<'a>(
        &'a self,
        _existing: &'a [String],
        _image: ImageInput<'a>,
    ) -> LlmFuture<'a, Result<String, LlmError>> {
        Box::pin(async move { Ok("Photo".to_owned()) })
    }
}

struct Harness {
    pool: PgPool,
    app: Router,
    factory: Arc<FakeFactory>,
    whatsapp: Arc<Registry>,
    tagger: Arc<FakeTagger>,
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
        Self::connect_with(Arc::new(FakeTagger::new())).await
    }

    async fn connect_with(tagger: Arc<FakeTagger>) -> Option<Self> {
        let pool = common::connect("whatsapp_import").await?;
        let factory = Arc::new(FakeFactory::new());
        let whatsapp = Arc::new(Registry::new(factory.clone()));
        let cipher =
            Arc::new(SessionCipher::from_bytes(&[7u8; 32]).expect("32-byte test key is valid"));
        let mut registry = CoreRegistry::new();
        registry.register(strands_server::connectors::WhatsAppConnector::new(
            pool.clone(),
            Some(whatsapp.clone()),
        ));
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
            Arc::new(registry),
            Arc::new(strands_server::summary::LiteLlmSummarizer::new(
                strands_server::llm::LiteLlmClient::new("http://unused.invalid", "unused"),
            )),
        )
        .with_tagger(tagger.clone())
        .with_whatsapp(whatsapp.clone(), cipher);
        Some(Self {
            pool,
            app: router(state),
            factory,
            whatsapp,
            tagger,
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

    async fn chat_members(&self, user: &User, jid: &str) -> (StatusCode, WhatsAppMembers) {
        let response = self
            .app
            .clone()
            .oneshot(members_request(&user.cookie, jid))
            .await
            .expect("router response");
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
            .await
            .expect("read members body");
        let members = serde_json::from_slice(&bytes).unwrap_or_else(|error| {
            panic!(
                "decode members response ({status}): {error}: {}",
                String::from_utf8_lossy(&bytes)
            )
        });
        (status, members)
    }

    async fn chat_members_status(&self, user: &User, jid: &str) -> StatusCode {
        self.app
            .clone()
            .oneshot(members_request(&user.cookie, jid))
            .await
            .expect("router response")
            .status()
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

    async fn import_response(&self, user: &User) -> (StatusCode, Vec<u8>) {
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
        (status, bytes.to_vec())
    }

    async fn import(&self, user: &User) -> (StatusCode, ImportJob) {
        let (status, bytes) = self.import_response(user).await;
        assert_eq!(
            status,
            StatusCode::ACCEPTED,
            "import enqueue body: {}",
            String::from_utf8_lossy(&bytes)
        );
        let accepted: ImportJobAccepted = serde_json::from_slice(&bytes).unwrap_or_else(|error| {
            panic!(
                "decode import accepted ({status}): {error}: {}",
                String::from_utf8_lossy(&bytes)
            )
        });
        let job = self.wait_job(user, accepted.job_id).await;
        (StatusCode::ACCEPTED, job)
    }

    async fn job_response(&self, user: &User, job_id: Uuid) -> (StatusCode, Vec<u8>) {
        let request = Request::builder()
            .uri(format!("/api/v1/connectors/whatsapp/jobs/{job_id}"))
            .header(header::COOKIE, &user.cookie)
            .body(Body::empty())
            .expect("build job request");
        let response = self
            .app
            .clone()
            .oneshot(request)
            .await
            .expect("router response");
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
            .await
            .expect("read job body");
        (status, bytes.to_vec())
    }

    async fn job(&self, user: &User, job_id: Uuid) -> (StatusCode, ImportJob) {
        let (status, bytes) = self.job_response(user, job_id).await;
        let job = serde_json::from_slice(&bytes).unwrap_or_else(|error| {
            panic!(
                "decode job ({status}): {error}: {}",
                String::from_utf8_lossy(&bytes)
            )
        });
        (status, job)
    }

    async fn latest_job(&self, user: &User) -> (StatusCode, ImportJob) {
        let request = Request::builder()
            .uri("/api/v1/connectors/whatsapp/jobs/latest")
            .header(header::COOKIE, &user.cookie)
            .body(Body::empty())
            .expect("build latest job request");
        let response = self
            .app
            .clone()
            .oneshot(request)
            .await
            .expect("router response");
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
            .await
            .expect("read latest job body");
        let job = serde_json::from_slice(&bytes).unwrap_or_else(|error| {
            panic!(
                "decode latest job ({status}): {error}: {}",
                String::from_utf8_lossy(&bytes)
            )
        });
        (status, job)
    }

    async fn cancel_job(&self, user: &User, job_id: Uuid) -> (StatusCode, ImportJob) {
        let request = Request::builder()
            .method("POST")
            .uri(format!("/api/v1/connectors/whatsapp/jobs/{job_id}/cancel"))
            .header(header::COOKIE, &user.cookie)
            .body(Body::empty())
            .expect("build cancel request");
        let response = self
            .app
            .clone()
            .oneshot(request)
            .await
            .expect("router response");
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
            .await
            .expect("read cancel body");
        let job = serde_json::from_slice(&bytes).unwrap_or_else(|error| {
            panic!(
                "decode cancelled job ({status}): {error}: {}",
                String::from_utf8_lossy(&bytes)
            )
        });
        (status, job)
    }

    async fn wait_job(&self, user: &User, job_id: Uuid) -> ImportJob {
        for _ in 0..800 {
            let (status, job) = self.job(user, job_id).await;
            assert_eq!(status, StatusCode::OK, "job read failed: {job:?}");
            if job.status != ImportJobStatus::Importing {
                return job;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        panic!("import job {job_id} did not reach a terminal state");
    }

    async fn sync(&self, user: &User) -> StatusCode {
        let request = Request::builder()
            .method("POST")
            .uri("/api/v1/whatsapp/sync")
            .header(header::COOKIE, &user.cookie)
            .body(Body::empty())
            .expect("build sync request");
        self.app
            .clone()
            .oneshot(request)
            .await
            .expect("router response")
            .status()
    }

    /// Press the retry action for a chat, returning the raw response without
    /// asserting success — callers that expect a refusal need the body.
    async fn retry_backfill_response(&self, user: &User, body: &str) -> (StatusCode, Vec<u8>) {
        let request = Request::builder()
            .method("POST")
            .uri("/api/v1/whatsapp/backfill/retry")
            .header(header::COOKIE, &user.cookie)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(body.to_owned()))
            .expect("build retry request");
        let response = self
            .app
            .clone()
            .oneshot(request)
            .await
            .expect("router response");
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
            .await
            .expect("read retry body");
        (status, bytes.to_vec())
    }

    /// Press the retry action for a chat, asserting it succeeds.
    async fn retry_backfill(&self, user: &User, body: &str) -> (StatusCode, WhatsAppStatus) {
        let (status, bytes) = self.retry_backfill_response(user, body).await;
        assert_eq!(
            status,
            StatusCode::OK,
            "retry backfill failed: {}",
            String::from_utf8_lossy(&bytes)
        );
        let status_body = serde_json::from_slice(&bytes).unwrap_or_else(|error| {
            panic!(
                "decode retry status ({status}): {error}: {}",
                String::from_utf8_lossy(&bytes)
            )
        });
        (status, status_body)
    }
}

struct User {
    id: UserId,
    cookie: String,
}

fn members_request(cookie: &str, jid: &str) -> Request<Body> {
    let body = serde_json::to_vec(&WhatsAppMembersRequest {
        jid: jid.to_owned(),
    })
    .expect("encode members request");
    Request::builder()
        .method("POST")
        .uri("/api/v1/whatsapp/chats/members")
        .header(header::COOKIE, cookie)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body))
        .expect("build members request")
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

async fn seed_tag(pool: &PgPool, user_id: UserId) -> Uuid {
    let category_id: Uuid =
        sqlx::query_scalar("SELECT id FROM categories WHERE user_id = $1 LIMIT 1")
            .bind(user_id)
            .fetch_one(pool)
            .await
            .expect("category exists");
    let tag_id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO tags (id, user_id, name, category_id) VALUES ($1, $2, 'WhatsApp', $3)",
    )
    .bind(tag_id)
    .bind(user_id)
    .bind(category_id)
    .execute(pool)
    .await
    .expect("insert tag");
    tag_id
}

async fn seed_whatsapp_note(
    pool: &PgPool,
    user_id: UserId,
    tag_id: Uuid,
    chat_jid: &str,
    message_id: &str,
) {
    sqlx::query(
        "INSERT INTO notes \
            (id, user_id, tag_id, kind, body, occurred_at, source, external_id, \
             dedupe_key, meta) \
         VALUES ($1, $2, $3, 'text', $4, now(), 'whatsapp', $5, $6, $7)",
    )
    .bind(Uuid::new_v4())
    .bind(user_id)
    .bind(tag_id)
    .bind(format!("body {message_id} {chat_jid}"))
    .bind(message_id)
    .bind(format!("whatsapp:{chat_jid}:{message_id}"))
    .bind(serde_json::json!({ "chat_jid": chat_jid }))
    .execute(pool)
    .await
    .expect("seed whatsapp note");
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
    assert_eq!(status, StatusCode::ACCEPTED, "import failed: {report:?}");
    assert_eq!(report.notes_imported, 2, "only allowlisted chat imports");
    assert_eq!(report.imported, 1);
    assert_eq!(report.status, ImportJobStatus::Done);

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
    assert_eq!(status, StatusCode::ACCEPTED);
    assert_eq!(report.notes_imported, 0, "re-delivery must not duplicate");
    assert_eq!(note_count(&harness.pool, user.id).await, 2);

    // The text reached the note, and the note is filed under the tag the tagger
    // read out of that text — never under a fixed whatsapp source tag.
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
    assert_eq!(tag.as_deref(), Some("Food"));

    let source_tag_rows: i64 =
        sqlx::query_scalar("SELECT count(*) FROM tags WHERE user_id = $1 AND name = 'whatsapp'")
            .bind(user.id)
            .fetch_one(&harness.pool)
            .await
            .expect("count source-named tags");
    assert_eq!(source_tag_rows, 0, "source is provenance, not a category");

    let seen = harness.tagger.seen();
    assert_eq!(seen.len(), 1, "re-delivery must not reach the tagger");
    let mut first_batch = seen[0].clone();
    first_batch.sort();
    assert_eq!(
        first_batch,
        vec![
            "Bring the insurance card".to_owned(),
            "Dentist moved to Thursday".to_owned()
        ],
        "the tagger sees message texts only"
    );
}

#[tokio::test]
async fn unselected_chat_message_survives_import_and_imports_once_selected() {
    let Some(harness) = Harness::connect().await else {
        return;
    };
    let user = harness.user().await;
    let session = harness.open_session(&user).await;

    session.push(vec![
        message(ALLOWED, "A1", "Dentist moved to Thursday", 1),
        message(OTHER, "B1", "Book the ferry tickets", 2),
    ]);
    assert_eq!(
        harness.set_allowlist(&user, &[ALLOWED]).await,
        StatusCode::OK
    );

    let (status, report) = harness.import(&user).await;
    assert_eq!(status, StatusCode::ACCEPTED, "import failed: {report:?}");
    assert_eq!(report.notes_imported, 1);
    assert_eq!(report.imported, 1);
    assert_eq!(report.status, ImportJobStatus::Done);
    assert_eq!(note_count(&harness.pool, user.id).await, 1);

    let leftover = session.peek();
    assert_eq!(leftover.len(), 1, "the unselected chat stays queued");
    assert_eq!(leftover[0].jid.as_str(), OTHER);
    assert_eq!(leftover[0].message_id, "B1");

    assert_eq!(harness.set_allowlist(&user, &[OTHER]).await, StatusCode::OK);
    let (status, report) = harness.import(&user).await;
    assert_eq!(status, StatusCode::ACCEPTED, "import failed: {report:?}");
    assert_eq!(report.notes_imported, 1);
    assert_eq!(report.imported, 1);
    assert_eq!(report.status, ImportJobStatus::Done);
    assert_eq!(note_count(&harness.pool, user.id).await, 2);
    assert!(session.peek().is_empty(), "the selected chat was consumed");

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
            "Book the ferry tickets".to_owned(),
            "Dentist moved to Thursday".to_owned()
        ]
    );
}

#[tokio::test]
async fn message_arriving_after_import_snapshot_stays_buffered() {
    let tagger = Arc::new(FakeTagger::new());
    let Some(harness) = Harness::connect_with(tagger.clone()).await else {
        return;
    };
    let user = harness.user().await;
    let session = harness.open_session(&user).await;
    session.push(vec![message(ALLOWED, "L1", "Dentist moved to Thursday", 1)]);
    assert_eq!(
        harness.set_allowlist(&user, &[ALLOWED]).await,
        StatusCode::OK
    );
    let gate = tagger.hold_assignments();

    let (status, bytes) = harness.import_response(&user).await;
    assert_eq!(status, StatusCode::ACCEPTED);
    let accepted: ImportJobAccepted = serde_json::from_slice(&bytes).expect("decode accepted");
    for _ in 0..400 {
        if tagger.call_count() == 1 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert_eq!(tagger.call_count(), 1, "the import took its snapshot");

    // Arrives after the import snapshotted the inbox but before that chat's
    // write completes; it was never part of the written batch.
    session.push(vec![message(ALLOWED, "L2", "Bring the insurance card", 2)]);

    gate.add_permits(1);
    let job = harness.wait_job(&user, accepted.job_id).await;
    assert_eq!(job.status, ImportJobStatus::Done, "import failed: {job:?}");
    assert_eq!(job.notes_imported, 1);
    assert_eq!(note_count(&harness.pool, user.id).await, 1);

    let leftover = session.peek();
    assert_eq!(
        leftover.len(),
        1,
        "a message outside the written batch stays queued"
    );
    assert_eq!(leftover[0].jid.as_str(), ALLOWED);
    assert_eq!(leftover[0].message_id, "L2");

    gate.add_permits(1);
    let (status, report) = harness.import(&user).await;
    assert_eq!(status, StatusCode::ACCEPTED, "import failed: {report:?}");
    assert_eq!(report.notes_imported, 1);
    assert_eq!(report.status, ImportJobStatus::Done);
    assert_eq!(note_count(&harness.pool, user.id).await, 2);
    assert!(session.peek().is_empty(), "the late message was consumed");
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
    assert_eq!(status, StatusCode::ACCEPTED, "import failed: {report:?}");
    assert_eq!(report.notes_imported, 3, "blank message is skipped");

    let threads: Vec<(Uuid, String, i64)> = sqlx::query_as(
        "SELECT t.id, t.title, count(n.id) \
         FROM threads t JOIN notes n ON n.thread_id = t.id \
         JOIN tags g ON g.id = t.tag_id \
         WHERE t.user_id = $1 AND g.name = 'Food' \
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
        sqlx::query_scalar("SELECT count(*) FROM tags WHERE user_id = $1 AND name = 'Food'")
            .bind(user.id)
            .fetch_one(&harness.pool)
            .await
            .expect("count the content tag");
    assert_eq!(tag_rows, 1, "one content tag shared by all three messages");
    let source_tag_rows: i64 =
        sqlx::query_scalar("SELECT count(*) FROM tags WHERE user_id = $1 AND name = 'whatsapp'")
            .bind(user.id)
            .fetch_one(&harness.pool)
            .await
            .expect("count the source tag");
    assert_eq!(source_tag_rows, 0, "no whatsapp source tag is created");

    // Re-delivery creates no extra note and no orphan thread, and never asks the
    // tagger again.
    session.push(vec![
        message(ALLOWED, "S1", "Dinner at seven", 1),
        message(ALLOWED, "S3", "See you there", 3),
    ]);
    let (status, report) = harness.import(&user).await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert_eq!(report.notes_imported, 0);
    assert_eq!(
        harness.tagger.call_count(),
        1,
        "a duplicate redelivery skips before any model call"
    );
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
    assert_eq!(status, StatusCode::ACCEPTED, "import failed: {report:?}");
    assert_eq!(
        report.notes_imported, 1,
        "the duplicate creates no second note"
    );
    assert_eq!(
        report.notes_media_skipped, 2,
        "attachment-only messages are counted, not dropped in silence"
    );
    assert_eq!(report.status, ImportJobStatus::Done);
    assert_eq!(report.issues.len(), 1, "media skip is surfaced: {report:?}");
    assert_eq!(report.issues[0].level, ImportJobIssueLevel::Warn);
    assert!(
        report.issues[0]
            .message
            .contains("2 attachment-only messages skipped (attachments are not downloaded)"),
        "media skip issue names the count: {:?}",
        report.issues[0]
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
    assert_eq!(status, StatusCode::ACCEPTED);
    assert_eq!(report.notes_imported, 0);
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
    assert_eq!(status, StatusCode::ACCEPTED);
    assert_eq!(report.notes_imported, 1);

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
        first.1.chats.iter().any(|chat| chat.id == "pn:15550100"),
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

    let (status, bytes) = harness.import_response(&user).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let body: serde_json::Value = serde_json::from_slice(&bytes).expect("decode import refusal");
    assert!(
        body["error"]
            .as_str()
            .is_some_and(|error| error.contains("Pick at least one chat before importing")),
        "empty allowlist refusal names the fix: {body:?}"
    );
    let job_rows: i64 = sqlx::query_scalar("SELECT count(*) FROM jobs WHERE user_id = $1")
        .bind(user.id)
        .fetch_one(&harness.pool)
        .await
        .expect("count jobs");
    assert_eq!(job_rows, 0, "a refused import must not enqueue a job");
    assert_eq!(note_count(&harness.pool, user.id).await, 0);
}

#[tokio::test]
async fn allowlist_empty_flag_is_true_only_when_the_allowlist_is_truly_empty() {
    let Some(harness) = Harness::connect().await else {
        return;
    };
    let user = harness.user().await;
    let session = harness.open_session(&user).await;

    // Nothing has been picked yet: the request is refused and no job exists.
    session.push(vec![message(ALLOWED, "E1", "unpicked", 10)]);
    let (status, _) = harness.import_response(&user).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let job_rows: i64 = sqlx::query_scalar("SELECT count(*) FROM jobs WHERE user_id = $1")
        .bind(user.id)
        .fetch_one(&harness.pool)
        .await
        .expect("count jobs");
    assert_eq!(job_rows, 0);

    // One chat picked, another seen but not picked: only the picked chat's
    // message is imported and the job reports one selected chat.
    assert_eq!(
        harness.set_allowlist(&user, &[ALLOWED]).await,
        StatusCode::OK
    );
    session.push(vec![
        message(ALLOWED, "E2", "picked", 11),
        message(OTHER, "E3", "not picked", 12),
    ]);
    let (status, report) = harness.import(&user).await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert_eq!(report.imported, 1);
    // The first, rejected import did not consume E1: selecting the chat later
    // must still pick up its earlier buffered message alongside E2.
    assert_eq!(report.notes_imported, 2);
    assert_eq!(report.status, ImportJobStatus::Done);
    let bodies: Vec<String> = sqlx::query_scalar(
        "SELECT body FROM notes WHERE user_id = $1 AND dedupe_key LIKE 'whatsapp:%' ORDER BY occurred_at",
    )
    .bind(user.id)
    .fetch_all(&harness.pool)
    .await
    .expect("read imported notes");
    assert_eq!(bodies, vec!["unpicked".to_owned(), "picked".to_owned()]);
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
    assert_eq!(status, StatusCode::ACCEPTED, "import failed: {report:?}");
    assert_eq!(report.imported, 2);
    assert_eq!(report.notes_imported, 2);
    assert_eq!(report.status, ImportJobStatus::Done);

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
async fn status_lists_every_chat_with_identity_fields_even_when_the_allowlist_is_empty() {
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
    // the phone reports, each as one identity row with its allowlist state.
    let (status, body) = harness.status(&user).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body.chats.len(), 2, "every chat is listed, picked or not");

    let direct = body
        .chats
        .iter()
        .find(|chat| chat.id == "pn:15550100")
        .expect("direct chat is listed");
    assert!(!direct.allowed, "nothing is picked yet");
    assert_eq!(direct.identity_state, IdentityState::Resolved);
    assert_eq!(direct.phone_numbers, vec!["15550100".to_owned()]);
    assert_eq!(
        direct.members.state,
        WhatsAppMembersState::NotApplicable,
        "a direct chat has no roster"
    );

    let group_chat = body
        .chats
        .iter()
        .find(|chat| chat.id == "jid:120363@g.us")
        .expect("group chat is listed");
    assert!(!group_chat.allowed, "nothing is picked yet");
    assert_eq!(group_chat.members.state, WhatsAppMembersState::Unknown);
    assert_eq!(
        group_chat.members.count, None,
        "observed senders never fabricate a roster count"
    );
}

#[tokio::test]
async fn status_merges_pn_and_mapped_lid_into_one_identity_without_network() {
    let Some(harness) = Harness::connect().await else {
        return;
    };
    let user = harness.user().await;
    let session = harness.open_session(&user).await;
    session.chats.lock().expect("chats lock").extend([
        ChatSummary {
            jid: Jid::parse("15551234567@s.whatsapp.net").expect("valid pn jid"),
            display_name: Some("Phone Name".to_owned()),
            is_group: false,
        },
        ChatSummary {
            jid: Jid::parse("12345@lid").expect("valid lid jid"),
            display_name: Some("LID Name".to_owned()),
            is_group: false,
        },
    ]);
    sqlx::query(
        "INSERT INTO whatsapp_aliases (user_id, lid_jid, pn_jid, source) \
         VALUES ($1, '12345@lid', '15551234567@s.whatsapp.net', 'lid_lookup')",
    )
    .bind(user.id)
    .execute(&harness.pool)
    .await
    .expect("seed alias mapping");

    let (status, body) = harness.status(&user).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body.chats.len(), 1, "LID and PN are one identity row");
    let identity = &body.chats[0];
    assert_eq!(identity.id, "pn:15551234567");
    assert_eq!(identity.identity_state, IdentityState::Resolved);
    assert_eq!(identity.phone_numbers, vec!["15551234567".to_owned()]);
    assert!(
        identity
            .aliases
            .contains(&"15551234567@s.whatsapp.net".to_owned())
    );
    assert!(identity.aliases.contains(&"12345@lid".to_owned()));
    assert_eq!(identity.display_name.as_deref(), Some("LID Name"));
    assert_eq!(
        body.enrichment.pending, 0,
        "the mapped LID needs no background lookup"
    );
}

#[tokio::test]
async fn status_message_counts_dedupe_across_aliases_and_pending_overlap() {
    let Some(harness) = Harness::connect().await else {
        return;
    };
    let user = harness.user().await;
    let session = harness.open_session(&user).await;
    let pn = "15551234567@s.whatsapp.net";
    let lid = "12345@lid";
    session.chats.lock().expect("chats lock").extend([
        ChatSummary {
            jid: Jid::parse(pn).expect("valid pn jid"),
            display_name: Some("Phone Name".to_owned()),
            is_group: false,
        },
        ChatSummary {
            jid: Jid::parse(lid).expect("valid lid jid"),
            display_name: Some("LID Name".to_owned()),
            is_group: false,
        },
    ]);
    sqlx::query(
        "INSERT INTO whatsapp_aliases (user_id, lid_jid, pn_jid, source) \
         VALUES ($1, '12345@lid', '15551234567@s.whatsapp.net', 'lid_lookup')",
    )
    .bind(user.id)
    .execute(&harness.pool)
    .await
    .expect("seed alias mapping");
    let tag_id = seed_tag(&harness.pool, user.id).await;
    for (chat_jid, message_id) in [(pn, "M1"), (pn, "M2"), (lid, "M2"), (lid, "M3")] {
        seed_whatsapp_note(&harness.pool, user.id, tag_id, chat_jid, message_id).await;
    }
    session.push(vec![
        message(pn, "M3", "already imported under the other alias", 1),
        message(lid, "M4", "new pending message", 2),
        message(pn, "M4", "same pending message across aliases", 3),
        message(OTHER, "M9", "not part of this identity", 4),
    ]);

    let (status, body) = harness.status(&user).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body.chats.len(), 1, "LID and PN are one identity row");
    let identity = &body.chats[0];
    assert_eq!(identity.id, "pn:15551234567");
    assert_eq!(
        identity.messages.imported, 3,
        "M1, M2 and M3, deduped across aliases"
    );
    assert_eq!(
        identity.messages.pending, 1,
        "M4 pending once; M3 is already imported"
    );
    assert_eq!(
        identity.messages.total, 4,
        "total is imported plus pending, not per-JID sums"
    );
    assert_eq!(
        session.resolve_calls.load(Ordering::SeqCst),
        0,
        "status counts messages without looking up identities"
    );
    assert_eq!(
        session.group_calls(),
        0,
        "status counts messages without fetching rosters"
    );

    let json = serde_json::to_value(&body).expect("serialize status JSON");
    assert_eq!(json["chats"][0]["messages"]["imported"], 3);
    assert_eq!(json["chats"][0]["messages"]["pending"], 1);
    assert_eq!(json["chats"][0]["messages"]["total"], 4);
}

#[tokio::test]
async fn refresher_resolves_lid_and_merges_identity_with_every_alias_allowlisted() {
    let Some(harness) = Harness::connect().await else {
        return;
    };
    let user = harness.user().await;
    let session = harness.open_session(&user).await;
    let row = strands_server::whatsapp::store::connector(&harness.pool, user.id)
        .await
        .expect("connector row");
    strands_server::whatsapp::store::set_status(&harness.pool, row.id, "connected", None)
        .await
        .expect("mark connected");
    session.chats.lock().expect("chats lock").extend([
        ChatSummary {
            jid: Jid::parse("15551234567@s.whatsapp.net").expect("valid pn jid"),
            display_name: Some("Phone Name".to_owned()),
            is_group: false,
        },
        ChatSummary {
            jid: Jid::parse("12345@lid").expect("valid lid jid"),
            display_name: Some("LID Name".to_owned()),
            is_group: false,
        },
    ]);
    session.preload_mapping("12345@lid", "15551234567@s.whatsapp.net");

    assert_eq!(harness.sync(&user).await, StatusCode::OK);

    let mut body = None;
    for _ in 0..200 {
        let (status, candidate) = harness.status(&user).await;
        assert_eq!(status, StatusCode::OK);
        if candidate.enrichment.pending == 0 && !candidate.enrichment.running {
            body = Some(candidate);
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    let body = body.expect("refresher finishes and pending reaches zero");
    assert_eq!(
        session.resolve_calls.load(Ordering::SeqCst),
        1,
        "only the unmapped LID is looked up"
    );
    assert_eq!(body.chats.len(), 1, "LID and PN become one identity");
    let identity = &body.chats[0];
    assert_eq!(identity.id, "pn:15551234567");
    assert_eq!(identity.identity_state, IdentityState::Resolved);
    assert_eq!(identity.phone_numbers, vec!["15551234567".to_owned()]);
    assert!(identity.aliases.contains(&"12345@lid".to_owned()));
    assert!(
        identity
            .aliases
            .contains(&"15551234567@s.whatsapp.net".to_owned())
    );

    // Selecting the merged identity sends every alias; the server stores them all.
    let allow_status = harness
        .set_allowlist(&user, &["15551234567@s.whatsapp.net", "12345@lid"])
        .await;
    assert_eq!(allow_status, StatusCode::OK);
    let config: serde_json::Value = sqlx::query_scalar(
        "SELECT config FROM connectors WHERE user_id = $1 AND kind = 'whatsapp'",
    )
    .bind(user.id)
    .fetch_one(&harness.pool)
    .await
    .expect("read stored connector config");
    let stored = config["allowlist"]
        .as_array()
        .expect("allowlist is a JSON array")
        .iter()
        .filter_map(|jid| jid.as_str())
        .collect::<Vec<_>>();
    assert!(stored.contains(&"15551234567@s.whatsapp.net"));
    assert!(stored.contains(&"12345@lid"));
}

#[tokio::test]
async fn refresher_caps_one_run_at_eight_in_flight_and_one_hundred_lookups() {
    let Some(harness) = Harness::connect().await else {
        return;
    };
    let user = harness.user().await;
    let session = harness.open_session(&user).await;
    let row = strands_server::whatsapp::store::connector(&harness.pool, user.id)
        .await
        .expect("connector row");
    strands_server::whatsapp::store::set_status(&harness.pool, row.id, "connected", None)
        .await
        .expect("mark connected");

    let mut chats = Vec::new();
    for index in 0..105u32 {
        let lid = format!("{}@lid", 1_000_000 + index);
        let pn = format!("1555{:07}@s.whatsapp.net", index);
        session.preload_mapping(&lid, &pn);
        chats.push(ChatSummary {
            jid: Jid::parse(&lid).expect("valid lid"),
            display_name: None,
            is_group: false,
        });
    }
    session.chats.lock().expect("chats lock").extend(chats);
    let gate = session.hold_resolution();

    assert_eq!(harness.sync(&user).await, StatusCode::OK);

    let (status, during) = harness.status(&user).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        during.enrichment.pending, 105,
        "status answers without waiting for lookups"
    );
    assert!(
        during.enrichment.running,
        "the bounded refresher is visibly running until released"
    );

    gate.add_permits(1_000);
    let mut finished = None;
    for _ in 0..500 {
        let (status, candidate) = harness.status(&user).await;
        assert_eq!(status, StatusCode::OK);
        if candidate.enrichment.pending == 5 && !candidate.enrichment.running {
            finished = Some(candidate);
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    let finished = finished.expect("one run resolves exactly 100 of 105");
    assert_eq!(finished.enrichment.pending, 5);
    assert_eq!(
        session.resolve_calls.load(Ordering::SeqCst),
        100,
        "one run never walks past its cap"
    );
    assert!(
        session.resolve_max_in_flight.load(Ordering::SeqCst) <= 8,
        "no more than eight lookups are in flight"
    );
    let alias_count: i64 =
        sqlx::query_scalar("SELECT count(*) FROM whatsapp_aliases WHERE user_id = $1")
            .bind(user.id)
            .fetch_one(&harness.pool)
            .await
            .expect("count aliases");
    assert_eq!(alias_count, 100);
}

#[tokio::test]
async fn refresher_failure_keeps_existing_alias_and_retries_on_a_later_trigger() {
    let Some(harness) = Harness::connect().await else {
        return;
    };
    let user = harness.user().await;
    let session = harness.open_session(&user).await;
    let row = strands_server::whatsapp::store::connector(&harness.pool, user.id)
        .await
        .expect("connector row");
    strands_server::whatsapp::store::set_status(&harness.pool, row.id, "connected", None)
        .await
        .expect("mark connected");

    let known_lid = Jid::parse("11111@lid").expect("valid lid");
    let known_pn = Jid::parse("15550001111@s.whatsapp.net").expect("valid pn");
    strands_server::whatsapp::store::upsert_alias(
        &harness.pool,
        user.id,
        &known_lid,
        &known_pn,
        strands_server::whatsapp::store::AliasSource::Manual,
    )
    .await
    .expect("seed existing alias");
    session.chats.lock().expect("chats lock").extend([
        ChatSummary {
            jid: known_lid,
            display_name: None,
            is_group: false,
        },
        ChatSummary {
            jid: Jid::parse("22222@lid").expect("valid lid"),
            display_name: None,
            is_group: false,
        },
    ]);
    session.preload_mapping("22222@lid", "15550002222@s.whatsapp.net");
    session.fail_resolution("22222@lid", true);

    assert_eq!(harness.sync(&user).await, StatusCode::OK);
    let mut failed = None;
    for _ in 0..200 {
        let (status, candidate) = harness.status(&user).await;
        assert_eq!(status, StatusCode::OK);
        if candidate.enrichment.pending == 1 && !candidate.enrichment.running {
            failed = Some(candidate);
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert!(failed.is_some(), "failed lookup leaves the LID unmapped");
    let existing_pn: String = sqlx::query_scalar(
        "SELECT pn_jid FROM whatsapp_aliases WHERE user_id = $1 AND lid_jid = '11111@lid'",
    )
    .bind(user.id)
    .fetch_one(&harness.pool)
    .await
    .expect("existing alias survives");
    assert_eq!(existing_pn, "15550001111@s.whatsapp.net");
    let retry_row_count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM whatsapp_aliases WHERE user_id = $1 AND lid_jid = '22222@lid'",
    )
    .bind(user.id)
    .fetch_one(&harness.pool)
    .await
    .expect("failed LID has no row");
    assert_eq!(retry_row_count, 0);

    session.fail_resolution("22222@lid", false);
    assert_eq!(harness.sync(&user).await, StatusCode::OK);
    let mut retried = None;
    for _ in 0..200 {
        let (status, candidate) = harness.status(&user).await;
        assert_eq!(status, StatusCode::OK);
        if candidate.enrichment.pending == 0 && !candidate.enrichment.running {
            retried = Some(candidate);
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert!(retried.is_some(), "a later trigger retries the failed LID");
    let resolved_pn: String = sqlx::query_scalar(
        "SELECT pn_jid FROM whatsapp_aliases WHERE user_id = $1 AND lid_jid = '22222@lid'",
    )
    .bind(user.id)
    .fetch_one(&harness.pool)
    .await
    .expect("retry persisted mapping");
    assert_eq!(resolved_pn, "15550002222@s.whatsapp.net");
    assert_eq!(
        session.resolve_calls.load(Ordering::SeqCst),
        2,
        "the known LID is never re-queried"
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
        ("POST", "/api/v1/whatsapp/chats/members"),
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
        .find(|chat| chat.id == "pn:15551234567")
        .expect("added chat is listed");
    assert_eq!(chat.display_name.as_deref(), Some("15551234567"));
    assert!(chat.allowed, "an added number is allowlisted immediately");

    // Adding the same number again renames rather than duplicating.
    let (status, body) = harness.add_chat(&user, jid, Some("Ana")).await;
    assert_eq!(status, StatusCode::OK, "re-add failed: {body:?}");
    assert_eq!(body.allowlist, vec![jid.to_owned()], "no duplicate entry");
    let chats: Vec<_> = body
        .chats
        .iter()
        .filter(|chat| chat.id == "pn:15551234567")
        .collect();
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

    let (status, _) = harness.import_response(&second).await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "second account allowlisted nothing, so import refuses"
    );
    let second_jobs: i64 = sqlx::query_scalar("SELECT count(*) FROM jobs WHERE user_id = $1")
        .bind(second.id)
        .fetch_one(&harness.pool)
        .await
        .expect("count second account jobs");
    assert_eq!(second_jobs, 0);
    assert_eq!(note_count(&harness.pool, second.id).await, 0);

    let (status, report) = harness.import(&first).await;
    assert_eq!(status, StatusCode::ACCEPTED, "import failed: {report:?}");
    assert_eq!(report.notes_imported, 1);
    assert_eq!(note_count(&harness.pool, first.id).await, 1);
}

/// The tag comes from the message text, never from the connector: the same
/// words that would make a "whatsapp" source tag a lie make a content tag true.
#[tokio::test]
async fn a_message_files_under_a_content_tag_and_redelivery_skips_the_tagger() {
    let Some(harness) = Harness::connect_with(Arc::new(FakeTagger::named("Food"))).await else {
        return;
    };
    let user = harness.user().await;
    let session = harness.open_session(&user).await;
    session.push(vec![message(ALLOWED, "K1", "the cardamom buns recipe", 1)]);
    assert_eq!(
        harness.set_allowlist(&user, &[ALLOWED]).await,
        StatusCode::OK
    );

    let (status, report) = harness.import(&user).await;
    assert_eq!(status, StatusCode::ACCEPTED, "import failed: {report:?}");
    assert_eq!(report.notes_imported, 1);

    let tag: Option<String> = sqlx::query_scalar(
        "SELECT g.name FROM notes n JOIN tags g ON g.id = n.tag_id \
         WHERE n.user_id = $1 AND n.dedupe_key LIKE 'whatsapp:%'",
    )
    .bind(user.id)
    .fetch_optional(&harness.pool)
    .await
    .expect("read tag of imported note");
    assert_eq!(tag.as_deref(), Some("Food"));

    let names: Vec<String> =
        sqlx::query_scalar("SELECT name FROM tags WHERE user_id = $1 ORDER BY name")
            .bind(user.id)
            .fetch_all(&harness.pool)
            .await
            .expect("read tag names");
    assert_eq!(
        names,
        vec!["Food".to_owned()],
        "only the content tag exists — no whatsapp tag row"
    );
    assert_eq!(
        harness.tagger.seen(),
        vec![vec!["the cardamom buns recipe".to_owned()]],
        "the tagger sees message text only"
    );

    // Same message delivered again: skipped before any model call, and no
    // extra tag row appears.
    session.push(vec![message(ALLOWED, "K1", "the cardamom buns recipe", 1)]);
    let (status, report) = harness.import(&user).await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert_eq!(report.notes_imported, 0);
    assert_eq!(
        harness.tagger.call_count(),
        1,
        "a duplicate redelivery skips before any model call"
    );
    let tag_rows: i64 = sqlx::query_scalar("SELECT count(*) FROM tags WHERE user_id = $1")
        .bind(user.id)
        .fetch_one(&harness.pool)
        .await
        .expect("count tag rows");
    assert_eq!(tag_rows, 1, "a skipped duplicate creates no tag rows");
}

/// A tagger that is down must not lose the message: the note lands under Inbox
/// and the import reports success.
#[tokio::test]
async fn a_tagger_failure_files_under_inbox_and_the_import_still_succeeds() {
    let Some(harness) = Harness::connect_with(Arc::new(FakeTagger::failing())).await else {
        return;
    };
    let user = harness.user().await;
    let session = harness.open_session(&user).await;
    session.push(vec![message(ALLOWED, "F1", "Dentist moved to Thursday", 1)]);
    assert_eq!(
        harness.set_allowlist(&user, &[ALLOWED]).await,
        StatusCode::OK
    );

    let (status, report) = harness.import(&user).await;
    assert_eq!(status, StatusCode::ACCEPTED, "import failed: {report:?}");
    assert_eq!(report.notes_imported, 1, "the note is kept: {report:?}");
    assert_eq!(
        report.status,
        ImportJobStatus::Done,
        "a tagger fallback leaves the import done, never failed"
    );
    let warning = report
        .issues
        .iter()
        .find(|issue| issue.level == ImportJobIssueLevel::Warn)
        .unwrap_or_else(|| panic!("tag fallback must be recorded as warn: {report:?}"));
    assert!(
        warning.message.contains("1 messages") && warning.message.contains("Inbox"),
        "warn issue states the Inbox fallback count: {warning:?}"
    );
    assert_eq!(note_count(&harness.pool, user.id).await, 1);

    let names: Vec<String> =
        sqlx::query_scalar("SELECT name FROM tags WHERE user_id = $1 ORDER BY name")
            .bind(user.id)
            .fetch_all(&harness.pool)
            .await
            .expect("read tag names");
    assert_eq!(
        names,
        vec!["Inbox".to_owned()],
        "failed tagging falls back to Inbox, never the source name"
    );
}

/// A runaway tagger cannot flood the grid: at most ten new content tags are
/// created per import, the rest of the messages fall back to Inbox.
#[tokio::test]
async fn a_whatsapp_import_creates_at_most_ten_new_tags() {
    let Some(harness) = Harness::connect_with(Arc::new(FakeTagger::numbered())).await else {
        return;
    };
    let user = harness.user().await;
    let session = harness.open_session(&user).await;
    session.push(
        (1..=12)
            .map(|index| {
                message(
                    ALLOWED,
                    &format!("B{index}"),
                    &format!("message {index}"),
                    index,
                )
            })
            .collect(),
    );
    assert_eq!(
        harness.set_allowlist(&user, &[ALLOWED]).await,
        StatusCode::OK
    );

    let (status, report) = harness.import(&user).await;
    assert_eq!(status, StatusCode::ACCEPTED, "import failed: {report:?}");
    assert_eq!(report.notes_imported, 12);

    let counts: Vec<(String, i64)> = sqlx::query_as(
        "SELECT g.name, count(*) FROM notes n JOIN tags g ON g.id = n.tag_id \
         WHERE n.user_id = $1 GROUP BY g.name ORDER BY g.name",
    )
    .bind(user.id)
    .fetch_all(&harness.pool)
    .await
    .expect("read tags of imported notes");
    let topics = counts
        .iter()
        .filter(|(name, _)| name.starts_with("Topic "))
        .count();
    assert_eq!(topics, 10, "ten new tags at most: {counts:?}");
    let inbox = counts
        .iter()
        .find(|(name, _)| name == "Inbox")
        .map(|(_, count)| *count);
    assert_eq!(
        inbox,
        Some(2),
        "overflow messages fall back to Inbox: {counts:?}"
    );
}

/// Existing tag names are reused case-insensitively after normalization: the
/// model answering `  food  ` must attach `Food`, not create a twin.
#[tokio::test]
async fn a_whatsapp_content_tag_reuses_an_existing_normalized_name() {
    let Some(harness) = Harness::connect_with(Arc::new(FakeTagger::named("  food  "))).await else {
        return;
    };
    let user = harness.user().await;
    let category_id: Uuid =
        sqlx::query_scalar("SELECT id FROM categories WHERE user_id = $1 LIMIT 1")
            .bind(user.id)
            .fetch_one(&harness.pool)
            .await
            .expect("read category");
    let existing_id = Uuid::new_v4();
    sqlx::query("INSERT INTO tags (id, user_id, category_id, name) VALUES ($1, $2, $3, 'Food')")
        .bind(existing_id)
        .bind(user.id)
        .bind(category_id)
        .execute(&harness.pool)
        .await
        .expect("seed existing tag");

    let session = harness.open_session(&user).await;
    session.push(vec![message(ALLOWED, "N1", "the cardamom buns recipe", 1)]);
    assert_eq!(
        harness.set_allowlist(&user, &[ALLOWED]).await,
        StatusCode::OK
    );
    let (status, report) = harness.import(&user).await;
    assert_eq!(status, StatusCode::ACCEPTED, "import failed: {report:?}");
    assert_eq!(report.notes_imported, 1);

    let tag_id: Uuid = sqlx::query_scalar(
        "SELECT tag_id FROM notes WHERE user_id = $1 AND dedupe_key LIKE 'whatsapp:%'",
    )
    .bind(user.id)
    .fetch_one(&harness.pool)
    .await
    .expect("read note tag");
    assert_eq!(tag_id, existing_id, "the existing tag is reused");
    let tag_rows: i64 = sqlx::query_scalar("SELECT count(*) FROM tags WHERE user_id = $1")
        .bind(user.id)
        .fetch_one(&harness.pool)
        .await
        .expect("count tag rows");
    assert_eq!(tag_rows, 1, "no duplicate tag was created");
}

const GROUP_JID: &str = "120363000000000123@g.us";

fn group_member(
    jid: &str,
    display_name: Option<&str>,
    phone_number: Option<&str>,
    is_admin: bool,
    alias_jids: &[&str],
) -> GroupMember {
    GroupMember {
        jid: jid.to_owned(),
        display_name: display_name.map(str::to_owned),
        phone_number: phone_number.map(str::to_owned),
        is_admin,
        alias_jids: alias_jids.iter().map(|alias| (*alias).to_owned()).collect(),
    }
}

async fn expire_roster(pool: &PgPool, user_id: UserId, jid: &str) {
    sqlx::query(
        "UPDATE whatsapp_chats SET roster_fetched_at = now() - interval '25 hours' \
         WHERE user_id = $1 AND jid = $2",
    )
    .bind(user_id)
    .bind(jid)
    .execute(pool)
    .await
    .expect("age cached roster past its TTL");
}

#[tokio::test]
async fn group_members_fetches_once_caches_and_records_alias_hints() {
    let Some(harness) = Harness::connect().await else {
        return;
    };
    let user = harness.user().await;
    let session = harness.open_session(&user).await;
    session.chats.lock().expect("chats lock").extend([
        ChatSummary {
            jid: Jid::parse(ALLOWED).expect("valid direct jid"),
            display_name: Some("Direct".to_owned()),
            is_group: false,
        },
        ChatSummary {
            jid: Jid::parse(GROUP_JID).expect("valid group jid"),
            display_name: Some("Family".to_owned()),
            is_group: true,
        },
    ]);

    let (status, before) = harness.status(&user).await;
    assert_eq!(status, StatusCode::OK);
    let group_before = before
        .chats
        .iter()
        .find(|chat| chat.id == format!("jid:{GROUP_JID}"))
        .expect("group is listed before any roster fetch");
    assert_eq!(group_before.members.state, WhatsAppMembersState::Unknown);
    assert_eq!(group_before.members.count, None);

    session.preload_group(
        GROUP_JID,
        vec![
            group_member(
                "12345@lid",
                Some("Ada Lovelace"),
                Some("15550001111"),
                true,
                &["12345@lid", "15550001111@s.whatsapp.net"],
            ),
            group_member(
                "15550002222@s.whatsapp.net",
                None,
                Some("+1 555 000 2222"),
                false,
                &["15550002222@s.whatsapp.net"],
            ),
            group_member("12346@lid", Some("No Number"), None, false, &["12346@lid"]),
        ],
    );

    let (status, members) = harness.chat_members(&user, GROUP_JID).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(members.state, WhatsAppMembersState::Ready);
    assert_eq!(members.count, Some(3));
    assert_eq!(members.members.len(), 3);
    assert_eq!(members.error, None);
    assert!(members.fetched_at.is_some());
    assert_eq!(session.group_calls(), 1);

    let ada = members
        .members
        .iter()
        .find(|member| member.jid == "12345@lid")
        .expect("LID member is present");
    assert_eq!(ada.display_name.as_deref(), Some("Ada Lovelace"));
    assert_eq!(ada.phone_number.as_deref(), Some("15550001111"));
    assert!(ada.is_admin);
    assert!(
        ada.alias_jids
            .contains(&"15550001111@s.whatsapp.net".to_owned())
    );
    let unnamed = members
        .members
        .iter()
        .find(|member| member.jid == "15550002222@s.whatsapp.net")
        .expect("PN member is present");
    assert_eq!(unnamed.display_name, None);
    assert_eq!(unnamed.phone_number.as_deref(), Some("15550002222"));
    let numberless = members
        .members
        .iter()
        .find(|member| member.jid == "12346@lid")
        .expect("numberless member is present");
    assert_eq!(numberless.phone_number, None);

    let (status, cached) = harness.chat_members(&user, GROUP_JID).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        cached.fetched_at, members.fetched_at,
        "cached timestamp is stable"
    );
    assert_eq!(cached.members, members.members);
    assert_eq!(session.group_calls(), 1, "a fresh cache never refetches");

    let hint: Option<(String, String)> = sqlx::query_as(
        "SELECT pn_jid, source FROM whatsapp_aliases WHERE user_id = $1 AND lid_jid = $2",
    )
    .bind(user.id)
    .bind("12345@lid")
    .fetch_optional(&harness.pool)
    .await
    .expect("read roster alias");
    assert_eq!(
        hint,
        Some((
            "15550001111@s.whatsapp.net".to_owned(),
            "group_roster".to_owned()
        ))
    );

    let (status, after) = harness.status(&user).await;
    assert_eq!(status, StatusCode::OK);
    let group_after = after
        .chats
        .iter()
        .find(|chat| chat.id == format!("jid:{GROUP_JID}"))
        .expect("group is listed after the roster fetch");
    assert_eq!(group_after.members.state, WhatsAppMembersState::Ready);
    assert_eq!(group_after.members.count, Some(3));
    assert_eq!(group_after.members.fetched_at, members.fetched_at);
    assert!(
        group_after.members.members.is_empty(),
        "status carries only the roster summary, never member rows"
    );
    let direct = after
        .chats
        .iter()
        .find(|chat| chat.id == "pn:15550100")
        .expect("direct chat is listed");
    assert_eq!(direct.members.state, WhatsAppMembersState::NotApplicable);
    assert_eq!(direct.members.count, None);
}

#[tokio::test]
async fn stale_group_roster_refreshes_and_vendor_errors_become_error_state() {
    let Some(harness) = Harness::connect().await else {
        return;
    };
    let user = harness.user().await;
    let session = harness.open_session(&user).await;
    session.preload_group(
        GROUP_JID,
        vec![group_member(
            "15550001111@s.whatsapp.net",
            Some("Ada"),
            Some("15550001111"),
            false,
            &["15550001111@s.whatsapp.net"],
        )],
    );
    let (status, first) = harness.chat_members(&user, GROUP_JID).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(first.state, WhatsAppMembersState::Ready);
    assert_eq!(first.count, Some(1));
    assert_eq!(session.group_calls(), 1);

    expire_roster(&harness.pool, user.id, GROUP_JID).await;
    session.preload_group(
        GROUP_JID,
        vec![
            group_member(
                "15550001111@s.whatsapp.net",
                Some("Ada"),
                Some("15550001111"),
                false,
                &["15550001111@s.whatsapp.net"],
            ),
            group_member(
                "15550002222@s.whatsapp.net",
                Some("Grace"),
                Some("15550002222"),
                false,
                &["15550002222@s.whatsapp.net"],
            ),
        ],
    );
    let (status, refreshed) = harness.chat_members(&user, GROUP_JID).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(refreshed.state, WhatsAppMembersState::Ready);
    assert_eq!(refreshed.count, Some(2));
    assert_eq!(session.group_calls(), 2, "a stale cache refetches");
    assert!(
        refreshed.fetched_at >= first.fetched_at,
        "refreshed timestamp moves forward"
    );

    expire_roster(&harness.pool, user.id, GROUP_JID).await;
    session.fail_group(GROUP_JID, true);
    let (status, failed) = harness.chat_members(&user, GROUP_JID).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "vendor failure is a roster state, not a 5xx"
    );
    assert_eq!(failed.state, WhatsAppMembersState::Error);
    assert_eq!(failed.count, None);
    assert_eq!(failed.fetched_at, None);
    assert!(failed.members.is_empty());
    assert!(
        failed
            .error
            .as_deref()
            .is_some_and(|message| message.contains("could not load group members"))
    );
    assert_eq!(session.group_calls(), 3);

    session.fail_group(GROUP_JID, false);
    session.preload_group(
        GROUP_JID,
        vec![
            group_member(
                "15550001111@s.whatsapp.net",
                Some("Ada"),
                Some("15550001111"),
                false,
                &["15550001111@s.whatsapp.net"],
            ),
            group_member(
                "15550002222@s.whatsapp.net",
                Some("Grace"),
                Some("15550002222"),
                false,
                &["15550002222@s.whatsapp.net"],
            ),
            group_member(
                "15550003333@s.whatsapp.net",
                Some("Linus"),
                Some("15550003333"),
                false,
                &["15550003333@s.whatsapp.net"],
            ),
        ],
    );
    let (status, retried) = harness.chat_members(&user, GROUP_JID).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(retried.state, WhatsAppMembersState::Ready);
    assert_eq!(retried.count, Some(3));
    assert_eq!(session.group_calls(), 4);
}

#[tokio::test]
async fn group_members_validates_groups_and_serves_fresh_cache_when_unlinked() {
    let Some(harness) = Harness::connect().await else {
        return;
    };
    let user = harness.user().await;
    let session = harness.open_session(&user).await;
    session.preload_group(
        GROUP_JID,
        vec![group_member(
            "15550001111@s.whatsapp.net",
            Some("Ada"),
            Some("15550001111"),
            false,
            &["15550001111@s.whatsapp.net"],
        )],
    );
    let (status, fetched) = harness.chat_members(&user, GROUP_JID).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(fetched.state, WhatsAppMembersState::Ready);

    *session.state.lock().expect("state lock") = LinkState::Unlinked;
    let (status, cached) = harness.chat_members(&user, GROUP_JID).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "fresh cache works without a live link"
    );
    assert_eq!(cached.fetched_at, fetched.fetched_at);
    assert_eq!(session.group_calls(), 1);

    expire_roster(&harness.pool, user.id, GROUP_JID).await;
    assert_eq!(
        harness.chat_members_status(&user, GROUP_JID).await,
        StatusCode::SERVICE_UNAVAILABLE,
        "a stale cache with no link reports unavailable"
    );
    assert_eq!(
        harness
            .chat_members_status(&user, "15550001111@s.whatsapp.net")
            .await,
        StatusCode::BAD_REQUEST,
        "direct chats are not groups"
    );
    assert_eq!(
        harness.chat_members_status(&user, "not a jid").await,
        StatusCode::BAD_REQUEST
    );
}

#[tokio::test]
async fn concurrent_group_expands_share_one_vendor_fetch() {
    let Some(harness) = Harness::connect().await else {
        return;
    };
    let user = harness.user().await;
    let session = harness.open_session(&user).await;
    let roster = vec![
        group_member(
            "15550001111@s.whatsapp.net",
            Some("Ada"),
            Some("15550001111"),
            false,
            &["15550001111@s.whatsapp.net"],
        ),
        group_member(
            "15550002222@s.whatsapp.net",
            Some("Grace"),
            Some("15550002222"),
            false,
            &["15550002222@s.whatsapp.net"],
        ),
        group_member(
            "15550003333@s.whatsapp.net",
            Some("Linus"),
            Some("15550003333"),
            false,
            &["15550003333@s.whatsapp.net"],
        ),
    ];
    session.preload_group(GROUP_JID, roster);
    let gate = session.hold_group();

    let app_one = harness.app.clone();
    let cookie_one = user.cookie.clone();
    let first = tokio::spawn(async move {
        let response = app_one
            .oneshot(members_request(&cookie_one, GROUP_JID))
            .await
            .expect("first router response");
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
            .await
            .expect("read first members body");
        let members: WhatsAppMembers =
            serde_json::from_slice(&bytes).expect("decode first members");
        (status, members)
    });

    for _ in 0..50 {
        if session.group_calls() == 1 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert_eq!(session.group_calls(), 1, "first expand reaches the vendor");

    let app_two = harness.app.clone();
    let cookie_two = user.cookie.clone();
    let second = tokio::spawn(async move {
        let response = app_two
            .oneshot(members_request(&cookie_two, GROUP_JID))
            .await
            .expect("second router response");
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
            .await
            .expect("read second members body");
        let members: WhatsAppMembers =
            serde_json::from_slice(&bytes).expect("decode second members");
        (status, members)
    });
    tokio::time::sleep(std::time::Duration::from_millis(40)).await;
    assert_eq!(
        session.group_calls(),
        1,
        "the second expand waits on the first instead of fetching"
    );

    gate.add_permits(1);
    let (first_status, first_members) = first.await.expect("first task joins");
    let (second_status, second_members) = second.await.expect("second task joins");
    assert_eq!(first_status, StatusCode::OK);
    assert_eq!(second_status, StatusCode::OK);
    assert_eq!(first_members.state, WhatsAppMembersState::Ready);
    assert_eq!(second_members.state, WhatsAppMembersState::Ready);
    assert_eq!(first_members.count, Some(3));
    assert_eq!(second_members.count, Some(3));
    assert_eq!(first_members.fetched_at, second_members.fetched_at);
    assert_eq!(session.group_calls(), 1, "one single-flight vendor fetch");
}

#[tokio::test]
async fn import_enqueues_202_and_job_routes_match_dto_json() {
    let Some(harness) = Harness::connect().await else {
        return;
    };
    let user = harness.user().await;
    let session = harness.open_session(&user).await;
    session.push(vec![message(ALLOWED, "J1", "job import message", 1)]);
    assert_eq!(
        harness.set_allowlist(&user, &[ALLOWED]).await,
        StatusCode::OK
    );

    let (status, bytes) = harness.import_response(&user).await;
    assert_eq!(status, StatusCode::ACCEPTED);
    let accepted: ImportJobAccepted =
        serde_json::from_slice(&bytes).expect("decode ImportJobAccepted");
    let job = harness.wait_job(&user, accepted.job_id).await;
    assert_eq!(job.id, accepted.job_id);
    assert_eq!(job.connector, "whatsapp");
    assert_eq!(job.status, ImportJobStatus::Done);
    assert_eq!(job.imported, 1);
    assert_eq!(job.notes_imported, 1);
    assert_eq!(job.notes_media_skipped, 0);
    assert_eq!(job.percent, 100);
    assert_eq!(job.phases.len(), 3);
    assert!(job.issues.is_empty(), "clean import has no issues: {job:?}");

    let (job_status, job_bytes) = harness.job_response(&user, accepted.job_id).await;
    assert_eq!(job_status, StatusCode::OK);
    let job_json: serde_json::Value = serde_json::from_slice(&job_bytes).expect("decode job JSON");
    assert_eq!(job_json["status"], "done");
    assert_eq!(job_json["notes_imported"], 1);
    assert_eq!(job_json["notes_media_skipped"], 0);
    assert_eq!(job_json["phases"][0]["phase"], "connect");
    assert_eq!(job_json["phases"][0]["state"], "completed");
    assert_eq!(job_json["phases"][1]["phase"], "import");
    assert_eq!(job_json["phases"][1]["state"], "completed");
    assert_eq!(job_json["phases"][2]["phase"], "summarize");
    assert_eq!(job_json["phases"][2]["state"], "completed");

    let (latest_status, latest) = harness.latest_job(&user).await;
    assert_eq!(latest_status, StatusCode::OK);
    let latest_json = serde_json::to_value(&latest).expect("serialize latest DTO");
    assert_eq!(
        latest_json, job_json,
        "job and latest routes match DTO JSON"
    );
    assert_eq!(latest, job);
}

#[tokio::test]
async fn second_concurrent_import_joins_the_active_job_and_one_row_exists() {
    let Some(harness) = Harness::connect().await else {
        return;
    };
    let user = harness.user().await;
    let session = harness.open_session(&user).await;
    session.push(vec![message(ALLOWED, "C1", "only once", 2)]);
    assert_eq!(
        harness.set_allowlist(&user, &[ALLOWED]).await,
        StatusCode::OK
    );
    let gate = session.hold_sync();

    let (first_status, first_bytes) = harness.import_response(&user).await;
    assert_eq!(first_status, StatusCode::ACCEPTED);
    let first: ImportJobAccepted =
        serde_json::from_slice(&first_bytes).expect("decode first accepted");
    for _ in 0..200 {
        if session.sync_calls() == 1 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert_eq!(session.sync_calls(), 1, "first runner reached the bridge");

    let (second_status, second_bytes) = harness.import_response(&user).await;
    assert_eq!(second_status, StatusCode::ACCEPTED);
    let second: ImportJobAccepted =
        serde_json::from_slice(&second_bytes).expect("decode second accepted");
    assert_eq!(
        second.job_id, first.job_id,
        "a concurrent POST joins the active job"
    );

    let rows: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM jobs WHERE user_id = $1 AND connector = 'whatsapp'",
    )
    .bind(user.id)
    .fetch_one(&harness.pool)
    .await
    .expect("count import jobs");
    assert_eq!(rows, 1, "join must not insert a second job row");

    gate.add_permits(1);
    let job = harness.wait_job(&user, first.job_id).await;
    assert_eq!(job.status, ImportJobStatus::Done);
    assert_eq!(job.notes_imported, 1);
    assert_eq!(session.sync_calls(), 1, "only one runner executed");
}

#[tokio::test]
async fn per_chat_write_failure_records_error_with_item_key_and_other_chats_still_import() {
    let Some(harness) = Harness::connect().await else {
        return;
    };
    let user = harness.user().await;
    let session = harness.open_session(&user).await;
    let ancient = Utc
        .with_ymd_and_hms(-5000, 1, 1, 0, 0, 0)
        .single()
        .expect("chrono accepts a year Postgres timestamptz does not");
    let bad_timestamp = BufferedMessage {
        sent_at: ancient,
        ..message(OTHER, "BAD1", "this message cannot be stored", 4)
    };
    session.push(vec![
        message(ALLOWED, "GOOD1", "valid message survives", 3),
        bad_timestamp,
    ]);
    assert_eq!(
        harness.set_allowlist(&user, &[ALLOWED, OTHER]).await,
        StatusCode::OK
    );

    let (status, job) = harness.import(&user).await;
    assert_eq!(status, StatusCode::ACCEPTED, "import failed: {job:?}");
    assert_eq!(
        job.status,
        ImportJobStatus::NeedsAttention,
        "one failed chat needs attention: {job:?}"
    );
    assert_eq!(job.imported, 1);
    assert_eq!(job.notes_imported, 1);
    let error = job
        .issues
        .iter()
        .find(|issue| issue.level == ImportJobIssueLevel::Error)
        .unwrap_or_else(|| panic!("failed chat must record an error issue: {job:?}"));
    assert_eq!(
        error.item_key.as_deref(),
        Some("pn:15550200"),
        "issue names the failed identity"
    );
    assert!(
        !error.message.is_empty() && !error.message.contains("password"),
        "safe user-facing message: {:?}",
        error.message
    );
    assert_eq!(note_count(&harness.pool, user.id).await, 1);
    let leftover = session.peek();
    assert_eq!(leftover.len(), 1, "only the failed chat stays queued");
    assert_eq!(leftover[0].jid.as_str(), OTHER);
    assert_eq!(leftover[0].message_id, "BAD1");
    let body: String = sqlx::query_scalar(
        "SELECT body FROM notes WHERE user_id = $1 AND dedupe_key LIKE 'whatsapp:%'",
    )
    .bind(user.id)
    .fetch_one(&harness.pool)
    .await
    .expect("read surviving note");
    assert_eq!(body, "valid message survives");
}

#[tokio::test]
async fn cancelling_mid_run_keeps_prior_notes_and_marks_job_cancelled() {
    let tagger = Arc::new(FakeTagger::new());
    let Some(harness) = Harness::connect_with(tagger.clone()).await else {
        return;
    };
    let user = harness.user().await;
    let session = harness.open_session(&user).await;
    session.push(vec![
        message(ALLOWED, "M1", "first chat message", 5),
        message(OTHER, "M2", "second chat message", 6),
    ]);
    assert_eq!(
        harness.set_allowlist(&user, &[ALLOWED, OTHER]).await,
        StatusCode::OK
    );
    let gate = tagger.hold_assignments();

    let (status, bytes) = harness.import_response(&user).await;
    assert_eq!(status, StatusCode::ACCEPTED);
    let accepted: ImportJobAccepted = serde_json::from_slice(&bytes).expect("decode accepted");
    for _ in 0..400 {
        if tagger.call_count() == 1 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert_eq!(tagger.call_count(), 1, "first chat reached classification");

    let (cancel_status, cancelled) = harness.cancel_job(&user, accepted.job_id).await;
    assert_eq!(cancel_status, StatusCode::OK);
    assert_eq!(cancelled.status, ImportJobStatus::Cancelled);

    gate.add_permits(1);
    let mut notes: Vec<String> = Vec::new();
    for _ in 0..400 {
        notes = sqlx::query_scalar(
            "SELECT body FROM notes WHERE user_id = $1 AND dedupe_key LIKE 'whatsapp:%'",
        )
        .bind(user.id)
        .fetch_all(&harness.pool)
        .await
        .expect("read notes after cancel");
        if !notes.is_empty() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert_eq!(
        notes.len(),
        1,
        "in-flight chat finishes, no later chat starts"
    );
    assert_eq!(tagger.call_count(), 1, "second chat was never classified");

    let mut terminal = None;
    for _ in 0..400 {
        let (phase, state): (String, String) = sqlx::query_as(
            "SELECT phase::text, state::text FROM job_phases \
             WHERE job_id = $1 AND user_id = $2 AND phase = 'import'",
        )
        .bind(accepted.job_id)
        .bind(user.id)
        .fetch_one(&harness.pool)
        .await
        .expect("read import phase");
        if state == "cancelled" {
            terminal = Some((phase, state));
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert_eq!(
        terminal,
        Some(("import".to_owned(), "cancelled".to_owned())),
        "runner observed cancellation at the chat boundary"
    );

    let (status, job) = harness.job(&user, accepted.job_id).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(job.status, ImportJobStatus::Cancelled);
    assert_eq!(
        job.notes_imported, 1,
        "the completed in-flight write remains"
    );
    let state: String = sqlx::query_scalar("SELECT state::text FROM jobs WHERE id = $1")
        .bind(accepted.job_id)
        .fetch_one(&harness.pool)
        .await
        .expect("read job state");
    assert_eq!(state, "cancelled");

    let leftover = session.peek();
    assert_eq!(leftover.len(), 1, "only the unfinished chat stays queued");
    assert_eq!(leftover[0].jid.as_str(), OTHER);
    assert_eq!(leftover[0].message_id, "M2");
}

#[tokio::test]
async fn sync_failure_fails_connect_phase_and_reports_needs_attention() {
    let Some(harness) = Harness::connect().await else {
        return;
    };
    let user = harness.user().await;
    let session = harness.open_session(&user).await;
    session.fail_sync(Some("phone offline"));
    session.push(vec![message(ALLOWED, "S1", "cannot sync", 8)]);
    assert_eq!(
        harness.set_allowlist(&user, &[ALLOWED]).await,
        StatusCode::OK
    );

    let (status, job) = harness.import(&user).await;
    assert_eq!(status, StatusCode::ACCEPTED, "import failed: {job:?}");
    assert_eq!(job.status, ImportJobStatus::NeedsAttention);
    assert_eq!(
        job.phases[0].phase,
        strands_api_types::ImportJobPhaseName::Connect
    );
    assert_eq!(
        job.phases[0].state,
        strands_api_types::ImportJobPhaseState::Failed
    );
    assert!(job.issues.iter().any(|issue| {
        issue.level == ImportJobIssueLevel::Error
            && issue.message.contains("could not sync with WhatsApp")
            && issue.message.contains("phone offline")
    }));
    assert_eq!(note_count(&harness.pool, user.id).await, 0);
}

// --- Per-chat history backfill (STRD-96) ------------------------------------
//
// `WhatsAppChatBackfill` summarizes `whatsapp_backfill_jobs` by identity. These
// tests drive the store directly to seed job state (the pager itself is out of
// scope here) and check the route layer: `GET /api/v1/whatsapp`,
// `PUT /api/v1/whatsapp/allowlist`, and `POST /api/v1/whatsapp/backfill/retry`.

#[tokio::test]
async fn status_reports_idle_backfill_default_for_a_chat_with_no_job() {
    let Some(harness) = Harness::connect().await else {
        return;
    };
    let user = harness.user().await;
    let session = harness.open_session(&user).await;
    session.chats.lock().expect("chats lock").push(ChatSummary {
        jid: Jid::parse(ALLOWED).expect("valid jid"),
        display_name: Some("Ana".to_owned()),
        is_group: false,
    });

    let (status, body) = harness.status(&user).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body.chats.len(), 1, "the one reported chat is listed");
    let chat = &body.chats[0];
    assert_eq!(chat.id, "pn:15550100");
    assert_eq!(
        chat.backfill,
        WhatsAppChatBackfill::default(),
        "no job has ever run for this chat, so it reports the idle default"
    );
    assert_eq!(chat.backfill.state, "idle");
    assert_eq!(
        chat.messages.total, 0,
        "nothing has been archived or buffered yet"
    );
}

#[tokio::test]
async fn status_attaches_backfill_job_to_a_merged_alias_identity_once() {
    let Some(harness) = Harness::connect().await else {
        return;
    };
    let user = harness.user().await;
    let session = harness.open_session(&user).await;
    let pn = "15551234567@s.whatsapp.net";
    let lid = "12345@lid";
    session.chats.lock().expect("chats lock").extend([
        ChatSummary {
            jid: Jid::parse(pn).expect("valid pn jid"),
            display_name: Some("Phone Name".to_owned()),
            is_group: false,
        },
        ChatSummary {
            jid: Jid::parse(lid).expect("valid lid jid"),
            display_name: Some("LID Name".to_owned()),
            is_group: false,
        },
    ]);
    sqlx::query(
        "INSERT INTO whatsapp_aliases (user_id, lid_jid, pn_jid, source) \
         VALUES ($1, '12345@lid', '15551234567@s.whatsapp.net', 'lid_lookup')",
    )
    .bind(user.id)
    .execute(&harness.pool)
    .await
    .expect("seed alias mapping");

    // The job is enqueued under the PN alias; the merged identity is keyed the
    // same way, so one job must show up on the one merged row, not two.
    let identity_id = "pn:15551234567";
    strands_server::whatsapp::store::enqueue_backfill_job(&harness.pool, user.id, identity_id, pn)
        .await
        .expect("enqueue backfill job");
    strands_server::whatsapp::store::advance_backfill_page(
        &harness.pool,
        user.id,
        identity_id,
        strands_server::whatsapp::store::BackfillPageAdvance {
            cursor_jid: pn,
            cursor_message_id: "H1",
            cursor_from_me: false,
            cursor_sent_at_ms: Utc
                .with_ymd_and_hms(2026, 1, 1, 0, 0, 0)
                .single()
                .expect("valid timestamp")
                .timestamp_millis(),
            added_delta: 7,
        },
    )
    .await
    .expect("advance backfill page");
    strands_server::whatsapp::store::error_backfill_job(
        &harness.pool,
        user.id,
        identity_id,
        "page timed out",
    )
    .await
    .expect("mark job errored");

    let (status, body) = harness.status(&user).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body.chats.len(), 1, "LID and PN are one identity row");
    let identity = &body.chats[0];
    assert_eq!(identity.id, identity_id);
    assert_eq!(identity.backfill.state, "error");
    assert_eq!(identity.backfill.pages, 1);
    assert_eq!(identity.backfill.added, 7);
    assert_eq!(
        identity.backfill.last_error.as_deref(),
        Some("page timed out")
    );
}

#[tokio::test]
async fn allowlist_put_enqueues_backfill_job_and_repeat_selection_is_idempotent() {
    let Some(harness) = Harness::connect().await else {
        return;
    };
    let user = harness.user().await;
    let session = harness.open_session(&user).await;
    session.chats.lock().expect("chats lock").push(ChatSummary {
        jid: Jid::parse(ALLOWED).expect("valid jid"),
        display_name: Some("Ana".to_owned()),
        is_group: false,
    });

    assert_eq!(
        harness.set_allowlist(&user, &[ALLOWED]).await,
        StatusCode::OK
    );
    let identity_id = "pn:15550100";
    let jobs = strands_server::whatsapp::store::backfill_jobs(&harness.pool, user.id)
        .await
        .expect("read backfill jobs");
    assert_eq!(jobs.len(), 1, "selecting the chat enqueues exactly one job");
    assert_eq!(jobs[0].identity_id, identity_id);
    assert_eq!(jobs[0].state, "queued");

    // Simulate the pager having made progress before the repeat selection.
    strands_server::whatsapp::store::advance_backfill_page(
        &harness.pool,
        user.id,
        identity_id,
        strands_server::whatsapp::store::BackfillPageAdvance {
            cursor_jid: ALLOWED,
            cursor_message_id: "H1",
            cursor_from_me: false,
            cursor_sent_at_ms: Utc
                .with_ymd_and_hms(2026, 1, 1, 0, 0, 0)
                .single()
                .expect("valid timestamp")
                .timestamp_millis(),
            added_delta: 10,
        },
    )
    .await
    .expect("advance backfill page");

    // Selecting the same chat again must not spawn a second job or reset progress.
    assert_eq!(
        harness.set_allowlist(&user, &[ALLOWED]).await,
        StatusCode::OK
    );
    let jobs = strands_server::whatsapp::store::backfill_jobs(&harness.pool, user.id)
        .await
        .expect("read backfill jobs after repeat selection");
    assert_eq!(
        jobs.len(),
        1,
        "repeat selection is idempotent: still one job"
    );
    assert_eq!(
        jobs[0].pages, 1,
        "pager progress survives the repeat selection"
    );
    assert_eq!(
        jobs[0].added, 10,
        "added counter survives the repeat selection"
    );

    let (status, body) = harness.status(&user).await;
    assert_eq!(status, StatusCode::OK);
    let chat = body
        .chats
        .iter()
        .find(|chat| chat.id == identity_id)
        .expect("chat listed");
    assert_eq!(chat.backfill.pages, 1);
    assert_eq!(chat.backfill.added, 10);
}

#[tokio::test]
async fn backfill_retry_resumes_from_saved_cursor_but_leaves_a_completed_job_alone() {
    let Some(harness) = Harness::connect().await else {
        return;
    };
    let user = harness.user().await;
    let _session = harness.open_session(&user).await;

    let paused_id = "pn:15550100";
    let completed_id = "jid:120363@g.us";
    strands_server::whatsapp::store::enqueue_backfill_job(
        &harness.pool,
        user.id,
        paused_id,
        ALLOWED,
    )
    .await
    .expect("enqueue paused job");
    strands_server::whatsapp::store::advance_backfill_page(
        &harness.pool,
        user.id,
        paused_id,
        strands_server::whatsapp::store::BackfillPageAdvance {
            cursor_jid: ALLOWED,
            cursor_message_id: "H1",
            cursor_from_me: false,
            cursor_sent_at_ms: Utc
                .with_ymd_and_hms(2026, 1, 1, 0, 0, 0)
                .single()
                .expect("valid timestamp")
                .timestamp_millis(),
            added_delta: 5,
        },
    )
    .await
    .expect("advance paused job");
    strands_server::whatsapp::store::pause_backfill_job(&harness.pool, user.id, paused_id)
        .await
        .expect("pause job")
        .expect("job exists");

    strands_server::whatsapp::store::enqueue_backfill_job(
        &harness.pool,
        user.id,
        completed_id,
        "120363@g.us",
    )
    .await
    .expect("enqueue completed job");
    strands_server::whatsapp::store::advance_backfill_page(
        &harness.pool,
        user.id,
        completed_id,
        strands_server::whatsapp::store::BackfillPageAdvance {
            cursor_jid: "120363@g.us",
            cursor_message_id: "G1",
            cursor_from_me: false,
            cursor_sent_at_ms: Utc
                .with_ymd_and_hms(2026, 1, 1, 0, 0, 0)
                .single()
                .expect("valid timestamp")
                .timestamp_millis(),
            added_delta: 20,
        },
    )
    .await
    .expect("advance completed job");
    strands_server::whatsapp::store::complete_backfill_job(
        &harness.pool,
        user.id,
        completed_id,
        None,
    )
    .await
    .expect("complete job")
    .expect("job exists");

    let body = serde_json::to_string(&strands_api_types::WhatsAppBackfillRetry {
        identity: Some(paused_id.to_owned()),
        jid: None,
    })
    .expect("encode retry body");
    let (status, _) = harness.retry_backfill(&user, &body).await;
    assert_eq!(status, StatusCode::OK);
    let jobs = strands_server::whatsapp::store::backfill_jobs(&harness.pool, user.id)
        .await
        .expect("read jobs after retry");
    let resumed = jobs
        .iter()
        .find(|job| job.identity_id == paused_id)
        .expect("paused job still there");
    assert_eq!(resumed.state, "queued", "retry requeues the paused job");
    assert_eq!(resumed.pages, 1, "retry keeps the saved page count");
    assert_eq!(resumed.added, 5, "retry keeps the saved added count");
    assert_eq!(resumed.last_error, None);

    let body = serde_json::to_string(&strands_api_types::WhatsAppBackfillRetry {
        identity: Some(completed_id.to_owned()),
        jid: None,
    })
    .expect("encode retry body");
    let (status, _) = harness.retry_backfill(&user, &body).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "retrying a completed job is not an error"
    );
    let jobs = strands_server::whatsapp::store::backfill_jobs(&harness.pool, user.id)
        .await
        .expect("read jobs after retrying completed job");
    let untouched = jobs
        .iter()
        .find(|job| job.identity_id == completed_id)
        .expect("completed job still there");
    assert_eq!(
        untouched.state, "completed",
        "a completed job is not reset by retry"
    );
    assert_eq!(untouched.pages, 1);
    assert_eq!(untouched.added, 20);
}

#[tokio::test]
async fn backfill_error_on_one_chat_does_not_bleed_into_another_chats_status() {
    let Some(harness) = Harness::connect().await else {
        return;
    };
    let user = harness.user().await;
    let session = harness.open_session(&user).await;
    session.chats.lock().expect("chats lock").extend([
        ChatSummary {
            jid: Jid::parse(ALLOWED).expect("valid jid"),
            display_name: Some("Chat A".to_owned()),
            is_group: false,
        },
        ChatSummary {
            jid: Jid::parse(OTHER).expect("valid jid"),
            display_name: Some("Chat B".to_owned()),
            is_group: false,
        },
    ]);

    let chat_a = "pn:15550100";
    let chat_b = "pn:15550200";
    strands_server::whatsapp::store::enqueue_backfill_job(&harness.pool, user.id, chat_a, ALLOWED)
        .await
        .expect("enqueue A");
    strands_server::whatsapp::store::enqueue_backfill_job(&harness.pool, user.id, chat_b, OTHER)
        .await
        .expect("enqueue B");
    strands_server::whatsapp::store::error_backfill_job(&harness.pool, user.id, chat_a, "A failed")
        .await
        .expect("error A");

    let (status, body) = harness.status(&user).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body.chats.len(), 2);
    let a = body
        .chats
        .iter()
        .find(|chat| chat.id == chat_a)
        .expect("chat A");
    let b = body
        .chats
        .iter()
        .find(|chat| chat.id == chat_b)
        .expect("chat B");
    assert_eq!(a.backfill.state, "error");
    assert_eq!(a.backfill.last_error.as_deref(), Some("A failed"));
    assert_eq!(
        b.backfill.state, "queued",
        "B's state is unaffected by A's failure"
    );
    assert_eq!(b.backfill.last_error, None, "B carries no error from A");
}

#[tokio::test]
async fn backfill_status_and_retry_are_scoped_per_user() {
    let Some(harness) = Harness::connect().await else {
        return;
    };
    let user_a = harness.user().await;
    let user_b = harness.user().await;
    let session_a = harness.open_session(&user_a).await;
    session_a
        .chats
        .lock()
        .expect("chats lock")
        .push(ChatSummary {
            jid: Jid::parse(ALLOWED).expect("valid jid"),
            display_name: Some("Ana".to_owned()),
            is_group: false,
        });
    let _session_b = harness.open_session(&user_b).await;

    let identity_a = "pn:15550100";
    strands_server::whatsapp::store::enqueue_backfill_job(
        &harness.pool,
        user_a.id,
        identity_a,
        ALLOWED,
    )
    .await
    .expect("enqueue A's job");
    strands_server::whatsapp::store::pause_backfill_job(&harness.pool, user_a.id, identity_a)
        .await
        .expect("pause A's job")
        .expect("job exists");

    let (status, body_b) = harness.status(&user_b).await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        body_b.chats.iter().all(|chat| chat.id != identity_a),
        "user B's status must not show user A's chat or job"
    );

    let retry_body = serde_json::to_string(&strands_api_types::WhatsAppBackfillRetry {
        identity: Some(identity_a.to_owned()),
        jid: None,
    })
    .expect("encode retry body");
    let (retry_status, _) = harness.retry_backfill_response(&user_b, &retry_body).await;
    assert_eq!(
        retry_status,
        StatusCode::NOT_FOUND,
        "user B cannot retry user A's backfill job"
    );

    let (status, body_a) = harness.status(&user_a).await;
    assert_eq!(status, StatusCode::OK);
    let chat_a = body_a
        .chats
        .iter()
        .find(|chat| chat.id == identity_a)
        .expect("A's chat listed for A");
    assert_eq!(
        chat_a.backfill.state, "paused",
        "A's own status still shows the job"
    );
}
