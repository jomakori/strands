//! Import job surface (ticket T35): `POST .../import` answering with a job id,
//! `GET .../jobs/{job_id}`, `GET .../jobs/latest` and `POST .../jobs/{job_id}/cancel`.
//!
//! The connector registered here runs the real ledger (T33b) and can stall on a
//! chosen item key, which is how the cancel test gets a job that is provably
//! mid-run: the runner is still inside `import("item-2")` when the cancel is
//! posted, so "stops at the next item boundary" is observable rather than a
//! race against a job that finished too fast.
//!
//! Needs a live, migrated Postgres (`DATABASE_URL`); see `tests/common/mod.rs`
//! for the skip rules.

mod common;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use chrono::{DateTime, Utc};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use sqlx::PgPool;
use strands_core::ConnectorStatus;
use strands_core::Registry;
use strands_core::connector::{
    Connector, ConnectorError, ConnectorFuture, ConnectorManifest, ImportItemResult, ImportOutcome,
    PreviewItem,
};
use strands_server::app::{AppState, router};
use strands_server::auth::identity::BoxFuture;
use strands_server::auth::{AuthError, ConsentRequest, Identity, IdentityProvider};
use strands_server::config::AuthConfig;
use strands_server::connectors::ledger;
use tokio::sync::Notify;
use tower::ServiceExt;
use uuid::Uuid;

const CONNECTOR: &str = "test-job";

/// The item key the connector should block inside, and the two gates a test
/// uses to know it arrived and to let it go.
#[derive(Default)]
struct Hold {
    key: Mutex<Option<String>>,
    reached: Notify,
    release: Notify,
}

impl Hold {
    fn hold(&self, item_key: &str) {
        *self.key.lock().expect("hold key") = Some(item_key.to_owned());
    }

    fn is_held(&self, item_key: &str) -> bool {
        self.key.lock().expect("hold key").as_deref() == Some(item_key)
    }
}

struct TestJobConnector {
    pool: PgPool,
    hold: Arc<Hold>,
}

impl Connector for TestJobConnector {
    fn manifest(&self) -> ConnectorManifest {
        ConnectorManifest {
            id: CONNECTOR,
            label: "Test Job",
            scopes: &[],
        }
    }

    fn status<'a>(
        &'a self,
        _user: Uuid,
    ) -> ConnectorFuture<'a, Result<ConnectorStatus, ConnectorError>> {
        Box::pin(async { Ok(ConnectorStatus::Connected) })
    }

    fn auth(&self, _user: Uuid) -> Result<(), ConnectorError> {
        Ok(())
    }

    fn preview<'a>(
        &'a self,
        user: Uuid,
    ) -> ConnectorFuture<'a, Result<Vec<PreviewItem>, ConnectorError>> {
        Box::pin(async move {
            let candidates: Vec<String> = ["item-1", "item-2", "item-3", "bad-item"]
                .iter()
                .map(|key| (*key).to_owned())
                .collect();
            let existing = ledger::existing_keys(&self.pool, user, CONNECTOR, &candidates)
                .await
                .map_err(|error| ConnectorError(format!("read ledger: {error}")))?;
            Ok(candidates
                .into_iter()
                .map(|item_key| {
                    let already_imported = existing.contains(&item_key);
                    PreviewItem {
                        label: format!("Test item {item_key}"),
                        timestamp: DateTime::<Utc>::from_timestamp(0, 0).expect("epoch"),
                        already_imported,
                        item_key,
                    }
                })
                .collect())
        })
    }

    /// Imports one key per call (the runner asks for exactly one) and fails
    /// every key containing `bad`, which is what the needs-attention test needs.
    fn import<'a>(
        &'a self,
        user: Uuid,
        item_keys: Vec<String>,
    ) -> ConnectorFuture<'a, Result<Vec<ImportItemResult>, ConnectorError>> {
        Box::pin(async move {
            let mut results = Vec::with_capacity(item_keys.len());
            for item_key in item_keys {
                if self.hold.is_held(&item_key) {
                    self.hold.reached.notify_one();
                    self.hold.release.notified().await;
                }
                if item_key.contains("bad") {
                    results.push(ImportItemResult {
                        item_key,
                        outcome: ImportOutcome::Failed("media unavailable".to_owned()),
                    });
                    continue;
                }

                let mut tx = self
                    .pool
                    .begin()
                    .await
                    .map_err(|error| ConnectorError(format!("begin tx: {error}")))?;
                let inserted =
                    ledger::record_import(&mut tx, user, CONNECTOR, &item_key, "test-hash", None)
                        .await
                        .map_err(|error| ConnectorError(format!("record import: {error}")))?;
                tx.commit()
                    .await
                    .map_err(|error| ConnectorError(format!("commit: {error}")))?;
                results.push(ImportItemResult {
                    item_key,
                    outcome: if inserted {
                        ImportOutcome::Imported
                    } else {
                        ImportOutcome::SkippedAlreadyImported
                    },
                });
            }
            Ok(results)
        })
    }

    fn disconnect<'a>(&'a self, _user: Uuid) -> ConnectorFuture<'a, Result<(), ConnectorError>> {
        Box::pin(async { Ok(()) })
    }
}

struct UnusedIdentity;

impl IdentityProvider for UnusedIdentity {
    fn consent_url(&self, _request: &ConsentRequest<'_>) -> String {
        "https://accounts.example/consent".to_owned()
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

fn app(pool: &PgPool, hold: Arc<Hold>) -> Router {
    let mut registry = Registry::new();
    registry.register(TestJobConnector {
        pool: pool.clone(),
        hold,
    });

    let state = AppState::new(
        pool.clone(),
        AuthConfig {
            client_id: "unused-client-id".into(),
            issuer: "https://identity.example".into(),
            public_base_url: "https://test.example".into(),
            cookie_secure: true,
            session_ttl_days: 30,
        },
        std::sync::Arc::new(UnusedIdentity),
        std::sync::Arc::new(registry),
        std::sync::Arc::new(strands_server::summary::LiteLlmSummarizer::new(
            strands_server::llm::LiteLlmClient::new("http://unused.invalid", "unused"),
        )),
    );
    router(state)
}

struct TestUser {
    id: Uuid,
    cookie: String,
}

async fn user(pool: &PgPool, label: &str) -> TestUser {
    let user_id = Uuid::new_v4();
    let session_id = Uuid::new_v4();
    sqlx::query("INSERT INTO users (id, google_sub, email, name) VALUES ($1, $2, $3, 'Test')")
        .bind(user_id)
        .bind(format!("import-jobs-subject-{user_id}"))
        .bind(format!("import-jobs-{label}-{user_id}@example.com"))
        .execute(pool)
        .await
        .expect("insert test user");
    sqlx::query("INSERT INTO sessions (id, user_id, expires_at) VALUES ($1, $2, $3)")
        .bind(session_id)
        .bind(user_id)
        .bind(Utc::now() + chrono::Duration::hours(1))
        .execute(pool)
        .await
        .expect("insert test session");
    TestUser {
        id: user_id,
        cookie: format!("strands_session={session_id}"),
    }
}

async fn body_json(response: axum::response::Response) -> (StatusCode, Value) {
    let status = response.status();
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("read body")
        .to_bytes();
    let value = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes).expect("response body as JSON")
    };
    (status, value)
}

async fn get(app: &Router, user: &TestUser, path: &str) -> (StatusCode, Value) {
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(path)
                .header(header::COOKIE, &user.cookie)
                .body(Body::empty())
                .expect("build request"),
        )
        .await
        .expect("router response");
    body_json(response).await
}

async fn post(app: &Router, user: &TestUser, path: &str, body: Value) -> (StatusCode, Value) {
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(path)
                .header(header::COOKIE, &user.cookie)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::to_vec(&body).expect("serialize body"),
                ))
                .expect("build request"),
        )
        .await
        .expect("router response");
    body_json(response).await
}

/// POST an import and return the job id it answers with.
async fn start_import(app: &Router, user: &TestUser, item_keys: &[&str]) -> Uuid {
    let (status, body) = post(
        app,
        user,
        &format!("/api/v1/connectors/{CONNECTOR}/import"),
        json!({ "item_keys": item_keys, "container": "Test Container" }),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    body["job_id"]
        .as_str()
        .expect("job id in the accepted body")
        .parse::<Uuid>()
        .expect("job id is a uuid")
}

fn job_path(job_id: Uuid) -> String {
    format!("/api/v1/connectors/{CONNECTOR}/jobs/{job_id}")
}

/// Poll the job view until `done` accepts it.
async fn wait_for(
    app: &Router,
    user: &TestUser,
    path: &str,
    what: &str,
    done: impl Fn(&Value) -> bool,
) -> Value {
    for _ in 0..800 {
        let (status, body) = get(app, user, path).await;
        assert_eq!(status, StatusCode::OK, "{what}: {body}");
        if done(&body) {
            return body;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("{what} never happened");
}

#[tokio::test]
async fn import_answers_with_a_job_that_completes_every_phase() {
    let Some(pool) = common::connect("import_jobs").await else {
        return;
    };
    let app = app(&pool, Arc::new(Hold::default()));
    let user = user(&pool, "phases").await;

    let job_id = start_import(&app, &user, &["item-1", "item-2"]).await;
    let job = wait_for(&app, &user, &job_path(job_id), "job completes", |job| {
        job["status"] == "done"
    })
    .await;

    assert_eq!(job["id"], job_id.to_string());
    assert_eq!(job["connector"], CONNECTOR);
    assert_eq!(job["container"], "Test Container");
    assert_eq!(job["imported"], 2);
    assert_eq!(job["percent"], 100, "{job}");
    assert_eq!(job["issues"], json!([]));

    let phases = job["phases"].as_array().expect("phases array");
    assert_eq!(phases.len(), 3, "{phases:?}");
    let named = |name: &str| {
        phases
            .iter()
            .find(|phase| phase["phase"] == name)
            .unwrap_or_else(|| panic!("{name} phase missing: {phases:?}"))
            .clone()
    };
    let connect = named("connect");
    assert_eq!(connect["state"], "completed");
    let import = named("import");
    assert_eq!(import["state"], "completed");
    assert_eq!(import["done"], 2);
    assert_eq!(import["total"], 2);
    assert_eq!(named("summarize")["state"], "completed");

    // The rows are really there, not just counted.
    let (status, preview) = get(
        &app,
        &user,
        &format!("/api/v1/connectors/{CONNECTOR}/preview"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{preview}");
    let imported_keys: Vec<&str> = preview["items"]
        .as_array()
        .expect("items array")
        .iter()
        .filter(|item| item["already_imported"].as_bool() == Some(true))
        .map(|item| item["item_key"].as_str().expect("item key"))
        .collect();
    assert_eq!(imported_keys, vec!["item-1", "item-2"], "{preview}");

    // Latest hands the same job back, so a reload restores the view.
    let (status, latest) = get(
        &app,
        &user,
        &format!("/api/v1/connectors/{CONNECTOR}/jobs/latest"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{latest}");
    assert_eq!(latest["id"], job_id.to_string());
}

#[tokio::test]
async fn a_failing_item_lands_as_a_needs_attention_issue() {
    let Some(pool) = common::connect("import_jobs").await else {
        return;
    };
    let app = app(&pool, Arc::new(Hold::default()));
    let user = user(&pool, "issue").await;

    let job_id = start_import(&app, &user, &["item-1", "bad-item"]).await;
    let job = wait_for(
        &app,
        &user,
        &job_path(job_id),
        "job needs attention",
        |job| job["status"] == "needs_attention",
    )
    .await;

    assert_eq!(job["imported"], 1, "{job}");
    let issues = job["issues"].as_array().expect("issues array");
    assert_eq!(issues.len(), 1, "{issues:?}");
    assert_eq!(issues[0]["level"], "error");
    assert_eq!(issues[0]["item_key"], "bad-item");
    assert_eq!(issues[0]["resolved"], false);
    assert_eq!(issues[0]["message"], "media unavailable");

    // The failed item wrote nothing; the good one did.
    let (_, preview) = get(
        &app,
        &user,
        &format!("/api/v1/connectors/{CONNECTOR}/preview"),
    )
    .await;
    let item = |key: &str| {
        preview["items"]
            .as_array()
            .expect("items array")
            .iter()
            .find(|item| item["item_key"] == key)
            .expect("item in preview")
            .clone()
    };
    assert_eq!(item("item-1")["already_imported"].as_bool(), Some(true));
    assert_eq!(item("bad-item")["already_imported"].as_bool(), Some(false));
}

#[tokio::test]
async fn cancel_stops_at_the_next_item_boundary_and_keeps_landed_rows() {
    let Some(pool) = common::connect("import_jobs").await else {
        return;
    };
    let hold = Arc::new(Hold::default());
    hold.hold("item-2");
    let app = app(&pool, Arc::clone(&hold));
    let user = user(&pool, "cancel").await;

    let job_id = start_import(&app, &user, &["item-1", "item-2", "item-3"]).await;

    // item-1 lands, then the runner blocks inside item-2: the job is provably
    // mid-run, one item away from where the cancel has to take effect.
    tokio::time::timeout(Duration::from_secs(10), hold.reached.notified())
        .await
        .expect("the runner reached the held item");

    let (status, cancelled) = post(
        &app,
        &user,
        &format!("{}/cancel", job_path(job_id)),
        json!({}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{cancelled}");
    assert_eq!(cancelled["status"], "cancelled", "{cancelled}");
    assert_eq!(
        cancelled["imported"], 1,
        "only item-1 had landed when the cancel arrived: {cancelled}"
    );

    hold.release.notify_one();

    // item-2 finishes inside its own transaction, then the loop stops: no third
    // item is ever asked for.
    let job = wait_for(
        &app,
        &user,
        &job_path(job_id),
        "the in-flight item finishes",
        |job| job["phases"][1]["state"] == "cancelled",
    )
    .await;
    assert_eq!(job["status"], "cancelled", "{job}");
    assert_eq!(job["imported"], 2, "{job}");
    assert_eq!(job["phases"][1]["state"], "cancelled", "{job}");

    tokio::time::sleep(Duration::from_millis(200)).await;
    let (_, settled) = get(&app, &user, &job_path(job_id)).await;
    assert_eq!(
        settled["phases"][1]["done"], 2,
        "no item ran after the stop: {settled}"
    );
    assert_eq!(settled["imported"], 2, "{settled}");

    // What landed is what the ledger holds: item-1 and item-2, never item-3.
    let (_, preview) = get(
        &app,
        &user,
        &format!("/api/v1/connectors/{CONNECTOR}/preview"),
    )
    .await;
    let imported: Vec<&str> = preview["items"]
        .as_array()
        .expect("items array")
        .iter()
        .filter(|item| item["already_imported"].as_bool() == Some(true))
        .map(|item| item["item_key"].as_str().expect("item key"))
        .collect();
    assert_eq!(imported, vec!["item-1", "item-2"], "{preview}");

    // Cancelling again is not an error and does not rewrite the count.
    let (status, again) = post(
        &app,
        &user,
        &format!("{}/cancel", job_path(job_id)),
        json!({}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{again}");
    assert_eq!(again["status"], "cancelled");
    assert_eq!(again["imported"], 2);
}

#[tokio::test]
async fn latest_returns_the_newest_job_and_ignores_other_users() {
    let Some(pool) = common::connect("import_jobs").await else {
        return;
    };
    let app = app(&pool, Arc::new(Hold::default()));
    let other = user(&pool, "latest-other").await;
    let user = user(&pool, "latest").await;

    let first = start_import(&app, &user, &["item-1"]).await;
    wait_for(&app, &user, &job_path(first), "first job", |job| {
        job["status"] == "done"
    })
    .await;

    let second = start_import(&app, &user, &["item-2"]).await;
    wait_for(&app, &user, &job_path(second), "second job", |job| {
        job["status"] == "done"
    })
    .await;

    let (status, latest) = get(
        &app,
        &user,
        &format!("/api/v1/connectors/{CONNECTOR}/jobs/latest"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{latest}");
    assert_eq!(latest["id"], second.to_string(), "{latest}");

    // Another user's latest is their own (empty) history, not this one's.
    let (status, _) = get(
        &app,
        &other,
        &format!("/api/v1/connectors/{CONNECTOR}/jobs/latest"),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "jobs are user-scoped");

    // And the job itself does not leak either.
    let (status, _) = get(&app, &other, &job_path(second)).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

/// A job header is read from one snapshot, so a poll taken while an item is
/// landing sees either the old counters or the new ones -- never `done = 2`
/// beside `imported = 1`.
///
/// The rig holds `job_phases` under an exclusive lock and leaves a completion
/// uncommitted. The header read has to read `jobs` first and then wait on
/// `job_phases`; only then does the completion commit, landing inside the gap
/// between the two reads. The lock is table-wide, so hold it briefly (about 1s max).
#[tokio::test]
async fn a_job_header_never_mixes_counters_from_two_snapshots() {
    use strands_core::{JobKind, JobPhase, JobPhaseState, JobState};

    let Some(pool) = common::connect("import_jobs").await else {
        return;
    };
    let user = user(&pool, "snapshot").await;

    // Seed a job that already landed item-1: imported = 1, import phase done = 1.
    let job_id = Uuid::new_v4();
    let mut seed = pool.begin().await.expect("begin seed");
    sqlx::query(
        "INSERT INTO jobs (id, user_id, kind, payload, state, connector, container, imported) \
         VALUES ($1, $2, $3, $4::jsonb, $5, $6, 'Test Container', 1)",
    )
    .bind(job_id)
    .bind(user.id)
    .bind(JobKind::Import)
    .bind(
        json!({ "item_keys": ["item-1", "item-2", "item-3"], "container": "Test Container" })
            .to_string(),
    )
    .bind(JobState::Running)
    .bind(CONNECTOR)
    .execute(&mut *seed)
    .await
    .expect("insert job");

    let phases = [
        (
            JobPhase::Connect,
            JobPhaseState::Completed,
            0i32,
            0i32,
            0i32,
        ),
        (JobPhase::Import, JobPhaseState::Running, 1i32, 3i32, 1i32),
        (
            JobPhase::Summarize,
            JobPhaseState::Pending,
            0i32,
            0i32,
            2i32,
        ),
    ];
    for (phase, state, done, total, position) in phases {
        sqlx::query(
            "INSERT INTO job_phases (id, job_id, user_id, phase, state, done, total, position) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8)",
        )
        .bind(Uuid::new_v4())
        .bind(job_id)
        .bind(user.id)
        .bind(phase)
        .bind(state)
        .bind(done)
        .bind(total)
        .bind(position)
        .execute(&mut *seed)
        .await
        .expect("insert phase");
    }
    seed.commit().await.expect("commit seed");

    // The next item lands: imported = 2 and import phase done = 2, uncommitted
    // while the header read is in flight.
    let mut landing = pool.begin().await.expect("begin landing");
    sqlx::query("LOCK TABLE job_phases IN ACCESS EXCLUSIVE MODE")
        .execute(&mut *landing)
        .await
        .expect("lock job_phases");
    sqlx::query("UPDATE jobs SET imported = 2 WHERE id = $1")
        .bind(job_id)
        .execute(&mut *landing)
        .await
        .expect("bump imported");
    sqlx::query("UPDATE job_phases SET done = 2 WHERE job_id = $1 AND phase = $2")
        .bind(job_id)
        .bind(JobPhase::Import)
        .execute(&mut *landing)
        .await
        .expect("bump done");

    // The reader gets its own single-connection pool so its pid is identifiable.
    let reader_pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .connect(&std::env::var("DATABASE_URL").expect("DATABASE_URL"))
        .await
        .expect("connect reader pool");
    let reader_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&reader_pool)
        .await
        .expect("reader backend pid");
    let reader_app = app(&reader_pool, Arc::new(Hold::default()));
    let path = job_path(job_id);
    let reader = tokio::spawn(async move { get(&reader_app, &user, &path).await });

    // Wait until this reader is blocked on `job_phases`; it has then read
    // the old `imported` counter, so committing now lands in the gap.
    let mut spins = 0;
    loop {
        let waiting: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM pg_locks l \
             JOIN pg_stat_activity a ON a.pid = l.pid \
             WHERE NOT l.granted AND l.relation = 'job_phases'::regclass \
               AND l.pid = $1 AND a.query LIKE '%FROM job_phases%'",
        )
        .bind(reader_pid)
        .fetch_one(&pool)
        .await
        .expect("read pg_locks");
        if waiting > 0 {
            break;
        }
        spins += 1;
        assert!(spins < 200, "the header read never waited on job_phases");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }

    landing.commit().await.expect("commit the landing");

    let (status, header) = reader.await.expect("header read task");
    assert_eq!(status, StatusCode::OK, "{header}");
    assert_eq!(
        header["imported"], 1,
        "rig did not straddle the commit: {header}"
    );
    assert_eq!(header["phases"][1]["done"], 1, "{header}");
    assert_eq!(
        header["imported"], header["phases"][1]["done"],
        "a header read mixed two snapshots: {header}"
    );
}
