//! A single writer for task accounting, held inside the attach lock.
//! The presentation journal can lag, fill up or close. Charges arrive on
//! Mentra's synchronous tap before control returns to the turn driver.

use std::sync::{Arc, Mutex, PoisonError};

use basis::{AgentEventTapGuard, CancellationToken, PreparedRun, RunSpend};

use crate::{
    data_dir::AgentPaths,
    state::{TaskMeta, now_ms, save_meta},
};

struct Writer {
    meta: TaskMeta,
    failure: Option<String>,
}

/// While this value exists the driver must not write a stale copy of meta.
/// Quiesce the tap on *every* exit, including timeout and shutdown.
pub(super) struct Meter<'a> {
    destination: &'a mut TaskMeta,
    writer: Arc<Mutex<Writer>>,
    tap: AgentEventTapGuard,
}

impl<'a> Meter<'a> {
    pub(super) fn start(
        run: &PreparedRun,
        paths: &AgentPaths,
        meta: &'a mut TaskMeta,
        cancel: CancellationToken,
    ) -> Self {
        let writer = Arc::new(Mutex::new(Writer {
            meta: meta.clone(),
            failure: None,
        }));
        let active = Arc::clone(&writer);
        let paths = paths.clone();
        let tap = run.register_agent_event_tap(move |event| {
            let Some(charge) = RunSpend::charge(event) else {
                return;
            };
            let mut writer = active.lock().unwrap_or_else(PoisonError::into_inner);
            let spent = writer.meta.spend().plus(charge);
            writer.meta.usage = spent.usage;
            writer.meta.tool_calls = spent.tool_calls;
            writer.meta.updated_ms = now_ms();
            if writer.failure.is_none()
                && let Err(error) = save_meta(&paths, &writer.meta)
            {
                writer.failure = Some(error);
                cancel.cancel();
            }
        });
        Self {
            destination: meta,
            writer,
            tap,
        }
    }

    pub(super) fn finish(self) -> Result<(), String> {
        drop(self.tap);
        let mut writer = self.writer.lock().unwrap_or_else(PoisonError::into_inner);
        std::mem::swap(self.destination, &mut writer.meta);
        match writer.failure.take() {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }
}
