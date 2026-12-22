//! Deterministic fault-injection and three-path consistency checks for
//! `HostedStart::message_id` and `TaskHost::{published, aborted}` (ADR-0060).
//!
//! Uses only loopback listeners, isolated temp directories, and synthetic
//! payloads — no external network, credentials, or personal sessions.

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use basis_a2a::{
    A2aServer, A2aService, AgentIdentity, Authenticator, BearerToken, HostError, HostedProgress,
    HostedStanding, HostedStart, Principal, Refusal, RequestHead, Security, ServeConfig, TaskHost,
    Workflow, Workflows,
    a2a::{
        GetTaskRequest, HttpAuthSecurityScheme, ListTasksRequest, Message, Part, Role,
        SecurityScheme, SendMessageConfiguration, SendMessageRequest, SendMessageResponse,
        StreamResponse, SubscribeToTaskRequest, TaskPushNotificationConfig, TaskState, error_code,
    },
};
use futures::{
    FutureExt, StreamExt,
    future::BoxFuture,
    stream::{self, BoxStream},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::{Notify, watch};

use super::harness::sse_events;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
enum JournalOutcome {
    Prepared,
    Working,
    Asking(String),
    Completed(String),
    Failed(String),
    Canceled,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct JournalRecord {
    principal: String,
    message_id: String,
    context_id: String,
    outcome: JournalOutcome,
}

impl JournalRecord {
    fn standing(&self) -> HostedStanding {
        match &self.outcome {
            JournalOutcome::Prepared => HostedStanding::Submitted,
            JournalOutcome::Working => HostedStanding::Working,
            JournalOutcome::Asking(question) => HostedStanding::InputRequired {
                parts: vec![Part::text(question.clone())],
            },
            JournalOutcome::Completed(text) => HostedStanding::Completed {
                parts: vec![Part::text(text.clone())],
            },
            JournalOutcome::Failed(error) => HostedStanding::Failed {
                error: error.clone(),
            },
            JournalOutcome::Canceled => HostedStanding::Canceled,
        }
    }
}

struct Pending {
    prompt: String,
}

struct Job {
    record: JournalRecord,
    launch: Option<Pending>,
    standing: watch::Sender<HostedStanding>,
    cancel: watch::Sender<bool>,
}

impl Job {
    fn new(record: JournalRecord, launch: Option<Pending>) -> Self {
        let standing = watch::channel(record.standing()).0;
        Self {
            record,
            launch,
            standing,
            cancel: watch::channel(false).0,
        }
    }
}

#[derive(Debug, Default, Clone)]
struct Trace {
    starts: Vec<(String, String, BTreeMap<String, String>)>,
    published: Vec<String>,
    aborted: Vec<String>,
    settled: Vec<String>,
    progress: Vec<String>,
    cancels: Vec<String>,
    launches: Vec<String>,
    /// Chronological event tags (`"published:<id>"`, `"settled:<id>"`, etc.)
    /// for asserting strict ordering across concurrent calls.
    events: Vec<String>,
}

struct Barrier {
    entered: Notify,
    release: Notify,
    armed: Mutex<bool>,
}

impl Barrier {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            entered: Notify::new(),
            release: Notify::new(),
            armed: Mutex::new(true),
        })
    }

    async fn hit(&self) {
        let should_wait = {
            let mut armed = self.armed.lock().unwrap();
            if *armed {
                *armed = false;
                true
            } else {
                false
            }
        };
        if should_wait {
            self.entered.notify_waiters();
            self.release.notified().await;
        }
    }
}

struct Inner {
    jobs: HashMap<String, Job>,
    seen: HashSet<(String, String)>,
    trace: Trace,
}

/// A deterministic, durable two-phase `TaskHost` with fault-injection hooks.
struct TwoPhaseTestHost {
    journal_dir: PathBuf,
    a2a_state_dir: PathBuf,
    max_active: usize,
    hold_workers: Arc<Notify>,
    hold_mode: bool,
    workflows_barrier: Option<Arc<Barrier>>,
    standing_barrier: Option<Arc<Barrier>>,
    published_barrier: Option<Arc<Barrier>>,
    aborted_barrier: Option<Arc<Barrier>>,
    fail_standing_once: Mutex<bool>,
    published_delay: Option<Duration>,
    state: Arc<Mutex<Inner>>,
}

impl TwoPhaseTestHost {
    fn open(journal_dir: PathBuf, a2a_state_dir: PathBuf, max_active: usize) -> io::Result<Self> {
        fs::create_dir_all(&journal_dir)?;
        let mut inner = Inner {
            jobs: HashMap::new(),
            seen: HashSet::new(),
            trace: Trace::default(),
        };
        for item in fs::read_dir(&journal_dir)? {
            let path = item?.path();
            if path.extension().is_none_or(|ext| ext != "json") {
                continue;
            }
            let id = path
                .file_stem()
                .expect("stem")
                .to_string_lossy()
                .into_owned();
            let mut record: JournalRecord = serde_json::from_slice(&fs::read(&path)?)?;
            inner
                .seen
                .insert((record.principal.clone(), record.message_id.clone()));
            if matches!(
                record.outcome,
                JournalOutcome::Prepared | JournalOutcome::Working
            ) {
                record.outcome = JournalOutcome::Failed("Interrupted across restart".into());
                write_journal(&journal_dir, &id, &record)?;
            }
            inner.jobs.insert(id, Job::new(record, None));
        }
        Ok(Self {
            journal_dir,
            a2a_state_dir,
            max_active,
            hold_workers: Arc::new(Notify::new()),
            hold_mode: false,
            workflows_barrier: None,
            standing_barrier: None,
            published_barrier: None,
            aborted_barrier: None,
            fail_standing_once: Mutex::new(false),
            published_delay: None,
            state: Arc::new(Mutex::new(inner)),
        })
    }

    fn holding(mut self) -> Self {
        self.hold_mode = true;
        self
    }

    fn with_workflows_barrier(mut self, barrier: Arc<Barrier>) -> Self {
        self.workflows_barrier = Some(barrier);
        self
    }

    fn with_standing_barrier(mut self, barrier: Arc<Barrier>) -> Self {
        self.standing_barrier = Some(barrier);
        self
    }

    fn with_published_barrier(mut self, barrier: Arc<Barrier>) -> Self {
        self.published_barrier = Some(barrier);
        self
    }

    fn with_aborted_barrier(mut self, barrier: Arc<Barrier>) -> Self {
        self.aborted_barrier = Some(barrier);
        self
    }

    fn failing_first_standing(self) -> Self {
        *self.fail_standing_once.lock().unwrap() = true;
        self
    }

    fn with_published_delay(mut self, delay: Duration) -> Self {
        self.published_delay = Some(delay);
        self
    }

    fn trace(&self) -> Trace {
        self.state.lock().unwrap().trace.clone()
    }

    fn release_workers(&self) {
        self.hold_workers.notify_waiters();
    }

    fn active_count(&self) -> usize {
        self.state
            .lock()
            .unwrap()
            .jobs
            .values()
            .filter(|job| !job.standing.borrow().is_terminal())
            .count()
    }
}

fn write_journal(dir: &Path, id: &str, record: &JournalRecord) -> io::Result<()> {
    let tmp = dir.join(format!("{id}.tmp"));
    let mut file = fs::File::create(&tmp)?;
    file.write_all(&serde_json::to_vec(record).map_err(io::Error::other)?)?;
    file.sync_all()?;
    fs::rename(&tmp, dir.join(format!("{id}.json")))?;
    #[cfg(unix)]
    if let Ok(handle) = fs::File::open(dir) {
        let _ = handle.sync_all();
    }
    Ok(())
}

impl TaskHost for TwoPhaseTestHost {
    fn start(&self, start: HostedStart) -> BoxFuture<'_, Result<String, HostError>> {
        async move {
            let key = (start.principal.clone(), start.message_id.clone());
            let mut state = self.state.lock().unwrap();
            if state.seen.contains(&key) {
                return Err(HostError::Refused("duplicate messageId".into()));
            }
            let active = state
                .jobs
                .values()
                .filter(|job| !job.standing.borrow().is_terminal())
                .count();
            if active >= self.max_active {
                return Err(HostError::Busy("capacity reached".into()));
            }
            if let Some(prev) = &start.continues {
                let prior = state
                    .jobs
                    .get(prev)
                    .ok_or_else(|| HostError::Refused("missing predecessor".into()))?;
                if prior.record.principal != start.principal
                    || prior.record.context_id != start.context_id
                {
                    return Err(HostError::Refused("context mismatch".into()));
                }
                if !prior.standing.borrow().is_terminal() {
                    return Err(HostError::Busy("context still active".into()));
                }
            }
            let id = start.task_id.clone();
            if start.prompt == "inject-index-failure" {
                // Deterministically break atomic rename for this exact task id.
                fs::create_dir_all(self.a2a_state_dir.join("tasks").join(format!("{id}.json")))
                    .map_err(|e| HostError::Internal(e.to_string()))?;
            }
            let record = JournalRecord {
                principal: start.principal.clone(),
                message_id: start.message_id.clone(),
                context_id: start.context_id.clone(),
                outcome: JournalOutcome::Prepared,
            };
            write_journal(&self.journal_dir, &id, &record)
                .map_err(|e| HostError::Internal(format!("persist prepared: {e}")))?;
            state
                .trace
                .starts
                .push((id.clone(), start.message_id, start.attributes));
            state.seen.insert(key);
            state.jobs.insert(
                id.clone(),
                Job::new(
                    record,
                    Some(Pending {
                        prompt: start.prompt,
                    }),
                ),
            );
            Ok(id)
        }
        .boxed()
    }

    fn published(&self, id: &str) -> BoxFuture<'_, ()> {
        let id = id.to_owned();
        let barrier = self.published_barrier.clone();
        async move {
            if let Some(delay) = self.published_delay {
                tokio::time::sleep(delay).await;
            }
            if let Some(barrier) = barrier {
                barrier.hit().await;
            }
            let launch = {
                let mut state = self.state.lock().unwrap();
                state.trace.published.push(id.clone());
                state.trace.events.push(format!("published:{id}"));
                let Some(job) = state.jobs.get_mut(&id) else {
                    return;
                };
                let Some(launch) = job.launch.take() else {
                    return;
                };
                job.record.outcome = JournalOutcome::Working;
                let _ = write_journal(&self.journal_dir, &id, &job.record);
                job.standing.send_replace(HostedStanding::Working);
                let cancel = job.cancel.subscribe();
                state.trace.launches.push(id.clone());
                (launch, cancel)
            };
            let (launch, mut cancel) = launch;
            let shared = Arc::clone(&self.state);
            let dir = self.journal_dir.clone();
            let hold = self.hold_mode;
            let gate = Arc::clone(&self.hold_workers);
            tokio::spawn(async move {
                let outcome = if *cancel.borrow() {
                    JournalOutcome::Canceled
                } else if hold || launch.prompt == "hold" {
                    let canceled = tokio::select! {
                        _ = cancel.wait_for(|c| *c) => true,
                        () = gate.notified() => false,
                    };
                    if canceled || *cancel.borrow() {
                        JournalOutcome::Canceled
                    } else {
                        JournalOutcome::Completed(format!("done:{}", launch.prompt))
                    }
                } else {
                    JournalOutcome::Completed(format!("done:{}", launch.prompt))
                };
                let mut state = shared.lock().unwrap();
                if let Some(job) = state.jobs.get_mut(&id) {
                    job.record.outcome = outcome;
                    let _ = write_journal(&dir, &id, &job.record);
                    job.standing.send_replace(job.record.standing());
                }
            });
        }
        .boxed()
    }

    fn aborted(&self, id: &str) -> BoxFuture<'_, ()> {
        let id = id.to_owned();
        let barrier = self.aborted_barrier.clone();
        async move {
            if let Some(barrier) = barrier {
                barrier.hit().await;
            }
            let mut state = self.state.lock().unwrap();
            state.trace.aborted.push(id.clone());
            state.trace.events.push(format!("aborted:{id}"));
            if let Some(job) = state.jobs.get_mut(&id)
                && job.launch.take().is_some()
            {
                job.record.outcome = JournalOutcome::Failed("Aborted before publication".into());
                let _ = write_journal(&self.journal_dir, &id, &job.record);
                job.standing.send_replace(job.record.standing());
            }
        }
        .boxed()
    }

    fn workflows(&self, _id: &str) -> BoxFuture<'_, Option<Vec<String>>> {
        let barrier = self.workflows_barrier.clone();
        async move {
            if let Some(barrier) = barrier {
                barrier.hit().await;
            }
            None
        }
        .boxed()
    }

    fn standing(&self, id: &str) -> BoxFuture<'_, Result<HostedStanding, HostError>> {
        let id = id.to_owned();
        let barrier = self.standing_barrier.clone();
        let fail_now = {
            let mut flag = self.fail_standing_once.lock().unwrap();
            if *flag {
                *flag = false;
                true
            } else {
                false
            }
        };
        async move {
            if let Some(barrier) = barrier {
                barrier.hit().await;
            }
            if fail_now {
                return Err(HostError::Internal("injected standing failure".into()));
            }
            self.state
                .lock()
                .unwrap()
                .jobs
                .get(&id)
                .map(|job| job.record.standing())
                .ok_or_else(|| HostError::Internal(format!("missing job {id}")))
        }
        .boxed()
    }

    fn cancel(&self, id: &str) -> BoxFuture<'_, Result<(), HostError>> {
        let id = id.to_owned();
        async move {
            let mut state = self.state.lock().unwrap();
            state.trace.cancels.push(id.clone());
            state.trace.events.push(format!("cancel:{id}"));
            let job = state
                .jobs
                .get_mut(&id)
                .ok_or_else(|| HostError::Internal(format!("missing job {id}")))?;
            job.cancel.send_replace(true);
            if job.launch.take().is_some() {
                job.record.outcome = JournalOutcome::Canceled;
                let _ = write_journal(&self.journal_dir, &id, &job.record);
                job.standing.send_replace(HostedStanding::Canceled);
            }
            Ok(())
        }
        .boxed()
    }

    fn settled(&self, id: &str) -> BoxFuture<'_, Result<(), HostError>> {
        let id = id.to_owned();
        let rx = {
            let mut state = self.state.lock().unwrap();
            state.trace.settled.push(id.clone());
            state.trace.events.push(format!("settled:{id}"));
            state
                .jobs
                .get(&id)
                .map(|job| job.standing.subscribe())
                .ok_or_else(|| HostError::Internal(format!("missing job {id}")))
        };
        async move {
            let mut rx = rx?;
            let _ = rx.wait_for(HostedStanding::is_terminal).await;
            Ok(())
        }
        .boxed()
    }

    fn progress(&self, id: &str) -> BoxStream<'static, HostedProgress> {
        let mut state = self.state.lock().unwrap();
        state.trace.progress.push(id.to_owned());
        state.trace.events.push(format!("progress:{id}"));
        stream::empty().boxed()
    }
}

fn identity() -> AgentIdentity {
    AgentIdentity::new("lifecycle-host", "Two-phase lifecycle test host.")
}

fn list_all() -> ListTasksRequest {
    serde_json::from_value(json!({})).unwrap()
}

fn msg_req(
    message_id: &str,
    text: &str,
    context_id: Option<&str>,
    return_immediately: bool,
) -> SendMessageRequest {
    SendMessageRequest {
        message: Message {
            message_id: message_id.to_string(),
            context_id: context_id.map(str::to_owned),
            ..Message::new(Role::User, vec![Part::text(text)])
        },
        configuration: Some(SendMessageConfiguration {
            accepted_output_modes: None,
            task_push_notification_config: None,
            history_length: None,
            return_immediately: Some(return_immediately),
        }),
        metadata: None,
        tenant: None,
    }
}

fn msg_json(message_id: &str, text: &str, context_id: Option<&str>) -> Value {
    let mut message = json!({
        "messageId": message_id,
        "role": "ROLE_USER",
        "parts": [{"text": text}],
    });
    if let Some(ctx) = context_id {
        message["contextId"] = json!(ctx);
    }
    json!({ "message": message })
}

struct AttributedAuth;

impl Authenticator for AttributedAuth {
    fn authenticate<'a>(
        &'a self,
        head: &'a RequestHead,
    ) -> BoxFuture<'a, Result<Principal, Refusal>> {
        let token = head
            .headers
            .get(axum::http::header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.strip_prefix("Bearer "))
            .map(str::to_owned);
        async move {
            match token.as_deref() {
                Some("alice-token") => Ok(Principal::new("alice")
                    .unwrap()
                    .with_attribute("verified_role", "reviewer")),
                Some("bob-token") => Ok(Principal::new("bob")
                    .unwrap()
                    .with_attribute("verified_role", "observer")),
                _ => Err(Refusal::Unauthenticated),
            }
        }
        .boxed()
    }

    fn security(&self) -> Option<Security> {
        Some(Security::required(
            "bearer",
            SecurityScheme::HttpAuth(HttpAuthSecurityScheme {
                scheme: "Bearer".into(),
                description: None,
                bearer_format: Some("test".into()),
            }),
        ))
    }
}

/// Verifies that `HostedStart::message_id` is identical across JSON-RPC,
/// HTTP+JSON, and direct `A2aService` paths (both blocking and streaming),
/// while `Principal::attributes` carries only authenticator-vouched claims.
#[tokio::test]
async fn initial_message_id_is_consistent_across_all_three_paths() {
    let root = tempfile::tempdir().unwrap();
    let a2a_dir = root.path().join("a2a");
    let host =
        Arc::new(TwoPhaseTestHost::open(root.path().join("host"), a2a_dir.clone(), 8).unwrap());
    let service = A2aService::open(
        ServeConfig::hosted(identity(), a2a_dir, Arc::clone(&host) as _)
            .with_authenticator(Arc::new(AttributedAuth)),
    )
    .unwrap();
    let server = A2aServer::bind("127.0.0.1:0".parse().unwrap(), service.clone())
        .await
        .unwrap();
    let rpc_url = server.endpoint().to_string();
    let rest_url = server.http_json_url();
    tokio::spawn(server.serve());
    let http = reqwest::Client::new();

    // 1. Direct A2aService::send_message
    let alice = Principal::new("alice").unwrap();
    let SendMessageResponse::Task(direct) = service
        .send_message(&alice, msg_req("id-direct", "direct", None, false))
        .await
        .unwrap()
    else {
        panic!("task")
    };
    assert_eq!(direct.status.state, TaskState::Completed);
    assert_eq!(direct.history.as_ref().unwrap()[0].message_id, "id-direct");

    // 2. Direct A2aService::send_streaming_message
    let mut direct_stream = service
        .send_streaming_message(&alice, msg_req("id-direct-stream", "direct-s", None, false))
        .await
        .unwrap();
    let mut direct_events = Vec::new();
    while let Some(ev) = direct_stream.next().await {
        direct_events.push(ev);
    }
    let terminal_stream_completed = match direct_events.last() {
        Some(StreamResponse::StatusUpdate(u)) => u.status.state == TaskState::Completed,
        Some(StreamResponse::Task(t)) => t.status.state == TaskState::Completed,
        _ => false,
    };
    assert!(
        terminal_stream_completed,
        "direct stream should end Completed: {direct_events:?}"
    );

    // 3. JSON-RPC SendMessage
    let rpc_resp: Value = http
        .post(&rpc_url)
        .header("A2A-Version", "1.0")
        .bearer_auth("alice-token")
        .json(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "SendMessage",
            "params": msg_json("id-rpc", "rpc", None),
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        rpc_resp["result"]["task"]["status"]["state"],
        "TASK_STATE_COMPLETED"
    );
    assert_eq!(
        rpc_resp["result"]["task"]["history"][0]["messageId"],
        "id-rpc"
    );

    // 4. JSON-RPC SendStreamingMessage
    let rpc_sse = http
        .post(&rpc_url)
        .header("A2A-Version", "1.0")
        .bearer_auth("alice-token")
        .json(&json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "SendStreamingMessage",
            "params": msg_json("id-rpc-stream", "rpc-s", None),
        }))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    let rpc_events = sse_events(&rpc_sse);
    let rpc_last = rpc_events.last().unwrap();
    let rpc_state = rpc_last["result"]["statusUpdate"]["status"]["state"]
        .as_str()
        .or_else(|| rpc_last["result"]["task"]["status"]["state"].as_str());
    assert_eq!(rpc_state, Some("TASK_STATE_COMPLETED"), "{rpc_last}");

    // 5. HTTP+JSON /json/message:send
    let rest_resp: Value = http
        .post(format!("{rest_url}/message:send"))
        .header("A2A-Version", "1.0")
        .bearer_auth("alice-token")
        .json(&msg_json("id-rest", "rest", None))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(rest_resp["task"]["status"]["state"], "TASK_STATE_COMPLETED");
    assert_eq!(rest_resp["task"]["history"][0]["messageId"], "id-rest");

    // 6. HTTP+JSON /json/message:stream
    let rest_sse = http
        .post(format!("{rest_url}/message:stream"))
        .header("A2A-Version", "1.0")
        .bearer_auth("alice-token")
        .json(&msg_json("id-rest-stream", "rest-s", None))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    let rest_events = sse_events(&rest_sse);
    let rest_last = rest_events.last().unwrap();
    let rest_state = rest_last["statusUpdate"]["status"]["state"]
        .as_str()
        .or_else(|| rest_last["task"]["status"]["state"].as_str());
    assert_eq!(rest_state, Some("TASK_STATE_COMPLETED"), "{rest_last}");

    let trace = host.trace();
    let ids: Vec<&str> = trace.starts.iter().map(|(_, m, _)| m.as_str()).collect();
    assert_eq!(
        ids,
        [
            "id-direct",
            "id-direct-stream",
            "id-rpc",
            "id-rpc-stream",
            "id-rest",
            "id-rest-stream",
        ]
    );
    // Direct calls had no attributes; HTTP calls carried only authenticator attributes,
    // never a smuggled `message_id` attribute.
    assert!(trace.starts[0].2.is_empty());
    assert!(trace.starts[1].2.is_empty());
    for (_, _, attrs) in &trace.starts[2..] {
        assert_eq!(
            attrs.get("verified_role").map(String::as_str),
            Some("reviewer")
        );
        assert!(!attrs.contains_key("message_id"));
    }
    assert_eq!(trace.published.len(), 6);
    assert_eq!(trace.launches.len(), 6);
    assert!(trace.aborted.is_empty());
    service.shutdown().await;
}

/// Verifies sequential duplicates, concurrent retries (new context & existing
/// context), and cross-principal isolation for identical `messageId`s.
#[tokio::test]
async fn duplicate_retries_and_cross_principal_isolation_are_enforced() {
    let root = tempfile::tempdir().unwrap();
    let a2a_dir = root.path().join("a2a");
    let host =
        Arc::new(TwoPhaseTestHost::open(root.path().join("host"), a2a_dir.clone(), 8).unwrap());
    let alice = Principal::new("alice").unwrap();
    let bob = Principal::new("bob").unwrap();
    let service = A2aService::open(
        ServeConfig::hosted(identity(), a2a_dir, Arc::clone(&host) as _)
            .with_principal(alice.clone(), BearerToken::new("a").unwrap())
            .with_principal(bob.clone(), BearerToken::new("b").unwrap()),
    )
    .unwrap();

    // Sequential duplicate rejected for same principal.
    let SendMessageResponse::Task(first) = service
        .send_message(&alice, msg_req("shared-msg", "one", None, false))
        .await
        .unwrap()
    else {
        panic!("task")
    };
    let dup_err = service
        .send_message(&alice, msg_req("shared-msg", "one", None, false))
        .await
        .unwrap_err();
    assert_eq!(dup_err.code, error_code::INVALID_PARAMS);

    // Identical messageId for another principal succeeds independently.
    let SendMessageResponse::Task(bob_task) = service
        .send_message(&bob, msg_req("shared-msg", "bob-one", None, false))
        .await
        .unwrap()
    else {
        panic!("task")
    };
    assert_ne!(bob_task.id, first.id);
    assert_eq!(
        service
            .get_task(
                &bob,
                GetTaskRequest {
                    id: first.id.clone(),
                    history_length: None,
                    tenant: None,
                },
            )
            .await
            .unwrap_err()
            .code,
        error_code::TASK_NOT_FOUND
    );
    assert_eq!(
        service
            .send_message(
                &bob,
                msg_req("bob-steal", "steal", Some(&first.context_id), false),
            )
            .await
            .unwrap_err()
            .code,
        error_code::INVALID_PARAMS
    );

    // Concurrent retries on a new context: exactly one succeeds and publishes.
    let (r1, r2) = tokio::join!(
        service.send_message(&alice, msg_req("race-new", "r", None, false)),
        service.send_message(&alice, msg_req("race-new", "r", None, false)),
    );
    let ok_count = usize::from(r1.is_ok()) + usize::from(r2.is_ok());
    let err = r1.err().or_else(|| r2.err()).expect("one must fail");
    assert_eq!(ok_count, 1);
    assert_eq!(err.code, error_code::INVALID_PARAMS);

    // Concurrent retries on an existing context: serialized by predecessor lock,
    // still exactly one publishes.
    let (c1, c2) = tokio::join!(
        service.send_message(
            &alice,
            msg_req("race-ctx", "follow", Some(&first.context_id), false),
        ),
        service.send_message(
            &alice,
            msg_req("race-ctx", "follow", Some(&first.context_id), false),
        ),
    );
    assert_eq!(usize::from(c1.is_ok()) + usize::from(c2.is_ok()), 1);
    assert_eq!(
        c1.err().or_else(|| c2.err()).unwrap().code,
        error_code::INVALID_PARAMS
    );

    let trace = host.trace();
    assert_eq!(trace.published.len(), 4);
    assert_eq!(trace.launches.len(), 4);
    assert!(trace.aborted.is_empty());
    service.shutdown().await;
}

/// When `Index::persist` fails after `TaskHost::start` returns `Ok(id)`,
/// `TaskHost::aborted` completes synchronously before the error returns,
/// zero workers launch, and capacity is immediately available on the very next call.
#[tokio::test]
async fn index_publication_failure_aborts_immediately_without_launch_or_capacity_stall() {
    let root = tempfile::tempdir().unwrap();
    let a2a_dir = root.path().join("a2a");
    let host =
        Arc::new(TwoPhaseTestHost::open(root.path().join("host"), a2a_dir.clone(), 1).unwrap());
    let alice = Principal::new("alice").unwrap();
    let service = A2aService::open(
        ServeConfig::hosted(identity(), a2a_dir.clone(), Arc::clone(&host) as _)
            .with_principal(alice.clone(), BearerToken::new("a").unwrap())
            .with_live_task_quota(1),
    )
    .unwrap();

    // Inject per-task publish failure inside `start` (blocks rename of `<task_id>.json`).
    let err = service
        .send_message(
            &alice,
            msg_req("fail-1", "inject-index-failure", None, false),
        )
        .await
        .unwrap_err();
    assert_eq!(err.code, error_code::INTERNAL_ERROR);

    // Immediately after the error returns — zero sleep, zero polling:
    let trace = host.trace();
    assert_eq!(trace.aborted.len(), 1);
    assert!(trace.published.is_empty());
    assert!(trace.launches.is_empty());
    assert_eq!(host.active_count(), 0);

    // Also test whole-directory unavailability (e.g., tasks directory moved or unmounted).
    let tasks_dir = a2a_dir.join("tasks");
    let moved_dir = root.path().join("tasks-moved");
    fs::rename(&tasks_dir, &moved_dir).unwrap();
    let err2 = service
        .send_message(&alice, msg_req("fail-2", "normal", None, false))
        .await
        .unwrap_err();
    assert_eq!(err2.code, error_code::INTERNAL_ERROR);
    assert_eq!(host.trace().aborted.len(), 2);
    assert!(host.trace().launches.is_empty());
    assert_eq!(host.active_count(), 0);
    fs::rename(&moved_dir, &tasks_dir).unwrap();

    // Very next request succeeds immediately on the first try — never BUSY/UNSUPPORTED_OPERATION.
    let SendMessageResponse::Task(ok) = service
        .send_message(&alice, msg_req("after-fail", "ok", None, false))
        .await
        .unwrap()
    else {
        panic!("task")
    };
    assert_eq!(ok.status.state, TaskState::Completed);
    assert_eq!(host.trace().published.len(), 1);
    assert_eq!(host.trace().launches.len(), 1);

    // The two failed publishes never entered the A2A index.
    let listed = service.list_tasks(&alice, list_all()).await.unwrap();
    assert_eq!(listed.total_size, 1);
    service.shutdown().await;
}

/// Dropping an in-flight `send_message` future after `start()` returned `Ok(id)`
/// and before `slot.publish()` runs (paused in `TaskHost::workflows().await`)
/// triggers `TaskHost::aborted` via the RAII drop guard, never launches, and
/// releases host capacity.
#[tokio::test]
async fn pre_publish_cancellation_triggers_aborted_and_releases_capacity() {
    let root = tempfile::tempdir().unwrap();
    let a2a_dir = root.path().join("a2a");
    let barrier = Barrier::new();
    let host = Arc::new(
        TwoPhaseTestHost::open(root.path().join("host"), a2a_dir.clone(), 1)
            .unwrap()
            .with_workflows_barrier(Arc::clone(&barrier)),
    );
    let workflows = Workflows::declaring("https://example.invalid/ext/workflows")
        .with_workflow(Workflow::new("run", "Run", "Run work."));
    let alice = Principal::new("alice")
        .unwrap()
        .with_workflows(["run".to_string()]);
    let service = A2aService::open(
        ServeConfig::hosted(identity(), a2a_dir, Arc::clone(&host) as _)
            .with_live_task_quota(1)
            .with_workflows(workflows),
    )
    .unwrap();

    let mut fut =
        Box::pin(service.send_message(&alice, msg_req("cancel-pre", "work", None, false)));
    tokio::select! {
        _ = &mut fut => panic!("should pause inside TaskHost::workflows"),
        () = barrier.entered.notified() => {}
    }
    // Client disconnects before `slot.publish` runs.
    drop(fut);

    // `UnpublishedGuard::drop` spawns `host.aborted(&host_id)`.
    tokio::time::timeout(Duration::from_secs(2), async {
        while host.trace().aborted.is_empty() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("aborted callback must fire on pre-publish drop");

    let trace = host.trace();
    assert_eq!(trace.aborted.len(), 1);
    assert!(trace.published.is_empty());
    assert!(trace.launches.is_empty());
    assert_eq!(host.active_count(), 0);
    assert_eq!(
        service
            .list_tasks(&alice, list_all())
            .await
            .unwrap()
            .total_size,
        0
    );

    // Capacity is immediately free for the next request.
    let SendMessageResponse::Task(ok) = service
        .send_message(&alice, msg_req("after-cancel", "ok", None, false))
        .await
        .unwrap()
    else {
        panic!("task")
    };
    assert_eq!(ok.status.state, TaskState::Completed);
    service.shutdown().await;
}

/// Dropping an in-flight `send_message` future AFTER `slot.publish` succeeded
/// (paused inside `store_push_config().await`) must NEVER skip `TaskHost::published`
/// or `A2aService::drive`.
#[tokio::test]
async fn post_publish_cancellation_during_push_config_still_publishes_and_drives() {
    let root = tempfile::tempdir().unwrap();
    let a2a_dir = root.path().join("a2a");
    let barrier = Barrier::new();
    let host = Arc::new(
        TwoPhaseTestHost::open(root.path().join("host"), a2a_dir.clone(), 2)
            .unwrap()
            .with_standing_barrier(Arc::clone(&barrier)),
    );
    let alice = Principal::new("alice").unwrap();
    let service = A2aService::open(
        ServeConfig::hosted(identity(), a2a_dir, Arc::clone(&host) as _)
            .with_principal(alice.clone(), BearerToken::new("a").unwrap())
            .with_push_notifications()
            .with_private_webhooks(),
    )
    .unwrap();

    // Minimal loopback listener so webhook check passes without external network.
    let hook = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let hook_addr = hook.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = hook.accept().await {
            use tokio::io::AsyncWriteExt;
            let _ = stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n")
                .await;
        }
    });

    let mut req = msg_req("push-drop", "after-publish", None, false);
    req.configuration
        .as_mut()
        .unwrap()
        .task_push_notification_config = Some(TaskPushNotificationConfig {
        url: format!("http://{hook_addr}/hook"),
        id: None,
        task_id: String::new(),
        token: None,
        authentication: None,
        tenant: None,
    });

    let mut fut = Box::pin(service.send_message(&alice, req));
    tokio::select! {
        _ = &mut fut => panic!("should pause inside store_push_config -> standing"),
        () = barrier.entered.notified() => {}
    }
    // Drop caller request after durable `slot.publish` has already succeeded!
    drop(fut);
    // Allow `store_push_config` inside the detached finalization task to continue.
    barrier.release.notify_waiters();

    // Task must still be published, launched once, driven, and reach Completed.
    let task_id = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let listed = service.list_tasks(&alice, list_all()).await.unwrap();
            if listed.total_size == 1 && listed.tasks[0].status.state == TaskState::Completed {
                return listed.tasks[0].id.clone();
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("published task must still run to completion after caller disconnect");

    let trace = host.trace();
    assert_eq!(trace.published, [task_id]);
    assert_eq!(trace.launches.len(), 1);
    assert!(trace.aborted.is_empty());
    service.shutdown().await;
}

/// Simulates pre-publish crash (C2), post-publish crash while Working (C4),
/// and post-completion crash before `finished_ms` (C5), verifying restart
/// recovery never replays unknown side effects and never re-invokes `start`,
/// `published`, or `aborted`.
#[tokio::test]
async fn crash_and_restart_recovery_respects_side_effect_boundary() {
    let root = tempfile::tempdir().unwrap();
    let a2a_dir = root.path().join("a2a");
    let host_dir = root.path().join("host");
    let alice = Principal::new("alice").unwrap();

    // --- C2: Pre-publish crash (Prepared on host disk, absent from A2A index) ---
    fs::create_dir_all(&host_dir).unwrap();
    write_journal(
        &host_dir,
        "pre-crash-id",
        &JournalRecord {
            principal: "alice".into(),
            message_id: "msg-pre-crash".into(),
            context_id: "ctx-pre".into(),
            outcome: JournalOutcome::Prepared,
        },
    )
    .unwrap();

    // --- C4 (post-publish Working) and C5 (post-completion before finished_ms)
    //     both created in one session before simulating process crash ---
    let (task_working_id, task_done_id);
    {
        let host = Arc::new(TwoPhaseTestHost::open(host_dir.clone(), a2a_dir.clone(), 4).unwrap());
        let service = A2aService::open(
            ServeConfig::hosted(identity(), a2a_dir.clone(), Arc::clone(&host) as _)
                .with_principal(alice.clone(), BearerToken::new("a").unwrap()),
        )
        .unwrap();
        let SendMessageResponse::Task(working_task) = service
            .send_message(&alice, msg_req("msg-working-crash", "hold", None, true))
            .await
            .unwrap()
        else {
            panic!("task")
        };
        task_working_id = working_task.id;
        let SendMessageResponse::Task(done_task) = service
            .send_message(&alice, msg_req("msg-done-crash", "finish", None, false))
            .await
            .unwrap()
        else {
            panic!("task")
        };
        task_done_id = done_task.id;
        assert_eq!(host.trace().published.len(), 2);
        assert_eq!(host.trace().launches.len(), 2);
        // Simulate abrupt stop while `task_working_id` is still Working.
        service.shutdown().await;
    }
    // Strip `finished_ms` from `task_done_id`'s index record to simulate crash
    // between host completion save and Basis `record_settled`.
    let done_index_path = a2a_dir.join("tasks").join(format!("{task_done_id}.json"));
    let mut stored: Value = serde_json::from_slice(&fs::read(&done_index_path).unwrap()).unwrap();
    stored.as_object_mut().unwrap().remove("finished_ms");
    fs::write(&done_index_path, serde_json::to_vec(&stored).unwrap()).unwrap();

    // --- Restart ---
    let reopened_host =
        Arc::new(TwoPhaseTestHost::open(host_dir.clone(), a2a_dir.clone(), 4).unwrap());
    let reopened = A2aService::open(
        ServeConfig::hosted(identity(), a2a_dir.clone(), Arc::clone(&reopened_host) as _)
            .with_principal(alice.clone(), BearerToken::new("a").unwrap()),
    )
    .unwrap();

    // Wait for `resume_unsettled` to finish recording `finished_ms` for both tasks.
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let w: Value = serde_json::from_slice(
                &fs::read(
                    a2a_dir
                        .join("tasks")
                        .join(format!("{task_working_id}.json")),
                )
                .unwrap(),
            )
            .unwrap();
            let d: Value = serde_json::from_slice(&fs::read(&done_index_path).unwrap()).unwrap();
            if w.get("finished_ms").is_some() && d.get("finished_ms").is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("resume_unsettled must record finished_ms");

    // Restart recovery MUST NOT call start, published, or aborted, and must launch zero workers.
    let trace = reopened_host.trace();
    assert!(trace.starts.is_empty());
    assert!(trace.published.is_empty());
    assert!(trace.aborted.is_empty());
    assert!(trace.launches.is_empty());
    assert!(trace.settled.len() >= 2);

    // Working-crash task is reconciled to FAILED; Done-crash task stays COMPLETED.
    let failed = reopened
        .get_task(
            &alice,
            GetTaskRequest {
                id: task_working_id,
                history_length: None,
                tenant: None,
            },
        )
        .await
        .unwrap();
    assert_eq!(failed.status.state, TaskState::Failed);

    let done = reopened
        .get_task(
            &alice,
            GetTaskRequest {
                id: task_done_id,
                history_length: None,
                tenant: None,
            },
        )
        .await
        .unwrap();
    assert_eq!(done.status.state, TaskState::Completed);

    // Pre-publish crash record is NOT in ListTasks, yet replaying its messageId is refused!
    assert_eq!(
        reopened
            .list_tasks(&alice, list_all())
            .await
            .unwrap()
            .total_size,
        2
    );
    for replay in ["msg-pre-crash", "msg-working-crash", "msg-done-crash"] {
        assert_eq!(
            reopened
                .send_message(&alice, msg_req(replay, "replay", None, false))
                .await
                .unwrap_err()
                .code,
            error_code::INVALID_PARAMS
        );
    }
    // Fresh messageId succeeds after recovery.
    let SendMessageResponse::Task(fresh) = reopened
        .send_message(&alice, msg_req("msg-fresh", "ok", None, false))
        .await
        .unwrap()
    else {
        panic!("task")
    };
    assert_eq!(fresh.status.state, TaskState::Completed);
    reopened.shutdown().await;
}

/// Deterministic >3s delay in `published()` proves there is no wall-clock
/// watchdog race that could falsely kill a legitimately published task.
#[tokio::test(start_paused = true)]
async fn delayed_publication_notification_never_false_fails() {
    let root = tempfile::tempdir().unwrap();
    let a2a_dir = root.path().join("a2a");
    let host = Arc::new(
        TwoPhaseTestHost::open(root.path().join("host"), a2a_dir.clone(), 2)
            .unwrap()
            .with_published_delay(Duration::from_secs(5)),
    );
    let alice = Principal::new("alice").unwrap();
    let service = A2aService::open(
        ServeConfig::hosted(identity(), a2a_dir, Arc::clone(&host) as _)
            .with_principal(alice.clone(), BearerToken::new("a").unwrap()),
    )
    .unwrap();

    let SendMessageResponse::Task(task) = service
        .send_message(&alice, msg_req("slow-pub", "hello", None, false))
        .await
        .unwrap()
    else {
        panic!("task")
    };
    assert_eq!(task.status.state, TaskState::Completed);
    let trace = host.trace();
    assert_eq!(trace.published.len(), 1);
    assert_eq!(trace.launches.len(), 1);
    assert!(trace.aborted.is_empty());
    service.shutdown().await;
}

/// Opening `SendStreamingMessage` plus multiple `SubscribeToTask` streams
/// awaits `settled()` multiple times, yet `published()` and execution launch
/// happen strictly once.
#[tokio::test]
async fn repeated_subscriptions_never_retrigger_published_or_duplicate_launch() {
    let root = tempfile::tempdir().unwrap();
    let a2a_dir = root.path().join("a2a");
    let host = Arc::new(
        TwoPhaseTestHost::open(root.path().join("host"), a2a_dir.clone(), 2)
            .unwrap()
            .holding(),
    );
    let alice = Principal::new("alice").unwrap();
    let service = A2aService::open(
        ServeConfig::hosted(identity(), a2a_dir, Arc::clone(&host) as _)
            .with_principal(alice.clone(), BearerToken::new("a").unwrap()),
    )
    .unwrap();

    let mut s1 = service
        .send_streaming_message(&alice, msg_req("stream-1", "hold", None, false))
        .await
        .unwrap();
    let Some(StreamResponse::Task(snapshot)) = s1.next().await else {
        panic!("expected initial task snapshot");
    };
    let task_id = snapshot.id.clone();

    let s2 = service
        .subscribe_to_task(
            &alice,
            SubscribeToTaskRequest {
                id: task_id.clone(),
                tenant: None,
            },
        )
        .await
        .unwrap();
    let s3 = service
        .subscribe_to_task(
            &alice,
            SubscribeToTaskRequest {
                id: task_id.clone(),
                tenant: None,
            },
        )
        .await
        .unwrap();

    // Wait until driver + 3 streams have all awaited `settled`.
    tokio::time::timeout(Duration::from_secs(3), async {
        while host.trace().settled.len() < 4 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("driver + 3 streams should all await settled");

    host.release_workers();
    let collect = |mut stream: BoxStream<'static, StreamResponse>| async move {
        let mut last = None;
        while let Some(ev) = stream.next().await {
            last = Some(ev);
        }
        last
    };
    let (e1, e2, e3) = tokio::join!(collect(s1), collect(s2), collect(s3));
    for end in [e1, e2, e3] {
        assert!(matches!(
            end,
            Some(StreamResponse::StatusUpdate(u)) if u.status.state == TaskState::Completed
        ));
    }

    let trace = host.trace();
    assert_eq!(trace.published, std::slice::from_ref(&task_id));
    assert_eq!(trace.launches, [task_id]);
    assert!(trace.aborted.is_empty());
    assert!(trace.settled.len() >= 4);
    service.shutdown().await;
}

/// Canceling a published task invokes `cancel`, settles as `CANCELED`, and
/// never invokes `aborted`.
#[tokio::test]
async fn cancel_after_publication_does_not_invoke_aborted() {
    let root = tempfile::tempdir().unwrap();
    let a2a_dir = root.path().join("a2a");
    let host = Arc::new(
        TwoPhaseTestHost::open(root.path().join("host"), a2a_dir.clone(), 2)
            .unwrap()
            .holding(),
    );
    let alice = Principal::new("alice").unwrap();
    let service = A2aService::open(
        ServeConfig::hosted(identity(), a2a_dir, Arc::clone(&host) as _)
            .with_principal(alice.clone(), BearerToken::new("a").unwrap()),
    )
    .unwrap();

    let SendMessageResponse::Task(task) = service
        .send_message(&alice, msg_req("cancel-pub", "hold", None, true))
        .await
        .unwrap()
    else {
        panic!("task")
    };
    let canceled = service
        .cancel_task(
            &alice,
            basis_a2a::a2a::CancelTaskRequest {
                id: task.id.clone(),
                metadata: None,
                tenant: None,
            },
        )
        .await
        .unwrap();
    assert_eq!(canceled.status.state, TaskState::Canceled);

    let trace = host.trace();
    assert_eq!(trace.published.len(), 1);
    assert_eq!(trace.cancels.len(), 1);
    assert!(trace.aborted.is_empty());
    service.shutdown().await;
}

/// Legacy `TaskHost` implementing only the original 5 methods (without
/// `published` or `aborted`) compiles and behaves identically to 0.30.0.
#[tokio::test]
async fn legacy_five_method_host_is_source_and_behavior_compatible() {
    struct LegacyHost {
        seen_message_id: Mutex<Option<String>>,
        count: AtomicUsize,
    }

    impl TaskHost for LegacyHost {
        fn start(&self, start: HostedStart) -> BoxFuture<'_, Result<String, HostError>> {
            *self.seen_message_id.lock().unwrap() = Some(start.message_id);
            let n = self.count.fetch_add(1, Ordering::SeqCst);
            std::future::ready(Ok(format!("legacy-{n}"))).boxed()
        }

        fn standing(&self, _id: &str) -> BoxFuture<'_, Result<HostedStanding, HostError>> {
            std::future::ready(Ok(HostedStanding::Completed {
                parts: vec![Part::text("legacy-ok")],
            }))
            .boxed()
        }

        fn cancel(&self, _id: &str) -> BoxFuture<'_, Result<(), HostError>> {
            std::future::ready(Ok(())).boxed()
        }

        fn settled(&self, _id: &str) -> BoxFuture<'_, Result<(), HostError>> {
            std::future::ready(Ok(())).boxed()
        }

        fn progress(&self, _id: &str) -> BoxStream<'static, HostedProgress> {
            stream::empty().boxed()
        }
    }

    let root = tempfile::tempdir().unwrap();
    let host = Arc::new(LegacyHost {
        seen_message_id: Mutex::new(None),
        count: AtomicUsize::new(0),
    });
    let service = A2aService::open(ServeConfig::hosted(
        identity(),
        root.path().join("a2a"),
        Arc::clone(&host) as _,
    ))
    .unwrap();
    let caller = Principal::anonymous();
    let SendMessageResponse::Task(task) = service
        .send_message(&caller, msg_req("legacy-m1", "hi", None, false))
        .await
        .unwrap()
    else {
        panic!("task")
    };
    assert_eq!(task.status.state, TaskState::Completed);
    assert_eq!(
        host.seen_message_id.lock().unwrap().as_deref(),
        Some("legacy-m1")
    );
    service.shutdown().await;
}

/// Observational loopback performance comparison (synthetic data only):
/// compares direct `HostedStart::message_id` routing against an outer HTTP
/// body-capture middleware that buffers and double-parses JSON, and measures
/// deterministic `aborted()` capacity recovery latency versus a 3s watchdog.
#[tokio::test]
async fn observational_loopback_overhead_and_abort_recovery_comparison() {
    use axum::{
        body::{Body, to_bytes},
        extract::Request,
        http::StatusCode,
        middleware::{self, Next},
        response::Response,
    };
    use std::time::Instant;

    async fn simulated_capture(request: Request, next: Next) -> Result<Response, StatusCode> {
        let (head, body) = request.into_parts();
        let bytes = to_bytes(body, 128 * 1024)
            .await
            .map_err(|_| StatusCode::PAYLOAD_TOO_LARGE)?;
        if let Ok(json) = serde_json::from_slice::<Value>(&bytes) {
            let _ = json
                .pointer("/params/message/messageId")
                .and_then(Value::as_str);
        }
        Ok(next.run(Request::from_parts(head, Body::from(bytes))).await)
    }

    async fn measure_path(
        with_capture: bool,
        n: usize,
        payload_bytes: usize,
    ) -> (u128, u128, u128) {
        // Lightweight in-memory host so APFS fsync variance in the host journal
        // does not obscure the HTTP middleware / double-JSON-parse delta.
        struct FastHost;
        impl TaskHost for FastHost {
            fn start(&self, start: HostedStart) -> BoxFuture<'_, Result<String, HostError>> {
                std::future::ready(Ok(start.task_id)).boxed()
            }
            fn standing(&self, _id: &str) -> BoxFuture<'_, Result<HostedStanding, HostError>> {
                std::future::ready(Ok(HostedStanding::Completed {
                    parts: vec![Part::text("ok")],
                }))
                .boxed()
            }
            fn cancel(&self, _id: &str) -> BoxFuture<'_, Result<(), HostError>> {
                std::future::ready(Ok(())).boxed()
            }
            fn settled(&self, _id: &str) -> BoxFuture<'_, Result<(), HostError>> {
                std::future::ready(Ok(())).boxed()
            }
            fn progress(&self, _id: &str) -> BoxStream<'static, HostedProgress> {
                stream::empty().boxed()
            }
        }

        let root = tempfile::tempdir().unwrap();
        let a2a_dir = root.path().join("a2a");
        let service = A2aService::open(
            ServeConfig::hosted(identity(), a2a_dir, Arc::new(FastHost))
                .with_token(BearerToken::new("tok").unwrap()),
        )
        .unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let endpoint = format!("http://{addr}/");
        let mut router = basis_a2a::router(service.clone(), &endpoint);
        if with_capture {
            router = router.layer(middleware::from_fn(simulated_capture));
        }
        tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });
        let http = reqwest::Client::new();
        let payload_pad = "x".repeat(payload_bytes);
        let _ = http
            .post(&endpoint)
            .header("A2A-Version", "1.0")
            .bearer_auth("tok")
            .json(&json!({
                "jsonrpc": "2.0",
                "id": 0,
                "method": "SendMessage",
                "params": msg_json("warm", "ok", None),
            }))
            .send()
            .await
            .unwrap();

        let mut samples = Vec::with_capacity(n);
        for i in 0..n {
            let body = json!({
                "jsonrpc": "2.0",
                "id": i + 1,
                "method": "SendMessage",
                "params": msg_json(&format!("bench-{i}"), &payload_pad, None),
            });
            let t0 = Instant::now();
            let resp: Value = http
                .post(&endpoint)
                .header("A2A-Version", "1.0")
                .bearer_auth("tok")
                .json(&body)
                .send()
                .await
                .unwrap()
                .json()
                .await
                .unwrap();
            let elapsed = t0.elapsed().as_micros();
            assert_eq!(
                resp["result"]["task"]["status"]["state"],
                "TASK_STATE_COMPLETED"
            );
            samples.push(elapsed);
        }
        service.shutdown().await;
        samples.sort_unstable();
        let sum: u128 = samples.iter().sum();
        let p50 = samples[n / 2];
        let p95 = samples[(n * 95) / 100];
        (p50, p95, sum / (n as u128))
    }

    let n = std::env::var("BASIS_PERF_N")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .filter(|n| *n > 0)
        .unwrap_or(10);
    let payload_bytes = 64 * 1024;
    let (direct_p50, direct_p95, direct_mean) = measure_path(false, n, payload_bytes).await;
    let (capture_p50, capture_p95, capture_mean) = measure_path(true, n, payload_bytes).await;

    let root = tempfile::tempdir().unwrap();
    let a2a_dir = root.path().join("a2a");
    let host =
        Arc::new(TwoPhaseTestHost::open(root.path().join("host"), a2a_dir.clone(), 1).unwrap());
    let alice = Principal::new("alice").unwrap();
    let service = A2aService::open(
        ServeConfig::hosted(identity(), a2a_dir, Arc::clone(&host) as _).with_live_task_quota(1),
    )
    .unwrap();
    let t0 = Instant::now();
    let err = service
        .send_message(
            &alice,
            msg_req("bench-fail", "inject-index-failure", None, false),
        )
        .await
        .unwrap_err();
    assert_eq!(err.code, error_code::INTERNAL_ERROR);
    let SendMessageResponse::Task(ok) = service
        .send_message(&alice, msg_req("bench-recover", "ok", None, false))
        .await
        .unwrap()
    else {
        panic!("task")
    };
    assert_eq!(ok.status.state, TaskState::Completed);
    let abort_recovery_us = t0.elapsed().as_micros();
    service.shutdown().await;

    eprintln!(
        "PERF_COMPARISON n={n} payload=64KiB: direct_us(p50={direct_p50}, p95={direct_p95}, mean={direct_mean}) \
         vs capture_middleware_us(p50={capture_p50}, p95={capture_p95}, mean={capture_mean}); \
         aborted_capacity_recovery_us={abort_recovery_us} (vs 3_000_000us watchdog)"
    );
}

/// Concurrent `SubscribeToTask` arriving while `TaskHost::published` is still
/// running must wait for `published` before calling `progress` or `settled`.
#[tokio::test]
async fn subscribe_to_task_waits_for_published_before_progress_and_settled() {
    let root = tempfile::tempdir().unwrap();
    let a2a_dir = root.path().join("a2a");
    let pub_barrier = Barrier::new();
    let host = Arc::new(
        TwoPhaseTestHost::open(root.path().join("host"), a2a_dir.clone(), 2)
            .unwrap()
            .holding()
            .with_published_barrier(Arc::clone(&pub_barrier)),
    );
    let alice = Principal::new("alice").unwrap();
    let service = A2aService::open(
        ServeConfig::hosted(identity(), a2a_dir, Arc::clone(&host) as _)
            .with_principal(alice.clone(), BearerToken::new("a").unwrap()),
    )
    .unwrap();

    let send_svc = service.clone();
    let send_alice = alice.clone();
    let send_task = tokio::spawn(async move {
        send_svc
            .send_message(&send_alice, msg_req("sub-race", "hold", None, true))
            .await
            .unwrap()
    });
    pub_barrier.entered.notified().await;

    // Task is already visible in the index via `ListTasks`.
    let listed = service.list_tasks(&alice, list_all()).await.unwrap();
    assert_eq!(listed.total_size, 1);
    let task_id = listed.tasks[0].id.clone();

    // Start `SubscribeToTask` while `published()` is still blocked.
    let sub_svc = service.clone();
    let sub_alice = alice.clone();
    let sub_id = task_id.clone();
    let mut sub_fut = Box::pin(async move {
        sub_svc
            .subscribe_to_task(
                &sub_alice,
                SubscribeToTaskRequest {
                    id: sub_id,
                    tenant: None,
                },
            )
            .await
            .unwrap()
    });
    assert!(futures::poll!(&mut sub_fut).is_pending());
    assert!(
        host.trace().progress.is_empty() && host.trace().settled.is_empty(),
        "progress and settled must not run before published completes: {:?}",
        host.trace().events
    );

    pub_barrier.release.notify_waiters();
    let _ = send_task.await.unwrap();
    let mut stream = sub_fut.await;
    let first = stream.next().await;
    assert!(matches!(first, Some(StreamResponse::Task(_))));

    host.release_workers();
    let mut last = None;
    while let Some(ev) = stream.next().await {
        last = Some(ev);
    }
    assert!(matches!(
        last,
        Some(StreamResponse::StatusUpdate(u)) if u.status.state == TaskState::Completed
    ));

    let events = host.trace().events;
    let pub_idx = events
        .iter()
        .position(|e| e == &format!("published:{task_id}"))
        .expect("published recorded");
    for (idx, ev) in events.iter().enumerate() {
        if ev == &format!("progress:{task_id}") || ev == &format!("settled:{task_id}") {
            assert!(
                idx > pub_idx,
                "event {ev} at {idx} preceded published at {pub_idx}: {events:?}"
            );
        }
    }
    service.shutdown().await;
}

/// Concurrent `CancelTask` arriving while `TaskHost::published` is still
/// running must wait for `published` and `drive`, so `cancel` never precedes
/// `published` and `CANCEL_GRACE` observes the settled canceled state.
#[tokio::test]
async fn cancel_task_waits_for_published_and_honors_cancel_grace() {
    let root = tempfile::tempdir().unwrap();
    let a2a_dir = root.path().join("a2a");
    let pub_barrier = Barrier::new();
    let host = Arc::new(
        TwoPhaseTestHost::open(root.path().join("host"), a2a_dir.clone(), 2)
            .unwrap()
            .holding()
            .with_published_barrier(Arc::clone(&pub_barrier)),
    );
    let alice = Principal::new("alice").unwrap();
    let service = A2aService::open(
        ServeConfig::hosted(identity(), a2a_dir, Arc::clone(&host) as _)
            .with_principal(alice.clone(), BearerToken::new("a").unwrap()),
    )
    .unwrap();

    let send_svc = service.clone();
    let send_alice = alice.clone();
    let send_task = tokio::spawn(async move {
        send_svc
            .send_message(&send_alice, msg_req("cancel-race", "hold", None, true))
            .await
            .unwrap()
    });
    pub_barrier.entered.notified().await;

    let listed = service.list_tasks(&alice, list_all()).await.unwrap();
    let task_id = listed.tasks[0].id.clone();

    let cancel_svc = service.clone();
    let cancel_alice = alice.clone();
    let cancel_id = task_id.clone();
    let mut cancel_fut = Box::pin(async move {
        cancel_svc
            .cancel_task(
                &cancel_alice,
                basis_a2a::a2a::CancelTaskRequest {
                    id: cancel_id,
                    metadata: None,
                    tenant: None,
                },
            )
            .await
            .unwrap()
    });
    assert!(futures::poll!(&mut cancel_fut).is_pending());
    assert!(
        host.trace().cancels.is_empty(),
        "cancel must not precede published"
    );

    pub_barrier.release.notify_waiters();
    let _ = send_task.await.unwrap();
    let canceled = cancel_fut.await;
    assert_eq!(canceled.status.state, TaskState::Canceled);

    let events = host.trace().events;
    let pub_idx = events
        .iter()
        .position(|e| e == &format!("published:{task_id}"))
        .expect("published");
    let cancel_idx = events
        .iter()
        .position(|e| e == &format!("cancel:{task_id}"))
        .expect("cancel");
    assert!(
        cancel_idx > pub_idx,
        "cancel preceded published: {events:?}"
    );
    service.shutdown().await;
}

/// `A2aService::shutdown()` racing with an in-flight `published()` waits for
/// finalization to finish and never registers or spawns a post-shutdown driver.
#[tokio::test]
async fn shutdown_drains_finalization_and_spawns_no_post_shutdown_driver() {
    let root = tempfile::tempdir().unwrap();
    let a2a_dir = root.path().join("a2a");
    let pub_barrier = Barrier::new();
    let host = Arc::new(
        TwoPhaseTestHost::open(root.path().join("host"), a2a_dir.clone(), 2)
            .unwrap()
            .holding()
            .with_published_barrier(Arc::clone(&pub_barrier)),
    );
    let alice = Principal::new("alice").unwrap();
    let service = A2aService::open(
        ServeConfig::hosted(identity(), a2a_dir, Arc::clone(&host) as _)
            .with_principal(alice.clone(), BearerToken::new("a").unwrap()),
    )
    .unwrap();

    let send_svc = service.clone();
    let send_alice = alice.clone();
    let send_task = tokio::spawn(async move {
        send_svc
            .send_message(&send_alice, msg_req("shut-race", "hold", None, true))
            .await
            .unwrap()
    });
    pub_barrier.entered.notified().await;

    let shut_svc = service.clone();
    let mut shut_fut = Box::pin(async move {
        shut_svc.shutdown().await;
    });
    // `shutdown` must wait for the in-flight `published()` callback.
    assert!(futures::poll!(&mut shut_fut).is_pending());

    pub_barrier.release.notify_waiters();
    shut_fut.await;
    let _ = send_task.await.unwrap();

    // `published()` finished before `shutdown()` returned, and `drive()` did
    // not start a new driver (`settled` was never awaited after shutdown began).
    let trace = host.trace();
    assert_eq!(trace.published.len(), 1);
    assert!(
        trace.settled.is_empty(),
        "no post-shutdown driver may call settled: {trace:?}"
    );
}

/// Under `live_task_quota == 1`, the principal's admission reservation remains
/// held across `TaskHost::aborted().await` on index persistence failure,
/// preventing a concurrent caller from hitting a spurious `HostError::Busy`.
#[tokio::test]
async fn admission_reservation_stays_held_until_aborted_completes() {
    let root = tempfile::tempdir().unwrap();
    let a2a_dir = root.path().join("a2a");
    let abort_barrier = Barrier::new();
    let host = Arc::new(
        TwoPhaseTestHost::open(root.path().join("host"), a2a_dir.clone(), 1)
            .unwrap()
            .with_aborted_barrier(Arc::clone(&abort_barrier)),
    );
    let alice = Principal::new("alice").unwrap();
    let service = A2aService::open(
        ServeConfig::hosted(identity(), a2a_dir, Arc::clone(&host) as _).with_live_task_quota(1),
    )
    .unwrap();

    let fail_svc = service.clone();
    let fail_alice = alice.clone();
    let fail_task = tokio::spawn(async move {
        fail_svc
            .send_message(
                &fail_alice,
                msg_req("abort-hold", "inject-index-failure", None, false),
            )
            .await
            .unwrap_err()
    });
    abort_barrier.entered.notified().await;

    // While `aborted()` is still in flight, Basis's own quota reservation is
    // still held (so the concurrent request is refused by Basis's quota without
    // even entering `host.start()` to race on host capacity).
    let quota_err = service
        .send_message(&alice, msg_req("during-abort", "ok", None, false))
        .await
        .unwrap_err();
    assert_eq!(quota_err.code, error_code::UNSUPPORTED_OPERATION);
    assert_eq!(host.trace().starts.len(), 1);

    abort_barrier.release.notify_waiters();
    assert_eq!(fail_task.await.unwrap().code, error_code::INTERNAL_ERROR);

    // Once `aborted()` completed, both Basis's reservation and host capacity are free.
    let SendMessageResponse::Task(ok) = service
        .send_message(&alice, msg_req("after-abort-done", "ok", None, false))
        .await
        .unwrap()
    else {
        panic!("task")
    };
    assert_eq!(ok.status.state, TaskState::Completed);
    service.shutdown().await;
}

/// Dropping the caller request while `TaskHost::aborted().await` is in flight
/// on index persistence failure must not cancel `aborted()` mid-execution.
#[tokio::test]
async fn caller_disconnect_during_aborted_still_completes_abort_callback() {
    let root = tempfile::tempdir().unwrap();
    let a2a_dir = root.path().join("a2a");
    let abort_barrier = Barrier::new();
    let host = Arc::new(
        TwoPhaseTestHost::open(root.path().join("host"), a2a_dir.clone(), 1)
            .unwrap()
            .with_aborted_barrier(Arc::clone(&abort_barrier)),
    );
    let alice = Principal::new("alice").unwrap();
    let service = A2aService::open(
        ServeConfig::hosted(identity(), a2a_dir, Arc::clone(&host) as _).with_live_task_quota(1),
    )
    .unwrap();

    let mut fut = Box::pin(service.send_message(
        &alice,
        msg_req("abort-disconnect", "inject-index-failure", None, false),
    ));
    tokio::select! {
        _ = &mut fut => panic!("should pause inside aborted()"),
        () = abort_barrier.entered.notified() => {}
    }
    // Caller disconnects while `aborted()` is awaiting.
    drop(fut);
    abort_barrier.release.notify_waiters();

    // `shutdown()` drains the detached `aborted()` task cleanly.
    service.shutdown().await;
    assert_eq!(host.trace().aborted.len(), 1);
    assert_eq!(host.active_count(), 0);
}

/// If storing a push config fails after durable `slot.publish`, `published()`
/// and `drive()` still run because the task is already indexed, while the
/// caller receives the push-config error.
#[tokio::test]
async fn push_config_failure_after_publish_still_publishes_and_drives() {
    let root = tempfile::tempdir().unwrap();
    let a2a_dir = root.path().join("a2a");
    let host = Arc::new(
        TwoPhaseTestHost::open(root.path().join("host"), a2a_dir.clone(), 2)
            .unwrap()
            .failing_first_standing(),
    );
    let alice = Principal::new("alice").unwrap();
    let service = A2aService::open(
        ServeConfig::hosted(identity(), a2a_dir, Arc::clone(&host) as _)
            .with_principal(alice.clone(), BearerToken::new("a").unwrap())
            .with_push_notifications()
            .with_private_webhooks(),
    )
    .unwrap();

    let hook = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let hook_addr = hook.local_addr().unwrap();
    let mut req = msg_req("push-fail", "work", None, false);
    req.configuration
        .as_mut()
        .unwrap()
        .task_push_notification_config = Some(TaskPushNotificationConfig {
        url: format!("http://{hook_addr}/hook"),
        id: None,
        task_id: String::new(),
        token: None,
        authentication: None,
        tenant: None,
    });

    // `store_push_config` fails on injected `standing()` error.
    let err = service.send_message(&alice, req).await.unwrap_err();
    assert_eq!(err.code, error_code::INTERNAL_ERROR);

    // Task was already indexed, so `published` and `drive` still completed it.
    let listed = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let listed = service.list_tasks(&alice, list_all()).await.unwrap();
            if listed.total_size == 1 && listed.tasks[0].status.state == TaskState::Completed {
                return listed;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("task must still complete");
    assert_eq!(listed.total_size, 1);
    assert_eq!(host.trace().published.len(), 1);
    assert_eq!(host.trace().launches.len(), 1);
    assert!(host.trace().aborted.is_empty());
    service.shutdown().await;
}

/// Empty or whitespace-only `messageId` is rejected before `TaskHost::start`
/// across JSON-RPC, HTTP+JSON, and direct `A2aService` paths.
#[tokio::test]
async fn empty_and_whitespace_message_id_rejected_before_start_on_all_three_paths() {
    let root = tempfile::tempdir().unwrap();
    let a2a_dir = root.path().join("a2a");
    let host =
        Arc::new(TwoPhaseTestHost::open(root.path().join("host"), a2a_dir.clone(), 4).unwrap());
    let alice = Principal::new("alice").unwrap();
    let service = A2aService::open(
        ServeConfig::hosted(identity(), a2a_dir, Arc::clone(&host) as _)
            .with_principal(alice.clone(), BearerToken::new("tok").unwrap()),
    )
    .unwrap();
    let server = A2aServer::bind("127.0.0.1:0".parse().unwrap(), service.clone())
        .await
        .unwrap();
    let rpc_url = server.endpoint().to_string();
    let rest_url = server.http_json_url();
    tokio::spawn(server.serve());
    let http = reqwest::Client::new();

    for bad in ["", "   \t\n"] {
        // Direct A2aService
        let err = service
            .send_message(&alice, msg_req(bad, "hi", None, false))
            .await
            .unwrap_err();
        assert_eq!(err.code, error_code::INVALID_PARAMS);

        // JSON-RPC
        let rpc: Value = http
            .post(&rpc_url)
            .header("A2A-Version", "1.0")
            .bearer_auth("tok")
            .json(&json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "SendMessage",
                "params": msg_json(bad, "hi", None),
            }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(rpc["error"]["code"], error_code::INVALID_PARAMS);

        // HTTP+JSON
        let rest = http
            .post(format!("{rest_url}/message:send"))
            .header("A2A-Version", "1.0")
            .bearer_auth("tok")
            .json(&msg_json(bad, "hi", None))
            .send()
            .await
            .unwrap();
        assert_eq!(rest.status(), reqwest::StatusCode::BAD_REQUEST);
    }

    assert!(host.trace().starts.is_empty());
    assert!(host.trace().published.is_empty());
    assert!(host.trace().aborted.is_empty());
    service.shutdown().await;
}

/// Pre-publish cancellation on `SendStreamingMessage` fires `aborted()` and
/// releases both host capacity and the `StreamSlot` under `stream_cap == 1`.
#[tokio::test]
async fn pre_publish_cancellation_on_stream_aborts_and_releases_stream_slot() {
    let root = tempfile::tempdir().unwrap();
    let a2a_dir = root.path().join("a2a");
    let barrier = Barrier::new();
    let host = Arc::new(
        TwoPhaseTestHost::open(root.path().join("host"), a2a_dir.clone(), 1)
            .unwrap()
            .with_workflows_barrier(Arc::clone(&barrier)),
    );
    let workflows = Workflows::declaring("https://example.invalid/ext/workflows")
        .with_workflow(Workflow::new("run", "Run", "Run work."));
    let alice = Principal::new("alice")
        .unwrap()
        .with_workflows(["run".to_string()]);
    let service = A2aService::open(
        ServeConfig::hosted(identity(), a2a_dir, Arc::clone(&host) as _)
            .with_live_task_quota(1)
            .with_stream_cap(1)
            .with_workflows(workflows),
    )
    .unwrap();

    let mut fut = Box::pin(
        service.send_streaming_message(&alice, msg_req("stream-cancel-pre", "work", None, false)),
    );
    tokio::select! {
        _ = &mut fut => panic!("should pause inside workflows()"),
        () = barrier.entered.notified() => {}
    }
    drop(fut);

    tokio::time::timeout(Duration::from_secs(2), async {
        while host.trace().aborted.is_empty() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("aborted must fire on canceled streaming send");

    // Both stream slot (cap=1) and host capacity (max_active=1) are released.
    let mut stream = service
        .send_streaming_message(&alice, msg_req("stream-after", "ok", None, false))
        .await
        .unwrap();
    let mut last = None;
    while let Some(ev) = stream.next().await {
        last = Some(ev);
    }
    let completed = match &last {
        Some(StreamResponse::StatusUpdate(u)) => u.status.state == TaskState::Completed,
        Some(StreamResponse::Task(t)) => t.status.state == TaskState::Completed,
        _ => false,
    };
    assert!(completed, "second stream should succeed cleanly: {last:?}");
    service.shutdown().await;
}

/// Deterministic write-phase failure (moving `state/tasks` away so temp-file
/// creation fails before `rename`): returns `INTERNAL_ERROR`, invokes
/// `TaskHost::aborted` immediately, releases single-slot capacity with zero
/// `Busy`, rejects replaying the failed `messageId`, and accepts a fresh
/// `messageId` as soon as the directory is restored.
#[tokio::test]
async fn index_write_failure_when_tasks_dir_moved_aborts_and_recovers() {
    let root = tempfile::tempdir().unwrap();
    let a2a_dir = root.path().join("a2a");
    let host =
        Arc::new(TwoPhaseTestHost::open(root.path().join("host"), a2a_dir.clone(), 1).unwrap());
    let alice = Principal::new("alice").unwrap();
    let service = A2aService::open(
        ServeConfig::hosted(identity(), a2a_dir.clone(), Arc::clone(&host) as _)
            .with_principal(alice.clone(), BearerToken::new("tok").unwrap())
            .with_live_task_quota(1),
    )
    .unwrap();

    let tasks_dir = a2a_dir.join("tasks");
    let unavailable = a2a_dir.join("unavailable");
    fs::rename(&tasks_dir, &unavailable).unwrap();

    let err = service
        .send_message(
            &alice,
            msg_req("write-fail-msg", "never-launch", None, false),
        )
        .await
        .unwrap_err();
    assert_eq!(err.code, error_code::INTERNAL_ERROR);

    // Restore directory immediately and verify aborted ran synchronously,
    // capacity is already free, failed task never launched, replay is refused,
    // and a fresh messageId succeeds with zero Busy.
    fs::rename(&unavailable, &tasks_dir).unwrap();

    let trace = host.trace();
    assert_eq!(trace.starts.len(), 1);
    assert_eq!(trace.aborted.len(), 1);
    assert!(trace.published.is_empty());
    assert!(trace.launches.is_empty());
    assert_eq!(host.active_count(), 0);
    assert_eq!(
        service
            .list_tasks(&alice, list_all())
            .await
            .unwrap()
            .total_size,
        0
    );

    let replay_err = service
        .send_message(
            &alice,
            msg_req("write-fail-msg", "never-launch", None, false),
        )
        .await
        .unwrap_err();
    assert_eq!(replay_err.code, error_code::INVALID_PARAMS);

    let SendMessageResponse::Task(ok) = service
        .send_message(&alice, msg_req("fresh-after-write-fail", "ok", None, false))
        .await
        .unwrap()
    else {
        panic!("expected task")
    };
    assert_eq!(ok.status.state, TaskState::Completed);
    assert_eq!(host.trace().launches.len(), 1);
    service.shutdown().await;
}

/// Deterministic post-rename directory-sync failure (`chmod 0o300` on `tasks/`
/// allows temp create, write, file `sync_all`, and atomic `rename`, while
/// `File::open(&tasks_dir)` fails with `EACCES`): publication must NOT roll
/// back to `aborted` (because `<id>.json` is already visible on disk), must
/// not deadlock, must invoke `published` once, and must recover consistently
/// across restart without duplicate execution.
#[cfg(unix)]
#[tokio::test]
async fn index_dir_sync_failure_after_rename_preserves_publication_and_restart_consistency() {
    use std::os::unix::fs::PermissionsExt;

    let root = tempfile::tempdir().unwrap();
    let a2a_dir = root.path().join("a2a");
    let host_dir = root.path().join("host");
    let alice = Principal::new("alice").unwrap();
    let tasks_dir = a2a_dir.join("tasks");

    let task_id = {
        let host = Arc::new(TwoPhaseTestHost::open(host_dir.clone(), a2a_dir.clone(), 2).unwrap());
        let service = A2aService::open(
            ServeConfig::hosted(identity(), a2a_dir.clone(), Arc::clone(&host) as _)
                .with_principal(alice.clone(), BearerToken::new("tok").unwrap()),
        )
        .unwrap();

        // Write+execute without read: create/write/rename succeed, `File::open(dir)` fails.
        fs::set_permissions(&tasks_dir, fs::Permissions::from_mode(0o300)).unwrap();
        if fs::File::open(&tasks_dir).is_ok() {
            // Running as a privileged UID (e.g. root) bypasses DAC read bits;
            // restore permissions and skip rather than passing vacuously.
            fs::set_permissions(&tasks_dir, fs::Permissions::from_mode(0o700)).unwrap();
            service.shutdown().await;
            return;
        }
        let res = service
            .send_message(&alice, msg_req("dir-sync-fail-msg", "work", None, false))
            .await;
        // Restore 0o700 immediately before any assertions so cleanup always succeeds.
        fs::set_permissions(&tasks_dir, fs::Permissions::from_mode(0o700)).unwrap();

        let SendMessageResponse::Task(task) = res.unwrap() else {
            panic!("expected task")
        };
        assert_eq!(task.status.state, TaskState::Completed);
        assert!(tasks_dir.join(format!("{}.json", task.id)).exists());

        let trace = host.trace();
        assert_eq!(trace.published.len(), 1);
        assert_eq!(trace.launches.len(), 1);
        assert!(trace.aborted.is_empty());
        service.shutdown().await;
        task.id
    };

    // Restart: index loads `<task_id>.json`, no duplicate execution, replay rejected.
    let host2 = Arc::new(TwoPhaseTestHost::open(host_dir, a2a_dir.clone(), 2).unwrap());
    let service2 = A2aService::open(
        ServeConfig::hosted(identity(), a2a_dir, Arc::clone(&host2) as _)
            .with_principal(alice.clone(), BearerToken::new("tok").unwrap()),
    )
    .unwrap();
    let fetched = service2
        .get_task(
            &alice,
            GetTaskRequest {
                id: task_id.clone(),
                history_length: None,
                tenant: None,
            },
        )
        .await
        .unwrap();
    assert_eq!(fetched.status.state, TaskState::Completed);
    assert!(host2.trace().starts.is_empty());
    assert!(host2.trace().published.is_empty());
    assert!(host2.trace().launches.is_empty());

    let replay_err = service2
        .send_message(&alice, msg_req("dir-sync-fail-msg", "work", None, false))
        .await
        .unwrap_err();
    assert_eq!(replay_err.code, error_code::INVALID_PARAMS);
    service2.shutdown().await;
}

/// Concurrent publishers mixing deterministic rename failures and successes on
/// a multi-threaded runtime: coalesced directory sync unblocks cleanly when
/// peers fail pre-rename, failed tasks abort with zero launches, succeeding
/// tasks publish once and survive restart.
#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn concurrent_publishers_with_mixed_rename_failure_and_success_coalesce_cleanly() {
    let root = tempfile::tempdir().unwrap();
    let a2a_dir = root.path().join("a2a");
    let host_dir = root.path().join("host");
    let alice = Principal::new("alice").unwrap();

    let host = Arc::new(TwoPhaseTestHost::open(host_dir.clone(), a2a_dir.clone(), 8).unwrap());
    let service = A2aService::open(
        ServeConfig::hosted(identity(), a2a_dir.clone(), Arc::clone(&host) as _)
            .with_principal(alice.clone(), BearerToken::new("tok").unwrap())
            .with_live_task_quota(8),
    )
    .unwrap();

    let start_gate = Arc::new(tokio::sync::Barrier::new(6));
    let mut joins = Vec::new();
    for i in 0..6 {
        let svc = service.clone();
        let caller = alice.clone();
        let gate = Arc::clone(&start_gate);
        let prompt = if i == 1 || i == 4 {
            "inject-index-failure"
        } else {
            "ok"
        };
        joins.push(tokio::spawn(async move {
            gate.wait().await;
            (
                i,
                svc.send_message(&caller, msg_req(&format!("mix-{i}"), prompt, None, false))
                    .await,
            )
        }));
    }

    let mut succeeded = Vec::new();
    let mut failed = 0;
    for j in joins {
        let (i, res) = j.await.unwrap();
        if i == 1 || i == 4 {
            assert_eq!(res.unwrap_err().code, error_code::INTERNAL_ERROR);
            failed += 1;
        } else {
            let SendMessageResponse::Task(task) = res.unwrap() else {
                panic!("expected task")
            };
            assert_eq!(task.status.state, TaskState::Completed);
            succeeded.push(task.id);
        }
    }
    assert_eq!(failed, 2);
    assert_eq!(succeeded.len(), 4);

    let trace = host.trace();
    assert_eq!(trace.starts.len(), 6);
    assert_eq!(trace.aborted.len(), 2);
    assert_eq!(trace.published.len(), 4);
    assert_eq!(trace.launches.len(), 4);
    assert_eq!(host.active_count(), 0);
    assert_eq!(
        service
            .list_tasks(&alice, list_all())
            .await
            .unwrap()
            .total_size,
        4
    );
    service.shutdown().await;

    // Remove the two synthetic fault-injection directories (`tasks/<id>.json`)
    // before reopening the index.
    for aborted_id in &trace.aborted {
        let blocker = a2a_dir.join("tasks").join(format!("{aborted_id}.json"));
        assert!(blocker.is_dir(), "expected injected directory blocker");
        fs::remove_dir(&blocker).unwrap();
    }

    // Restart confirms exactly the 4 published tasks exist and none re-launch.
    let host2 = Arc::new(TwoPhaseTestHost::open(host_dir, a2a_dir.clone(), 8).unwrap());
    let service2 = A2aService::open(
        ServeConfig::hosted(identity(), a2a_dir, Arc::clone(&host2) as _)
            .with_principal(alice.clone(), BearerToken::new("tok").unwrap()),
    )
    .unwrap();
    assert_eq!(
        service2
            .list_tasks(&alice, list_all())
            .await
            .unwrap()
            .total_size,
        4
    );
    assert!(host2.trace().launches.is_empty());
    service2.shutdown().await;
}

/// Verifies `watch_status` deferral still stamps `Working` immediately on
/// explicit `GetTask` observation and stamps unobserved tasks after `POLL`.
#[tokio::test]
async fn watch_status_stamps_observed_and_long_running_tasks_after_deferral() {
    let root = tempfile::tempdir().unwrap();
    let a2a_dir = root.path().join("a2a");
    let host = Arc::new(
        TwoPhaseTestHost::open(root.path().join("host"), a2a_dir.clone(), 4)
            .unwrap()
            .holding(),
    );
    let alice = Principal::new("alice").unwrap();
    let service = A2aService::open(
        ServeConfig::hosted(identity(), a2a_dir, Arc::clone(&host) as _)
            .with_principal(alice.clone(), BearerToken::new("tok").unwrap()),
    )
    .unwrap();

    // Task 1: explicitly read immediately (< POLL) -> stamps Working now.
    let SendMessageResponse::Task(t1) = service
        .send_message(&alice, msg_req("obs-now", "hold", None, true))
        .await
        .unwrap()
    else {
        panic!("expected task")
    };
    assert_eq!(t1.status.state, TaskState::Working);
    let ts1 = t1.status.timestamp.expect("timestamp");
    tokio::time::sleep(Duration::from_millis(50)).await;
    let t1_again = service
        .get_task(
            &alice,
            GetTaskRequest {
                id: t1.id.clone(),
                history_length: None,
                tenant: None,
            },
        )
        .await
        .unwrap();
    assert_eq!(t1_again.status.timestamp, Some(ts1));

    // Task 2: transition standing *after* `send_message(..., return_immediately=true)`
    // returns, without any caller reading it for 350ms (> POLL = 100ms).
    // `watch_status` must stamp the new `InputRequired` status within POLL
    // rather than leaving it unstamped until the late `GetTask` read.
    let SendMessageResponse::Task(t2) = service
        .send_message(&alice, msg_req("obs-bg", "hold", None, true))
        .await
        .unwrap()
    else {
        panic!("expected task")
    };
    let t2_initial_ts = t2.status.timestamp.expect("initial timestamp");
    tokio::time::sleep(Duration::from_millis(30)).await;
    let asked_at = chrono::Utc::now();
    {
        let mut state = host.state.lock().unwrap();
        let job = state.jobs.get_mut(&t2.id).expect("job");
        job.record.outcome = JournalOutcome::Asking("confirm?".into());
        job.standing.send_replace(job.record.standing());
    }
    // Wait well past POLL (100ms) with zero caller reads.
    tokio::time::sleep(Duration::from_millis(350)).await;
    let t2_later = service
        .get_task(
            &alice,
            GetTaskRequest {
                id: t2.id.clone(),
                history_length: None,
                tenant: None,
            },
        )
        .await
        .unwrap();
    let after_sleep = chrono::Utc::now();
    assert_eq!(t2_later.status.state, TaskState::InputRequired);
    let t2_ts = t2_later.status.timestamp.expect("timestamp");
    assert!(
        t2_ts > t2_initial_ts,
        "watch_status must stamp new state after initial Working ({t2_initial_ts}): got {t2_ts}"
    );
    assert!(
        t2_ts.timestamp_millis() >= asked_at.timestamp_millis() - 5
            && t2_ts.timestamp_millis() <= after_sleep.timestamp_millis() - 150,
        "watch_status should have stamped near asked_at ({asked_at}), not late GetTask ({after_sleep}): got {t2_ts}"
    );

    host.release_workers();
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let cur = service
                .get_task(
                    &alice,
                    GetTaskRequest {
                        id: t2.id.clone(),
                        history_length: None,
                        tenant: None,
                    },
                )
                .await
                .unwrap();
            if cur.status.state == TaskState::Completed {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("held tasks complete after release");
    service.shutdown().await;
}
