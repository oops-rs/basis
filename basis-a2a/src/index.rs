//! Which A2A ids this server handed out, for which tasks.
//!
//! A basis task directory knows nothing about A2A, and should not: it is
//! exactly what `basis-tasks` writes, readable by `basis list` and `basis
//! watch` with no adapter in sight. What A2A adds — a `contextId` grouping
//! follow-ups, the caller's own `messageId`, the full text it sent — lives
//! here, one small file per task under the host directory
//! `basis_tasks::Tasks::host_dir` gives this crate, or under the state
//! directory of a server whose tasks a host runs (ADR-0033 §2).
//!
//! For a `basis-tasks` task the A2A task id is the handle's own task part
//! (32 hex digits); the workspace key in front of it is the same for every
//! task one server serves, so it adds nothing a caller needs. For a hosted
//! task the server mints an id of the same shape and keeps the host's own
//! beside it, so a caller never sees a host's id and a host never parses an
//! A2A one. A caller's id is only ever looked up in memory, never joined
//! onto a path, so nothing a caller sends can name a file.
//!
//! Losing this directory loses the A2A view of past tasks, never a task:
//! every `basis-tasks` one is still a basis task, still listed and still
//! resumable by the CLI, and a hosted one is still its host's.

mod admission;
#[cfg(unix)]
mod sync;

use admission::Entries;
use std::{
    fs, io,
    io::Write,
    path::{Path, PathBuf},
    sync::{Mutex, MutexGuard},
};
#[cfg(unix)]
use sync::DirSyncer;

use a2a::Part;
use basis_tasks::TaskHandle;
use serde::{Deserialize, Serialize};
use tempfile::NamedTempFile;

use crate::config::{DEFAULT_PRINCIPAL, Principal};

/// Who runs a task, and the id it knows the task by.
///
/// One server serves one backend, so every record it writes carries the
/// same kind of key; a record of the other kind is one this server never
/// wrote, and is refused where it is used rather than guessed at.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Key {
    /// A `basis-tasks` task, by its full handle, `<workspace key>/<id>`.
    Tasks(TaskHandle),
    /// A task a host runs, by the host's own id for it (ADR-0033 §4). A
    /// caller never sees it.
    Hosted(String),
}

/// One task this server accepted.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "Stored", into = "Stored")]
pub(crate) struct Record {
    /// The A2A task id: the handle's task part, or one this server minted
    /// for a hosted task.
    pub(crate) id: String,
    pub(crate) key: Key,
    /// The name of the principal whose message created the task, recorded
    /// here rather than inferred later (proposal 0005 §4). A record written
    /// before principals existed belongs to the one caller there was.
    pub(crate) principal: String,
    pub(crate) context_id: String,
    /// The caller's `messageId` for the message that started the task.
    pub(crate) message_id: String,
    /// The prompt the task was started with: the caller's text exactly as
    /// sent, or its parts rendered into one (see `service::parts`).
    pub(crate) text: String,
    /// The caller's parts, kept only when some were more than text — the
    /// history then shows what was sent, not what the model was handed.
    pub(crate) parts: Option<Vec<Part>>,
    pub(crate) created_ms: u64,
    /// Strict acceptance order in this context. Legacy rows use zero.
    pub(crate) sequence: u64,
    /// The hop the message that started the task arrived at (ADR-0030 §9).
    pub(crate) hop: u32,
    /// When the task gives up: its own deadline, clamped to its caller's.
    /// Absent on records written before hops existed.
    pub(crate) deadline_ms: Option<u64>,
    /// When this server saw the task settle. Absent while it runs.
    pub(crate) finished_ms: Option<u64>,
    /// The status the task stands in while it runs, and when this server
    /// first saw it stand there. Absent until the task leaves `SUBMITTED`,
    /// whose time is `created_ms`, and on records from before it existed.
    pub(crate) since: Option<Since>,
    /// The workflows the task was built with, in card order, on a server
    /// configured with them: what a later request about it must still be
    /// allowed. Absent on a server with none, and on a record from before
    /// they existed.
    pub(crate) workflows: Option<Vec<String>>,
    /// Set when the task was stopped because a workflow it was built with
    /// was no longer allowed its caller. From then on the task is reported
    /// failed with this reason, whatever its backend says of it.
    pub(crate) withdrawn: Option<Withdrawn>,
}

/// A status a running task reached, and when.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Since {
    /// Which status: its state, and for a question the question it asks, so
    /// a question asked again after a reply is a status reached again
    /// ([`Standing::key`](crate::project::Standing::key)).
    pub(crate) key: String,
    pub(crate) at_ms: u64,
}

/// Why, and when, a task was stopped for a workflow withdrawn from its
/// caller.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Withdrawn {
    /// What the caller is told: which workflow, and whom to ask.
    pub(crate) reason: String,
    pub(crate) at_ms: u64,
}

/// A record as it is written: [`Key`] spread over two optional fields, so a
/// file written before hosted tasks existed — `handle` and no `host_id` —
/// still loads as the `basis-tasks` record it is.
#[derive(Serialize, Deserialize)]
struct Stored {
    id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    handle: Option<TaskHandle>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    host_id: Option<String>,
    #[serde(default = "default_principal")]
    principal: String,
    context_id: String,
    message_id: String,
    text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    parts: Option<Vec<Part>>,
    created_ms: u64,
    #[serde(default)]
    sequence: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    hop: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    deadline_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    finished_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    since: Option<Since>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    workflows: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    withdrawn: Option<Withdrawn>,
}

impl TryFrom<Stored> for Record {
    type Error = String;

    fn try_from(stored: Stored) -> Result<Self, Self::Error> {
        let key = match (stored.handle, stored.host_id) {
            (Some(handle), None) => Key::Tasks(handle),
            (None, Some(host_id)) => Key::Hosted(host_id),
            _ => return Err("a task record names exactly one of `handle` and `host_id`".into()),
        };
        Ok(Self {
            id: stored.id,
            key,
            principal: stored.principal,
            context_id: stored.context_id,
            message_id: stored.message_id,
            text: stored.text,
            parts: stored.parts,
            created_ms: stored.created_ms,
            sequence: stored.sequence,
            hop: stored.hop,
            deadline_ms: stored.deadline_ms,
            finished_ms: stored.finished_ms,
            since: stored.since,
            workflows: stored.workflows,
            withdrawn: stored.withdrawn,
        })
    }
}

impl From<Record> for Stored {
    fn from(record: Record) -> Self {
        let (handle, host_id) = match record.key {
            Key::Tasks(handle) => (Some(handle), None),
            Key::Hosted(host_id) => (None, Some(host_id)),
        };
        Self {
            id: record.id,
            handle,
            host_id,
            principal: record.principal,
            context_id: record.context_id,
            message_id: record.message_id,
            text: record.text,
            parts: record.parts,
            created_ms: record.created_ms,
            sequence: record.sequence,
            hop: record.hop,
            deadline_ms: record.deadline_ms,
            finished_ms: record.finished_ms,
            since: record.since,
            workflows: record.workflows,
            withdrawn: record.withdrawn,
        }
    }
}

impl Record {
    /// A `basis-tasks` task's record: its A2A id is the handle's task part.
    #[cfg(test)]
    pub(crate) fn new(
        handle: &TaskHandle,
        principal: &Principal,
        context_id: String,
        message_id: String,
        text: String,
        created_ms: u64,
    ) -> Self {
        Self::keyed(
            task_id_of(handle).to_string(),
            Key::Tasks(handle.clone()),
            principal,
            context_id,
            message_id,
            text,
            created_ms,
        )
    }

    /// A record under the A2A id `id`, for the task `key` names.
    pub(crate) fn keyed(
        id: String,
        key: Key,
        principal: &Principal,
        context_id: String,
        message_id: String,
        text: String,
        created_ms: u64,
    ) -> Self {
        Self {
            id,
            key,
            principal: principal.name().to_string(),
            context_id,
            message_id,
            text,
            parts: None,
            hop: 0,
            deadline_ms: None,
            created_ms,
            sequence: 0,
            finished_ms: None,
            since: None,
            workflows: None,
            withdrawn: None,
        }
    }

    /// This record, bound to the workflows its task was built with.
    pub(crate) fn with_workflows(self, workflows: Option<Vec<String>>) -> Self {
        Self { workflows, ..self }
    }

    pub(crate) fn with_parts(self, parts: Option<Vec<Part>>) -> Self {
        Self { parts, ..self }
    }

    pub(crate) fn with_hops(self, hop: u32, deadline_ms: u64) -> Self {
        Self {
            hop,
            deadline_ms: Some(deadline_ms),
            ..self
        }
    }

    /// The `basis-tasks` handle, when a `basis-tasks` task is what this
    /// record names.
    pub(crate) fn handle(&self) -> Option<&TaskHandle> {
        match &self.key {
            Key::Tasks(handle) => Some(handle),
            Key::Hosted(_) => None,
        }
    }

    /// The host's id for the task, when a host runs it.
    pub(crate) fn host_id(&self) -> Option<&str> {
        match &self.key {
            Key::Hosted(host_id) => Some(host_id),
            Key::Tasks(_) => None,
        }
    }

    /// The moment the task reached the status it was last seen in: when it
    /// settled, else when it reached the status it runs in, else when it
    /// was accepted.
    pub(crate) fn status_ms(&self) -> u64 {
        self.finished_ms
            .or(self.since.as_ref().map(|since| since.at_ms))
            .unwrap_or(self.created_ms)
    }
}

fn is_zero(value: &u32) -> bool {
    *value == 0
}

fn default_principal() -> String {
    DEFAULT_PRINCIPAL.to_string()
}

/// The handle's task part — what A2A calls the task id.
pub(crate) fn task_id_of(handle: &TaskHandle) -> &str {
    handle
        .as_str()
        .rsplit_once('/')
        .map_or(handle.as_str(), |(_, id)| id)
}

/// Number of striped per-record write locks guarding read-modify-write
/// updates in [`Index::update`] so disk I/O runs outside the global index map
/// mutex while still serializing concurrent updates to the same task id.
const RECORD_LOCK_STRIPES: usize = 64;

/// Every record this server has written, in memory, over one directory.
pub(crate) struct Index {
    dir: PathBuf,
    entries: Mutex<Entries>,
    /// Striped per-record locks acquired strictly *before* `entries` inside
    /// [`update`](Self::update) so `persist` runs without holding `entries`.
    record_locks: Box<[Mutex<()>]>,
    /// Coalesces concurrent directory `sync_all()` calls on initial publish
    /// without weakening per-publish durability.
    #[cfg(unix)]
    dir_sync: DirSyncer,
}

impl Index {
    /// Loads every record under `dir/tasks`. A file that cannot be read or
    /// parsed fails the load, naming it: a server that silently dropped one
    /// would answer `TaskNotFound` for a task a caller was handed.
    pub(crate) fn open(dir: &Path) -> io::Result<Self> {
        let dir = dir.join("tasks");
        fs::create_dir_all(&dir)?;
        let mut entries = Entries::default();
        for entry in fs::read_dir(&dir)? {
            let path = entry?.path();
            if path.extension().is_none_or(|extension| extension != "json") {
                continue;
            }
            let bytes = fs::read(&path)?;
            let record: Record = serde_json::from_slice(&bytes).map_err(|error| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("{}: {error}", path.display()),
                )
            })?;
            entries.add(record);
        }
        let record_locks = (0..RECORD_LOCK_STRIPES)
            .map(|_| Mutex::new(()))
            .collect::<Vec<_>>()
            .into_boxed_slice();
        Ok(Self {
            dir,
            entries: Mutex::new(entries),
            record_locks,
            #[cfg(unix)]
            dir_sync: DirSyncer::default(),
        })
    }

    fn entries(&self) -> MutexGuard<'_, Entries> {
        self.entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn record_lock(&self, id: &str) -> MutexGuard<'_, ()> {
        let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
        for byte in id.as_bytes() {
            hash ^= u64::from(*byte);
            hash = hash.wrapping_mul(0x0100_0000_01b3);
        }
        let stripe = (hash as usize) % self.record_locks.len();
        self.record_locks[stripe]
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// The record `id` names, whoever owns it — for this server's own
    /// bookkeeping. A caller's lookup goes through [`owned`](Self::owned).
    pub(crate) fn get(&self, id: &str) -> Option<Record> {
        self.entries().tasks.get(id).cloned()
    }

    /// The record `id` names, when `caller` owns it. Another principal's task
    /// is `None` exactly as a missing one is, so "not yours" and "not found"
    /// cannot be told apart (ADR-0030 §8).
    pub(crate) fn owned(&self, caller: &Principal, id: &str) -> Option<Record> {
        self.get(id).filter(|record| caller.owns(&record.principal))
    }

    pub(crate) fn all(&self) -> Vec<Record> {
        self.entries().tasks.values().cloned().collect()
    }

    /// Every record `caller` owns.
    pub(crate) fn all_owned(&self, caller: &Principal) -> Vec<Record> {
        self.entries()
            .tasks
            .values()
            .filter(|record| caller.owns(&record.principal))
            .cloned()
            .collect()
    }

    #[cfg(test)]
    fn insert(&self, record: Record) -> io::Result<()> {
        self.persist(&record, false)?;
        self.entries().add(record);
        Ok(())
    }

    /// Records that `id` settled at `finished_ms`. A record already marked
    /// keeps its first time.
    pub(crate) fn finish(&self, id: &str, finished_ms: u64) -> io::Result<()> {
        self.update(id, |record| {
            if record.finished_ms.is_some() {
                return false;
            }
            record.finished_ms = Some(finished_ms);
            true
        })
        .map(drop)
    }

    /// Records that `id`'s running task stands in the status `key` names
    /// since `at_ms`, unless that is already the status recorded; returns
    /// the record as it then stands. A settled task's record is left alone:
    /// its time is when it settled.
    pub(crate) fn reached(&self, id: &str, key: &str, at_ms: u64) -> io::Result<Option<Record>> {
        self.update(id, |record| {
            if record.finished_ms.is_some()
                || record.since.as_ref().is_some_and(|since| since.key == key)
            {
                return false;
            }
            record.since = Some(Since {
                key: key.to_string(),
                at_ms,
            });
            true
        })
    }

    /// Records that `id` was stopped for `withdrawn`, and returns the record
    /// as it then stands. A record already marked keeps its first reason;
    /// `None` when there is no such record.
    pub(crate) fn withdraw(&self, id: &str, withdrawn: Withdrawn) -> io::Result<Option<Record>> {
        self.update(id, |record| {
            if record.withdrawn.is_some() {
                return false;
            }
            record.withdrawn = Some(withdrawn);
            true
        })
    }

    /// Changes `id`'s record with `change`, which says whether it changed
    /// anything, and returns the record as it then stands. Serialized per
    /// record id so two changes to one record cannot each write over the other
    /// (a status reached and a settling recorded at the same moment both
    /// stand), while keeping disk persistence outside the global index map
    /// lock so concurrent tasks do not block on each other's `sync_all`.
    fn update(
        &self,
        id: &str,
        change: impl FnOnce(&mut Record) -> bool,
    ) -> io::Result<Option<Record>> {
        let _record_guard = self.record_lock(id);
        let (record, changed) = {
            let entries = self.entries();
            let Some(record) = entries.tasks.get(id) else {
                return Ok(None);
            };
            let mut record = record.clone();
            let changed = change(&mut record);
            (record, changed)
        };
        if changed {
            self.persist(&record, false)?;
            self.entries().update(record.clone());
        }
        Ok(Some(record))
    }

    fn persist(&self, record: &Record, sync_dir: bool) -> io::Result<()> {
        let bytes = serde_json::to_vec(record).map_err(io::Error::other)?;
        #[cfg(unix)]
        let prepare = sync_dir.then(|| self.dir_sync.begin_prepare());
        let mut temporary = NamedTempFile::new_in(&self.dir)?;
        temporary.write_all(&bytes)?;
        temporary.as_file().sync_all()?;
        temporary
            .persist(self.dir.join(format!("{}.json", record.id)))
            .map_err(|error| error.error)?;
        // Coalesced best-effort directory sync on initial file creation after
        // the rename has already made `<id>.json` visible: every caller waits
        // until a `dir.sync_all()` started strictly *after* its own rename has
        // finished, preserving per-publish power-loss durability while
        // amortizing concurrent publishes into one barrier.
        #[cfg(unix)]
        if let Some(prepare) = prepare {
            let epoch = prepare.finish_rename();
            self.dir_sync.sync(&self.dir, epoch);
        }
        #[cfg(not(unix))]
        let _ = sync_dir;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: &str = "0123456789abcdef";

    fn handle(id: &str) -> TaskHandle {
        TaskHandle::parse(format!("{KEY}/{id}")).unwrap()
    }

    fn record(id: &str, context: &str, created_ms: u64) -> Record {
        Record::new(
            &handle(id),
            &Principal::anonymous(),
            context.into(),
            format!("m-{id}"),
            "hello".into(),
            created_ms,
        )
    }

    #[test]
    fn the_a2a_id_is_the_handles_task_part() {
        let id = "a".repeat(32);
        assert_eq!(task_id_of(&handle(&id)), id);
    }

    #[test]
    fn a_record_survives_reopening() {
        let dir = tempfile::tempdir().unwrap();
        let index = Index::open(dir.path()).unwrap();
        let id = "b".repeat(32);
        index.insert(record(&id, "ctx", 1)).unwrap();
        index.finish(&id, 5).unwrap();

        let reopened = Index::open(dir.path()).unwrap();
        let loaded = reopened.get(&id).expect("persisted");
        assert_eq!(loaded.finished_ms, Some(5));
        assert_eq!(loaded.handle(), Some(&handle(&id)));
    }

    #[test]
    fn finishing_twice_keeps_the_first_time() {
        let dir = tempfile::tempdir().unwrap();
        let index = Index::open(dir.path()).unwrap();
        let id = "c".repeat(32);
        index.insert(record(&id, "ctx", 1)).unwrap();
        index.finish(&id, 5).unwrap();
        index.finish(&id, 9).unwrap();
        assert_eq!(index.get(&id).unwrap().status_ms(), 5);
    }

    #[tokio::test]
    async fn the_latest_task_in_a_context_is_the_last_accepted() {
        let dir = tempfile::tempdir().unwrap();
        let index = Index::open(dir.path()).unwrap();
        index.insert(record(&"1".repeat(32), "ctx", 1)).unwrap();
        index.insert(record(&"2".repeat(32), "ctx", 3)).unwrap();
        index.insert(record(&"3".repeat(32), "other", 9)).unwrap();
        let caller = Principal::anonymous();
        assert_eq!(
            index.predecessor(&caller, "ctx").await.unwrap().key,
            Key::Tasks(handle(&"2".repeat(32)))
        );
        assert!(index.predecessor(&caller, "missing").await.is_none());
    }

    #[tokio::test]
    async fn acceptance_beats_equal_or_reversed_clocks_and_survives_reopening() {
        let dir = tempfile::tempdir().unwrap();
        let index = Index::open(dir.path()).unwrap();
        let caller = Principal::anonymous();
        // The old writer gave the two initial rows only a clock. Resolve
        // ties deterministically, then let actual acceptance order take over.
        for id in ["d", "e"] {
            index.insert(record(&id.repeat(32), "ctx", 50)).unwrap();
        }
        assert_eq!(
            index.predecessor(&caller, "ctx").await.unwrap().key,
            Key::Tasks(handle(&"e".repeat(32)))
        );
        for (seq, id) in [(1, "c"), (2, "b"), (3, "a")] {
            let mut next = record(&id.repeat(32), "ctx", 2);
            next.sequence = seq;
            index.reserve(&caller).publish(&next).unwrap();
        }
        drop(index);
        let index = Index::open(dir.path()).unwrap();
        let head = index.predecessor(&caller, "ctx").await.unwrap();
        assert_eq!(head.sequence, 3);
        assert_eq!(head.key, Key::Tasks(handle(&"a".repeat(32))));
    }

    #[test]
    fn a_failed_index_write_releases_the_reservation_without_publication() {
        let dir = tempfile::tempdir().unwrap();
        let index = Index::open(dir.path()).unwrap();
        let caller = Principal::anonymous();
        let entry = record(&"b".repeat(32), "ctx", 2);
        fs::create_dir(index.dir.join(format!("{}.json", entry.id))).unwrap();
        assert!(index.reserve(&caller).publish(&entry).is_err());
        let next = index.reserve(&caller);
        assert_eq!(next.earlier, 0);
        assert!(next.unsettled.is_empty());
        assert!(index.get(&entry.id).is_none());
    }

    #[tokio::test]
    async fn another_principals_record_is_not_found() {
        let dir = tempfile::tempdir().unwrap();
        let index = Index::open(dir.path()).unwrap();
        let id = "d".repeat(32);
        let alice = Principal::new("alice").unwrap();
        let bob = Principal::new("bob").unwrap();
        let mut owned = record(&id, "ctx", 1);
        owned.principal = alice.name().to_string();
        index.insert(owned).unwrap();
        assert!(index.owned(&alice, &id).is_some());
        assert!(index.owned(&bob, &id).is_none());
        assert!(index.all_owned(&bob).is_empty());
        assert!(index.predecessor(&bob, "ctx").await.is_none());
    }

    #[test]
    fn a_record_written_before_principals_belongs_to_the_default_one() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("tasks")).unwrap();
        let id = "e".repeat(32);
        let legacy = serde_json::json!({
            "id": id, "handle": format!("{KEY}/{id}"), "context_id": "ctx",
            "message_id": "m", "text": "hi", "created_ms": 1,
        });
        fs::write(
            dir.path().join(format!("tasks/{id}.json")),
            legacy.to_string(),
        )
        .unwrap();
        let index = Index::open(dir.path()).unwrap();
        assert!(index.owned(&Principal::anonymous(), &id).is_some());
    }

    #[test]
    fn a_hosted_record_survives_reopening_under_its_hosts_id() {
        let dir = tempfile::tempdir().unwrap();
        let index = Index::open(dir.path()).unwrap();
        let id = "f".repeat(32);
        let hosted = Record::keyed(
            id.clone(),
            Key::Hosted("run-7".into()),
            &Principal::anonymous(),
            "ctx".into(),
            "m".into(),
            "hi".into(),
            1,
        );
        index.insert(hosted).unwrap();
        let loaded = Index::open(dir.path()).unwrap().get(&id).unwrap();
        assert_eq!(loaded.host_id(), Some("run-7"));
        assert!(loaded.handle().is_none());
    }

    #[test]
    fn a_withdrawal_and_the_bound_workflows_survive_reopening_and_the_first_reason_stands() {
        let dir = tempfile::tempdir().unwrap();
        let index = Index::open(dir.path()).unwrap();
        let id = "9".repeat(32);
        index
            .insert(record(&id, "ctx", 1).with_workflows(Some(vec!["build".into()])))
            .unwrap();
        let first = Withdrawn {
            reason: "build is closed".into(),
            at_ms: 5,
        };
        index.withdraw(&id, first.clone()).unwrap();
        index
            .withdraw(
                &id,
                Withdrawn {
                    reason: "again".into(),
                    at_ms: 9,
                },
            )
            .unwrap();

        let loaded = Index::open(dir.path()).unwrap().get(&id).unwrap();
        assert_eq!(
            loaded.workflows.as_deref(),
            Some(&["build".to_string()][..])
        );
        assert_eq!(loaded.withdrawn, Some(first));
        assert!(
            index
                .withdraw("missing", loaded.withdrawn.unwrap())
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn a_record_from_before_workflows_has_none_and_writes_none() {
        let written = serde_json::to_value(record(&"8".repeat(32), "ctx", 1)).unwrap();
        assert!(written.get("workflows").is_none());
        assert!(written.get("withdrawn").is_none());
        let read: Record = serde_json::from_value(written).unwrap();
        assert_eq!(read.workflows, None);
        assert_eq!(read.withdrawn, None);
    }

    #[test]
    fn a_record_naming_both_keys_or_neither_is_refused() {
        let id = "0".repeat(32);
        for key in [
            serde_json::json!({"handle": format!("{KEY}/{id}"), "host_id": "x"}),
            serde_json::json!({}),
        ] {
            let mut raw = serde_json::json!({
                "id": id, "context_id": "ctx", "message_id": "m", "text": "hi",
                "created_ms": 1,
            });
            raw.as_object_mut()
                .unwrap()
                .extend(key.as_object().unwrap().clone());
            assert!(serde_json::from_value::<Record>(raw).is_err());
        }
    }

    #[test]
    fn an_unreadable_record_fails_the_open_by_name() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("tasks")).unwrap();
        fs::write(dir.path().join("tasks/broken.json"), b"{").unwrap();
        let error = Index::open(dir.path()).err().expect("refused");
        assert!(error.to_string().contains("broken.json"), "{error}");
    }

    #[test]
    fn concurrent_updates_on_same_record_preserve_both_since_and_finished_ms() {
        let dir = tempfile::tempdir().unwrap();
        let index = std::sync::Arc::new(Index::open(dir.path()).unwrap());
        let id = "7".repeat(32);
        let caller = Principal::anonymous();
        index
            .reserve(&caller)
            .publish(&record(&id, "ctx", 1))
            .unwrap();

        let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
        let i1 = std::sync::Arc::clone(&index);
        let b1 = std::sync::Arc::clone(&barrier);
        let id1 = id.clone();
        let t1 = std::thread::spawn(move || {
            b1.wait();
            i1.reached(&id1, "working", 10).unwrap();
        });
        let i2 = std::sync::Arc::clone(&index);
        let b2 = std::sync::Arc::clone(&barrier);
        let id2 = id.clone();
        let t2 = std::thread::spawn(move || {
            b2.wait();
            i2.finish(&id2, 20).unwrap();
        });
        t1.join().unwrap();
        t2.join().unwrap();

        let loaded = Index::open(dir.path()).unwrap().get(&id).unwrap();
        assert_eq!(loaded.finished_ms, Some(20));
        // If `reached` ran first, `since` is preserved alongside `finished_ms`;
        // if `finish` ran first, `reached` is a no-op because `finished_ms.is_some()`.
        // In neither ordering may `reached` overwrite `finished_ms`.
        assert_eq!(loaded.status_ms(), 20);
        // Settled task is removed from `unsettled` admission set.
        let slot = index.reserve(&caller);
        assert!(slot.unsettled.is_empty());
    }

    #[test]
    fn failed_update_persist_leaves_in_memory_record_and_unsettled_set_unchanged() {
        let dir = tempfile::tempdir().unwrap();
        let index = Index::open(dir.path()).unwrap();
        let id = "6".repeat(32);
        let caller = Principal::anonymous();
        index
            .reserve(&caller)
            .publish(&record(&id, "ctx", 1))
            .unwrap();

        let tasks_dir = dir.path().join("tasks");
        let unavailable = dir.path().join("unavailable");
        fs::rename(&tasks_dir, &unavailable).unwrap();

        assert!(index.reached(&id, "working", 10).is_err());
        assert!(index.finish(&id, 20).is_err());
        assert!(
            index
                .withdraw(
                    &id,
                    Withdrawn {
                        reason: "closed".into(),
                        at_ms: 30,
                    },
                )
                .is_err()
        );

        let unchanged = index.get(&id).unwrap();
        assert_eq!(unchanged.since, None);
        assert_eq!(unchanged.finished_ms, None);
        assert_eq!(unchanged.withdrawn, None);
        assert_eq!(index.reserve(&caller).unsettled.len(), 1);

        // Restore and verify subsequent finish succeeds and clears unsettled.
        fs::rename(&unavailable, &tasks_dir).unwrap();
        index.finish(&id, 40).unwrap();
        assert_eq!(index.get(&id).unwrap().finished_ms, Some(40));
        assert!(index.reserve(&caller).unsettled.is_empty());
    }
}
