//! Reconcile one durable input against the recovered conversation (ADR-0055).
//! The attach lock makes the position sampled before submission meaningful.
//! A receipt can be published any number of times without resubmitting work.

use basis::{Bound, PreparedRun, runtime::Role};

use super::meter;
use crate::{
    data_dir::AgentPaths,
    inbox,
    state::{
        MAX_RESULT_BYTES, MessageReply, MessageState, TaskInput, TaskMeta, TurnCheckpoint,
        bounded_text, now_ms, save_meta,
    },
};

/// Only Submit sends a user message. Continue preserves the identity of
/// the interrupted input without appending anything to the conversation.
pub(super) enum Step {
    Submit(TaskInput),
    Continue(TaskInput),
    Answered(MessageReply),
    NoAnswer,
}

fn position(run: &PreparedRun) -> Option<String> {
    run.session().leaf().map(ToString::to_string)
}

/// Checkpoint before claiming the message in the inbox. If the process
/// exits between writes, claim() can take the same ID from either state.
pub(super) fn begin(
    paths: &AgentPaths,
    meta: &mut TaskMeta,
    run: &PreparedRun,
    input: &TaskInput,
    continuing: bool,
) -> Result<(), String> {
    meta.turn = Some(TurnCheckpoint::Driving {
        input: input.clone(),
        before: position(run),
        baseline: meter::admit(meta, run, continuing)?,
        continuing,
    });
    meta.updated_ms = now_ms();
    save_meta(paths, meta)
}

fn answer(result: String, stopped_by: Option<Bound>) -> MessageReply {
    let (result, result_truncated) = bounded_text(result, MAX_RESULT_BYTES);
    MessageReply {
        result,
        result_truncated,
        stopped_by,
    }
}

/// Commit before publishing: a reader that can see the reply can rely on
/// the task having already recorded its identity, result and total spend.
pub(super) fn complete(
    paths: &AgentPaths,
    meta: &mut TaskMeta,
    input: TaskInput,
    result: String,
    stopped_by: Option<Bound>,
) -> Result<Step, String> {
    let reply = answer(result, stopped_by);
    meta.turn = Some(TurnCheckpoint::Answered {
        input,
        reply: reply.clone(),
    });
    meta.updated_ms = now_ms();
    save_meta(paths, meta)?;
    publish(paths, meta)?;
    Ok(Step::Answered(reply))
}

/// Called even before checking cancellation or expiry: a previously
/// answered message keeps its own receipt if a later turn cannot start.
pub(super) fn publish(paths: &AgentPaths, meta: &TaskMeta) -> Result<(), String> {
    if let Some(TurnCheckpoint::Answered {
        input: TaskInput::Message(id),
        reply,
    }) = &meta.turn
    {
        inbox::finish(paths, id, reply)?;
    }
    Ok(())
}

pub(super) fn recover(
    paths: &AgentPaths,
    meta: &mut TaskMeta,
    run: &PreparedRun,
) -> Result<Step, String> {
    match &meta.turn {
        Some(TurnCheckpoint::Answered { reply, .. }) => Ok(Step::Answered(reply.clone())),
        Some(TurnCheckpoint::Driving {
            input,
            before,
            continuing,
            ..
        }) => {
            let moved = *before != position(run);
            if run.has_interrupted_turn() && (moved || *continuing) {
                return Ok(Step::Continue(input.clone()));
            }
            if !moved {
                // No committed work since admission, including a rollback to
                // an interrupted conversation inherited from a previous task.
                return Ok(Step::Submit(input.clone()));
            }
            // A changed leaf can also be a tool result at a graceful stop.
            // Only the final entry can answer this input.
            match run.source_history().next_back() {
                Some(message) if message.role == Role::Assistant => {
                    complete(paths, meta, input.clone(), message.text(), None)
                }
                _ => Ok(Step::NoAnswer),
            }
        }
        None => legacy(paths, meta, run),
    }
}

/// Pre-0055 tasks have only the initial answer count and the in-flight
/// marker. Keep their previous recovery policy until the next admission
/// installs a position. Never compare prompt or message bodies.
fn legacy(paths: &AgentPaths, meta: &TaskMeta, run: &PreparedRun) -> Result<Step, String> {
    if let Some(message) = inbox::load(paths)?
        .into_iter()
        .find(|m| m.state == MessageState::InFlight)
    {
        let input = TaskInput::Message(message.id);
        return Ok(if run.has_interrupted_turn() {
            Step::Continue(input)
        } else {
            Step::Submit(input)
        });
    }
    if run.answered_turns() <= meta.answered_before {
        Ok(Step::Submit(TaskInput::Prompt))
    } else if run.has_interrupted_turn() {
        Ok(Step::Continue(TaskInput::Prompt))
    } else {
        Ok(Step::Answered(answer(
            run.last_assistant_text().unwrap_or_default(),
            None,
        )))
    }
}
