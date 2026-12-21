//! Minimal two-phase `TaskHost` over `ServeConfig::hosted` (ADR-0060).
//!
//! Demonstrates how a host removes HTTP body capture and wall-clock publication
//! watchdogs by separating:
//! - `start`: idempotent preparation + durable `(principal, message_id)` fence
//!   (no irreversible work);
//! - `published`: single-shot transition from `Prepared` to `Working` and
//!   execution launch once `basis-a2a` has durably indexed the task;
//! - `aborted`: immediate rollback and capacity release if index publication
//!   fails or the request is canceled before publication;
//! - `settled`: pure read-only wait (safe across drivers, streams, and restarts);
//! - `open`: startup reconciliation marking crash-left `Prepared`/`Working`
//!   records failed without replaying unknown side effects.
//!
//! Run locally (loopback only, synthetic data, isolated temp directory):
//! ```sh
//! cargo run -p basis-a2a --example two_phase_hosted
//! ```

use std::{
    collections::{HashMap, HashSet},
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

use basis_a2a::{
    A2aServer, A2aService, AgentIdentity, BearerToken, HostError, HostedProgress, HostedStanding,
    HostedStart, Principal, ServeConfig, TaskHost,
    a2a::{Message, Part, Role, SendMessageRequest, SendMessageResponse},
};
use futures::{
    FutureExt, StreamExt,
    future::BoxFuture,
    stream::{self, BoxStream},
};
use serde::{Deserialize, Serialize};
use tokio::sync::watch;

#[derive(Debug, Clone, Serialize, Deserialize)]
enum Outcome {
    Prepared,
    Working,
    Completed(String),
    Failed(String),
    Canceled,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct JournalEntry {
    principal: String,
    message_id: String,
    context_id: String,
    outcome: Outcome,
}

impl JournalEntry {
    fn standing(&self) -> HostedStanding {
        match &self.outcome {
            Outcome::Prepared => HostedStanding::Submitted,
            Outcome::Working => HostedStanding::Working,
            Outcome::Completed(text) => HostedStanding::Completed {
                parts: vec![Part::text(text.clone())],
            },
            Outcome::Failed(error) => HostedStanding::Failed {
                error: error.clone(),
            },
            Outcome::Canceled => HostedStanding::Canceled,
        }
    }
}

struct PendingLaunch {
    prompt: String,
}

struct Job {
    entry: JournalEntry,
    launch: Option<PendingLaunch>,
    standing: watch::Sender<HostedStanding>,
    cancel: watch::Sender<bool>,
}

impl Job {
    fn new(entry: JournalEntry, launch: Option<PendingLaunch>) -> Self {
        let standing = watch::channel(entry.standing()).0;
        Self {
            entry,
            launch,
            standing,
            cancel: watch::channel(false).0,
        }
    }
}

struct State {
    jobs: HashMap<String, Job>,
    /// Duplicate fence scoped strictly by `(principal, message_id)` so
    /// distinct principals never collide on caller-chosen `messageId`s.
    seen: HashSet<(String, String)>,
}

struct TwoPhaseHost {
    dir: PathBuf,
    max_active: usize,
    state: Arc<Mutex<State>>,
}

impl TwoPhaseHost {
    fn open(dir: PathBuf, max_active: usize) -> io::Result<Arc<Self>> {
        fs::create_dir_all(&dir)?;
        let mut state = State {
            jobs: HashMap::new(),
            seen: HashSet::new(),
        };
        for item in fs::read_dir(&dir)? {
            let path = item?.path();
            if path.extension().is_none_or(|ext| ext != "json") {
                continue;
            }
            let id = path
                .file_stem()
                .expect("json stem")
                .to_string_lossy()
                .into_owned();
            let mut entry: JournalEntry = serde_json::from_slice(&fs::read(&path)?)?;
            state
                .seen
                .insert((entry.principal.clone(), entry.message_id.clone()));
            if matches!(entry.outcome, Outcome::Prepared | Outcome::Working) {
                // Unknown side-effect boundary across process crash: reconcile
                // to Failed and never auto-replay.
                entry.outcome = Outcome::Failed("Interrupted across restart".into());
                persist(&dir, &id, &entry)?;
            }
            state.jobs.insert(id, Job::new(entry, None));
        }
        Ok(Arc::new(Self {
            dir,
            max_active,
            state: Arc::new(Mutex::new(state)),
        }))
    }
}

fn persist(dir: &Path, id: &str, entry: &JournalEntry) -> io::Result<()> {
    let tmp = dir.join(format!("{id}.tmp"));
    let mut file = fs::File::create(&tmp)?;
    file.write_all(&serde_json::to_vec(entry).map_err(io::Error::other)?)?;
    file.sync_all()?;
    fs::rename(&tmp, dir.join(format!("{id}.json")))?;
    #[cfg(unix)]
    if let Ok(handle) = fs::File::open(dir) {
        let _ = handle.sync_all();
    }
    Ok(())
}

impl TaskHost for TwoPhaseHost {
    fn start(&self, start: HostedStart) -> BoxFuture<'_, Result<String, HostError>> {
        async move {
            let key = (start.principal.clone(), start.message_id.clone());
            let mut state = self.state.lock().unwrap();
            if state.seen.contains(&key) {
                return Err(HostError::Refused(
                    "duplicate messageId for this principal".into(),
                ));
            }
            let active = state
                .jobs
                .values()
                .filter(|job| !job.standing.borrow().is_terminal())
                .count();
            if active >= self.max_active {
                return Err(HostError::Busy("execution capacity reached".into()));
            }
            if let Some(prev) = &start.continues {
                let prior = state
                    .jobs
                    .get(prev)
                    .ok_or_else(|| HostError::Refused("unknown predecessor".into()))?;
                if prior.entry.principal != start.principal
                    || prior.entry.context_id != start.context_id
                {
                    return Err(HostError::Refused("context mismatch".into()));
                }
                if !prior.standing.borrow().is_terminal() {
                    return Err(HostError::Busy("context is still active".into()));
                }
            }
            let id = start.task_id;
            let entry = JournalEntry {
                principal: start.principal,
                message_id: start.message_id,
                context_id: start.context_id,
                outcome: Outcome::Prepared,
            };
            persist(&self.dir, &id, &entry)
                .map_err(|error| HostError::Internal(format!("persist prepared: {error}")))?;
            state.seen.insert(key);
            state.jobs.insert(
                id.clone(),
                Job::new(
                    entry,
                    Some(PendingLaunch {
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
        async move {
            let launch = {
                let mut state = self.state.lock().unwrap();
                let Some(job) = state.jobs.get_mut(&id) else {
                    return;
                };
                let Some(launch) = job.launch.take() else {
                    return;
                };
                job.entry.outcome = Outcome::Working;
                if let Err(error) = persist(&self.dir, &id, &job.entry) {
                    job.entry.outcome = Outcome::Failed(format!("persist working: {error}"));
                    job.standing.send_replace(job.entry.standing());
                    return;
                }
                job.standing.send_replace(HostedStanding::Working);
                (launch, job.cancel.subscribe())
            };
            let (launch, cancel) = launch;
            let shared = Arc::clone(&self.state);
            let dir = self.dir.clone();
            tokio::spawn(async move {
                let text = format!("echo: {}", launch.prompt);
                let mut state = shared.lock().unwrap();
                if let Some(job) = state.jobs.get_mut(&id) {
                    job.entry.outcome = if *cancel.borrow() {
                        Outcome::Canceled
                    } else {
                        Outcome::Completed(text)
                    };
                    let _ = persist(&dir, &id, &job.entry);
                    job.standing.send_replace(job.entry.standing());
                }
            });
        }
        .boxed()
    }

    fn aborted(&self, id: &str) -> BoxFuture<'_, ()> {
        let id = id.to_owned();
        async move {
            let mut state = self.state.lock().unwrap();
            if let Some(job) = state.jobs.get_mut(&id)
                && job.launch.take().is_some()
            {
                job.entry.outcome = Outcome::Failed("Aborted before index publication".into());
                let _ = persist(&self.dir, &id, &job.entry);
                job.standing.send_replace(job.entry.standing());
            }
        }
        .boxed()
    }

    fn standing(&self, id: &str) -> BoxFuture<'_, Result<HostedStanding, HostError>> {
        let result = self
            .state
            .lock()
            .unwrap()
            .jobs
            .get(id)
            .map(|job| job.entry.standing())
            .ok_or_else(|| HostError::Internal(format!("unknown host task {id}")));
        std::future::ready(result).boxed()
    }

    fn cancel(&self, id: &str) -> BoxFuture<'_, Result<(), HostError>> {
        let result = {
            let mut state = self.state.lock().unwrap();
            match state.jobs.get_mut(id) {
                Some(job) => {
                    job.cancel.send_replace(true);
                    if job.launch.take().is_some() {
                        job.entry.outcome = Outcome::Canceled;
                        let _ = persist(&self.dir, id, &job.entry);
                        job.standing.send_replace(HostedStanding::Canceled);
                    }
                    Ok(())
                }
                None => Err(HostError::Internal(format!("unknown host task {id}"))),
            }
        };
        std::future::ready(result).boxed()
    }

    fn settled(&self, id: &str) -> BoxFuture<'_, Result<(), HostError>> {
        let rx = self
            .state
            .lock()
            .unwrap()
            .jobs
            .get(id)
            .map(|job| job.standing.subscribe())
            .ok_or_else(|| HostError::Internal(format!("unknown host task {id}")));
        async move {
            let mut rx = rx?;
            let _ = rx.wait_for(HostedStanding::is_terminal).await;
            Ok(())
        }
        .boxed()
    }

    fn progress(&self, _id: &str) -> BoxStream<'static, HostedProgress> {
        stream::empty().boxed()
    }
}

fn send_request(message_id: &str, text: &str) -> SendMessageRequest {
    SendMessageRequest {
        message: Message {
            message_id: message_id.to_string(),
            ..Message::new(Role::User, vec![Part::text(text)])
        },
        configuration: None,
        metadata: None,
        tenant: None,
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let root = tempfile::tempdir()?;
    let host = TwoPhaseHost::open(root.path().join("host-runs"), 2)?;
    let identity = AgentIdentity::new("two-phase-example", "Minimal two-phase hosted agent.");
    let alice = Principal::new("alice").unwrap();
    let bob = Principal::new("bob").unwrap();
    let config = ServeConfig::hosted(identity, root.path().join("a2a-index"), host)
        .with_principal(alice.clone(), BearerToken::new("alice-secret").unwrap())
        .with_principal(bob.clone(), BearerToken::new("bob-secret").unwrap());
    let service = A2aService::open(config)?;

    // Direct A2aService call works with HostedStart::message_id — no HTTP capture needed.
    let SendMessageResponse::Task(first) = service
        .send_message(&alice, send_request("msg-1", "hello"))
        .await?
    else {
        unreachable!("hosted service returns a task");
    };
    println!("alice msg-1 -> {:?} ({})", first.status.state, first.id);

    // Same principal + same messageId is refused by the host's duplicate fence.
    let dup = service
        .send_message(&alice, send_request("msg-1", "hello"))
        .await
        .expect_err("duplicate messageId must be refused");
    println!("alice msg-1 replay refused: code={}", dup.code);

    // Distinct principal + identical messageId succeeds independently.
    let SendMessageResponse::Task(other) = service
        .send_message(&bob, send_request("msg-1", "hello from bob"))
        .await?
    else {
        unreachable!("hosted service returns a task");
    };
    println!("bob msg-1 -> {:?} ({})", other.status.state, other.id);

    // Loopback HTTP server binds cleanly without any outer capture middleware.
    let server = A2aServer::bind("127.0.0.1:0".parse()?, service.clone()).await?;
    println!(
        "bound loopback A2A server at {} (HTTP+JSON at {})",
        server.endpoint(),
        server.http_json_url()
    );
    service.shutdown().await;
    Ok(())
}
