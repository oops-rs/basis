//! The tap accumulates charges in memory. The attach driver alone writes
//! task metadata on its blocking thread. Watching a cumulative snapshot
//! allows multiple charges to share one write without losing a sample.

use basis::{AgentEventTapGuard, PreparedRun, RunSpend};
use tokio::sync::watch;

use crate::{
    data_dir::AgentPaths,
    state::{TaskMeta, now_ms, save_meta},
};

pub(super) struct Meter {
    latest: watch::Receiver<RunSpend>,
    tap: AgentEventTapGuard,
}

impl Meter {
    pub(super) fn start(run: &PreparedRun, baseline: RunSpend) -> Self {
        let (charges, latest) = watch::channel(baseline);
        let tap = run.register_agent_event_tap(move |event| {
            if let Some(charge) = RunSpend::charge(event) {
                charges.send_modify(|total| *total = total.plus(charge));
            }
        });
        Self { latest, tap }
    }

    /// All exits, including host stop and deadline, flush after unregistering
    /// the tap. Never hold a watch borrow across a filesystem operation.
    pub(super) async fn drive<F: Future>(
        mut self,
        paths: &AgentPaths,
        meta: &mut TaskMeta,
        turn: F,
    ) -> Result<F::Output, String> {
        tokio::pin!(turn);
        let result = loop {
            tokio::select! {
                biased;
                Ok(()) = self.latest.changed() => checkpoint(&mut self.latest, paths, meta)?,
                result = &mut turn => break result,
            }
        };
        drop(self.tap);
        checkpoint(&mut self.latest, paths, meta)?;
        Ok(result)
    }
}

fn checkpoint(
    latest: &mut watch::Receiver<RunSpend>,
    paths: &AgentPaths,
    meta: &mut TaskMeta,
) -> Result<(), String> {
    let spent = *latest.borrow_and_update();
    if spent != meta.spend() {
        meta.usage = spent.usage;
        meta.tool_calls = spent.tool_calls;
        meta.updated_ms = now_ms();
        save_meta(paths, meta)?;
    }
    Ok(())
}
