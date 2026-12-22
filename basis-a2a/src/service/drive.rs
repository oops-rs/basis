//! Who drives a task: this process, from acceptance (or the next start) to
//! its terminal — see the parent module. A hosted task's driver only waits:
//! its host runs it.

use std::{
    collections::HashMap,
    sync::{Arc, MutexGuard},
    time::Duration,
};

use basis_tasks::{POLL, TaskHandle, Tasks, WaitOutcome, now_ms};
use futures::FutureExt;
use tokio::sync::watch;

use super::{
    A2aService, Backend,
    ask::{CallerHost, Questions},
};
use crate::{config::InboundApproval, host::TaskHost, index::Record, project::Standing};

/// This process's hold on one task it drives.
#[derive(Clone)]
pub(crate) struct Driver {
    /// Flipped to `true` when the driver returns.
    done: watch::Receiver<bool>,
    /// The question the task has open to its caller, if any.
    pub(crate) questions: Arc<Questions>,
}

/// Active drivers plus the shutdown flag guarded under one mutex so `drive()`
/// cannot insert or spawn a driver after [`A2aService::shutdown`] begins.
#[derive(Default)]
pub(crate) struct DriveState {
    pub(crate) stopping: bool,
    pub(crate) drivers: HashMap<String, Driver>,
}

/// Removes a task's publication gate and wakes all waiters on drop (even if
/// finalization panics).
pub(super) struct PublishGate {
    service: A2aService,
    id: String,
    done: watch::Sender<bool>,
}

impl Drop for PublishGate {
    fn drop(&mut self) {
        self.service.publishing().remove(&self.id);
        let _ = self.done.send(true);
    }
}

/// Removes an in-flight `TaskHost::aborted` tracker and wakes `shutdown()` on
/// drop (even if `aborted()` panics).
pub(super) struct AbortGate {
    service: A2aService,
    id: u64,
    done: watch::Sender<bool>,
}

impl Drop for AbortGate {
    fn drop(&mut self) {
        self.service.aborting().remove(&self.id);
        let _ = self.done.send(true);
    }
}

impl A2aService {
    fn drive_state(&self) -> MutexGuard<'_, DriveState> {
        self.inner
            .drivers
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn publishing(&self) -> MutexGuard<'_, HashMap<String, watch::Receiver<bool>>> {
        self.inner
            .publishing
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn aborting(&self) -> MutexGuard<'_, HashMap<u64, watch::Receiver<bool>>> {
        self.inner
            .aborting
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Registers a publication gate before `slot.publish` makes `id` visible in
    /// the index. Held until `store_push_config`, `TaskHost::published`, and
    /// `drive` complete (or dropped immediately if `slot.publish` fails).
    pub(super) fn begin_publishing(&self, id: String) -> PublishGate {
        let (done, rx) = watch::channel(false);
        self.publishing().insert(id.clone(), rx);
        PublishGate {
            service: self.clone(),
            id,
            done,
        }
    }

    /// Waits until any in-flight post-publish finalization for `id` has
    /// completed (`TaskHost::published` and `drive`). Returns immediately when
    /// `id` is already finalized.
    pub(crate) async fn await_published(&self, id: &str) {
        let gate = self.publishing().get(id).cloned();
        if let Some(mut gate) = gate {
            let _ = gate.wait_for(|done| *done).await;
        }
    }

    /// Registers a tracked `TaskHost::aborted` callback so
    /// [`A2aService::shutdown`] drains it before returning.
    pub(super) fn begin_abort(&self) -> AbortGate {
        let id = self
            .inner
            .next_abort_id
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let (done, rx) = watch::channel(false);
        self.aborting().insert(id, rx);
        AbortGate {
            service: self.clone(),
            id,
            done,
        }
    }

    /// The questions `id` has open, while this process drives it.
    pub(crate) fn questions(&self, id: &str) -> Option<Arc<Questions>> {
        self.drive_state()
            .drivers
            .get(id)
            .map(|driver| Arc::clone(&driver.questions))
    }

    /// Returns once this process's driver for `id` has returned — at once
    /// when there is none.
    pub(crate) async fn settled(&self, id: &str) {
        let driver = self.drive_state().drivers.get(id).cloned();
        if let Some(mut driver) = driver {
            let _ = driver.done.wait_for(|done| *done).await;
        }
    }

    /// Returns once `id` has settled or is waiting on its caller — where a
    /// blocking `SendMessage` answers (spec §3.1.1).
    pub(crate) async fn settled_or_asking(&self, record: &Record) {
        let Some(mut driver) = self.drive_state().drivers.get(&record.id).cloned() else {
            return;
        };
        match self.backend() {
            Backend::Tasks(_) => {
                let mut asked = driver.questions.watch();
                tokio::select! {
                    _ = driver.done.wait_for(|done| *done) => {}
                    _ = asked.wait_for(Option::is_some) => {}
                }
            }
            // A host's question is read off its standing (ADR-0034), at the
            // cadence a stream reads it.
            Backend::Hosted(_) => {
                tokio::select! {
                    _ = driver.done.wait_for(|done| *done) => {}
                    () = self.host_asks(record) => {}
                }
            }
        }
    }

    /// Returns once `record`'s hosted task stands `INPUT_REQUIRED` — or its
    /// standing cannot be read, which nothing waiting on it can wait out.
    async fn host_asks(&self, record: &Record) {
        loop {
            match self.standing(record).await {
                Ok(Standing::HostAsking(_)) | Err(_) => return,
                Ok(_) => tokio::time::sleep(POLL).await,
            }
        }
    }

    /// Stops driving every task, and returns once no driver is left.
    ///
    /// Each turn in flight is abandoned where it stands, as a crash would
    /// leave it, and nothing is recorded about it: no terminal state, and a
    /// question the turn had open to its caller is resolved as interrupted,
    /// so a later answer to it is refused. Every task stays resumable, and
    /// the next [`open`](A2aService::open) drives it again — a turn that was
    /// asking asks again, under a fresh call id. Nothing new is driven once
    /// this is called. Idempotent.
    ///
    /// [`A2aServer::serve_until`](crate::A2aServer::serve_until) calls this
    /// once its listener has drained. A host serving [`router`](crate::router)
    /// on a listener of its own calls it before its runtime goes away: a
    /// driver works on a blocking thread, which the runtime's shutdown does
    /// not stop.
    pub async fn shutdown(&self) {
        self.inner.stop.stop();
        let drivers: Vec<Driver> = {
            let mut state = self.drive_state();
            state.stopping = true;
            state.drivers.values().cloned().collect()
        };
        for driver in &drivers {
            driver.questions.interrupt();
        }
        // Drain any in-flight post-publish finalization (`store_push_config` +
        // `TaskHost::published`); with `state.stopping == true`, none of them
        // can register a new driver afterwards.
        loop {
            let gates: Vec<_> = self.publishing().values().cloned().collect();
            if gates.is_empty() {
                break;
            }
            for mut gate in gates {
                let _ = gate.wait_for(|done| *done).await;
            }
        }
        // Drain any in-flight `TaskHost::aborted` callbacks before returning.
        loop {
            let aborts: Vec<_> = self.aborting().values().cloned().collect();
            if aborts.is_empty() {
                break;
            }
            for mut abort in aborts {
                let _ = abort.wait_for(|done| *done).await;
            }
        }
        for mut driver in drivers {
            let _ = driver.done.wait_for(|done| *done).await;
        }
    }

    fn stopping(&self) -> bool {
        self.inner.stop.is_stopping()
    }

    /// Drives `record`'s task to its terminal on a task of its own — for a
    /// hosted task, awaits its host's word that it has settled.
    pub(super) fn drive(&self, record: &Record) {
        let questions = Arc::new(Questions::new());
        let (done, receiver) = watch::channel(false);
        let id = record.id.clone();
        {
            let mut state = self.drive_state();
            if state.stopping {
                // Shutdown has already begun: never insert or spawn a new
                // driver after `shutdown()` snapshotted active drivers.
                return;
            }
            state.drivers.insert(
                id.clone(),
                Driver {
                    done: receiver,
                    questions: Arc::clone(&questions),
                },
            );
        }
        let run = match self.backend() {
            Backend::Tasks(backend) => {
                let Some(handle) = record.handle().cloned() else {
                    eprintln!("basis-a2a: task {id} is not a basis-tasks task; not driving it");
                    self.drive_state().drivers.remove(&id);
                    let _ = done.send(true);
                    return;
                };
                // A task's questions go to its own caller, so its driver asks
                // through a host bound to this task alone.
                let tasks = match backend.approval {
                    InboundApproval::AskCaller { deadline } => {
                        backend.tasks.clone().with_prompt_host(Arc::new(CallerHost {
                            questions: Arc::clone(&questions),
                            deadline,
                        }))
                    }
                    InboundApproval::Never | InboundApproval::Always => backend.tasks.clone(),
                };
                drive_task(self.clone(), tasks, handle, id.clone()).boxed()
            }
            Backend::Hosted(host) => {
                let Some(host_id) = record.host_id().map(str::to_string) else {
                    eprintln!("basis-a2a: task {id} is not a hosted task; not awaiting it");
                    self.drive_state().drivers.remove(&id);
                    let _ = done.send(true);
                    return;
                };
                await_hosted(
                    self.clone(),
                    Arc::clone(host),
                    host_id,
                    id.clone(),
                    record.deadline_ms,
                )
                .boxed()
            }
        };
        let service = self.clone();
        let watching = self.clone().watch_status(record.clone());
        self.inner.runtime.spawn(async move {
            // The watch ends with the run: a settled task's time is the
            // run's to record. Bias toward `run` so a task already settled on
            // open or completion records `finished_ms` directly without an
            // extra intermediate status write.
            tokio::select! {
                biased;
                () = run => {}
                () = watching => {}
            }
            service.drive_state().drivers.remove(&id);
            let _ = done.send(true);
        });
    }

    /// Looks at where `record`'s task stands at the cadence a stream does,
    /// for as long as it is driven, so the time each status is reached is
    /// recorded when it is reached, whether or not anyone is looking: a
    /// question's time is when the task began waiting on its caller, not
    /// when a caller first asked after it.
    async fn watch_status(self, record: Record) {
        loop {
            // Wait one poll interval before background-stamping intermediate
            // status: explicit caller reads (`GetTask`, `ListTasks`, streams,
            // push monitors) call `observed` directly, while fast tasks that
            // settle within `POLL` avoid an immediately-overwritten `since`
            // disk sync right before `finish`.
            tokio::time::sleep(POLL).await;
            // A look that fails is tried again on the next beat; a host
            // that cannot say where its task stands is not news every 100ms.
            let _ = self.observed(&record).await;
        }
    }

    /// `record` as the index holds it once its task is seen settled, with
    /// the moment it settled recorded if nobody has yet.
    ///
    /// A stream reads its record when it opens, before the task settles, so
    /// that copy has no finish time and its terminal status would say the
    /// task's creation time. The driver records the finish when its run
    /// returns, which may be after a stream polls and sees the task settled.
    /// The first time recorded is kept, so recording it here makes the
    /// stream's terminal status and `GetTask` say the same instant whoever
    /// gets there first.
    pub(crate) fn as_settled(&self, record: &Record) -> Record {
        self.record_settled(&record.id);
        self.inner
            .index
            .get(&record.id)
            .unwrap_or_else(|| record.clone())
    }

    /// Records that `id` settled, now.
    fn record_settled(&self, id: &str) {
        if let Err(error) = self.inner.index.finish(id, now_ms()) {
            eprintln!("basis-a2a: record task {id} settling: {error}");
        }
    }

    pub(super) fn resume_unsettled(&self) {
        for record in self.inner.index.all() {
            if record.finished_ms.is_some() {
                continue;
            }
            // A task accepted before this server held anyone to workflows
            // is stopped before it is driven again.
            let Some(record) = self.stop_unbound(record) else {
                continue;
            };
            let backend = match self.backend() {
                Backend::Tasks(backend) => backend,
                // A host's task is awaited again, never started again
                // (ADR-0033 §5): if it settled while nobody here was
                // watching, its host says so at once.
                Backend::Hosted(_) => {
                    self.drive(&record);
                    continue;
                }
            };
            let Some(handle) = record.handle() else {
                eprintln!(
                    "basis-a2a: task {} is not a basis-tasks task; not resuming it",
                    record.id
                );
                continue;
            };
            match backend.tasks.terminal(handle) {
                // Settled while nobody here was watching: the time is when we
                // noticed, the closest fact there is.
                Ok(Some(_)) => self.record_settled(&record.id),
                Ok(None) => self.drive(&record),
                Err(error) => eprintln!("basis-a2a: resume task {}: {error}", record.id),
            }
        }
    }
}

/// Attaches to a `basis-tasks` task and runs it to its terminal.
async fn drive_task(service: A2aService, tasks: Tasks, handle: TaskHandle, id: String) {
    // `Duration::MAX` is "until it settles": the task's own deadline bounds
    // the run, and a wait is only ever an observation of it.
    match tasks.wait(&handle, None, Duration::MAX, None).await {
        Ok(WaitOutcome::Terminal(_)) => service.record_settled(&id),
        // Shutting down: left for the next start, on purpose.
        Ok(WaitOutcome::TimedOut { .. }) if service.stopping() => {}
        Ok(WaitOutcome::TimedOut { .. }) => {
            eprintln!("basis-a2a: task {id} stopped being driven before it settled");
        }
        Err(error) => eprintln!("basis-a2a: drive task {id}: {error}"),
    }
}

/// Waits for a host's task to settle, and records that it did. A shutdown
/// stops the waiting and records nothing; the next start waits again.
///
/// A task still unsettled at its deadline is asked to stop, once: the host
/// was to have settled it by then (ADR-0033 §1), and the server is what
/// promised the caller the deadline. The waiting goes on, because only the
/// host can say how the task ended — what it reports is what the caller is
/// told.
async fn await_hosted(
    service: A2aService,
    host: Arc<dyn TaskHost>,
    host_id: String,
    id: String,
    deadline_ms: Option<u64>,
) {
    let overdue = async {
        let Some(deadline_ms) = deadline_ms else {
            return std::future::pending().await;
        };
        tokio::time::sleep(Duration::from_millis(deadline_ms.saturating_sub(now_ms()))).await;
        eprintln!("basis-a2a: hosted task {id} is past its deadline; canceling it");
        if let Err(error) = host.cancel(&host_id).await {
            eprintln!("basis-a2a: cancel overdue hosted task {id}: {error}");
        }
        std::future::pending::<()>().await
    };
    tokio::select! {
        // A task that has settled is recorded so, even as the server stops.
        biased;
        settled = host.settled(&host_id) => match settled {
            Ok(()) => service.record_settled(&id),
            Err(error) => eprintln!("basis-a2a: await hosted task {id}: {error}"),
        },
        () = service.inner.stop.stopping() => {}
        () = overdue => {}
    }
}
