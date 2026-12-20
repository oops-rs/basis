//! Task total = spend before admission + this turn’s checkpoint (ADR-0057).
//! One admission can outlive multiple processes. Mentra persists charges
//! before notifying observers. The driver never adds events to that total.

use basis::{PreparedRun, RunSpend, TurnAccounting};

use crate::{
    data_dir::DataDir,
    state::{TaskMeta, TurnBaseline, TurnCheckpoint},
};

fn baseline(meta: &TaskMeta) -> Option<&TurnBaseline> {
    match &meta.turn {
        Some(TurnCheckpoint::Driving { baseline, .. }) => baseline.as_ref(),
        _ => None,
    }
}

pub(super) fn admit(
    meta: &TaskMeta,
    run: &PreparedRun,
    continuing: bool,
) -> Result<Option<TurnBaseline>, String> {
    if continuing {
        return Ok(baseline(meta).cloned());
    }
    let preceding = run
        .turn_accounting()
        .map_err(|e| e.to_string())?
        .map(|c| c.turn_id);
    Ok(Some(TurnBaseline {
        preceding,
        spent: meta.spend(),
    }))
}

/// Until the runtime selects a new turn, the head can still belong to
/// another task on this conversation. Keep any previously saved spend.
fn reconcile(meta: &mut TaskMeta, current: Option<&TurnAccounting>) {
    if let (Some(base), Some(current)) = (baseline(meta), current)
        && Some(&current.turn_id) != base.preceding.as_ref()
    {
        replace(meta, base.spent.plus(RunSpend::from(current)));
    }
}

fn replace(meta: &mut TaskMeta, total: RunSpend) {
    meta.usage = total.usage;
    meta.tool_calls = total.tool_calls;
}

/// Under the conversation lock. The caller saves the reconciled values
/// together with its next decision, even when it settles without a model.
pub(super) fn restore(data: &DataDir, key: &str, meta: &mut TaskMeta) -> Result<(), String> {
    if baseline(meta).is_some() {
        let current = basis::store::latest_turn_accounting_in(&data.store_dir(key), &meta.agent_id)
            .map_err(|e| e.to_string())?;
        reconcile(meta, current.as_ref());
    }
    Ok(())
}

pub(super) fn finish(meta: &mut TaskMeta, run: &PreparedRun) -> Result<(), String> {
    if baseline(meta).is_some() {
        let current = run.turn_accounting().map_err(|e| e.to_string())?;
        reconcile(meta, current.as_ref());
    } else {
        // Only a legacy interrupted input can lack a baseline. Its
        // continuation is always the first call on a newly resumed run.
        replace(meta, meta.spend().plus(run.spend()));
    }
    Ok(())
}
