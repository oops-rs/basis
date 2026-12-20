# 0055 — A durable task checkpoints the identity of each input

> Status: Accepted. Refines ADR-0019, ADR-0022 and ADR-0032.
> [ADR-0057](0057-source-history-and-durable-accounting.md) updates the source of durable spend.

## Context

A conversation, task metadata and inbox live in separate files. The conversation
can already contain a committed answer when a driver exits before recording
the message reply. Counting assistant messages only distinguishes the initial
prompt from inherited history. Requeuing every in-flight message submits some
answered inputs again. A capped event journal cannot be the accounting ledger.

## Decision

The attach lock owns a single sequence of inputs. Before execution, persist
the prompt or message identity and the current conversation position. While
driving, checkpoint cumulative reported spend independently of presentation.
After execution, record the outcome and spend before publishing the correlated
reply. Publishing the same receipt twice must give the same answer.

On restart, reconcile an in-flight input against Mentra's recovered conversation.
An unchanged position can retry uncommitted work. An interrupted turn continues
without a second user message. A completed input repairs its receipt without a
model request. Use message IDs even when bodies are identical. Carry the task's
remaining allowance across all three cases and across attaches.

## Consequences

A finished model turn and a delivered inbox reply are different facts. A crash
during a metadata or inbox write leaves an older complete checkpoint to resume.
Older tasks lack a per-input position and need a compatibility path. Exact
reconstruction of usage that Mentra never delivered is outside this guarantee.
The task records observed spend. It cannot provide exactly-once execution for
external systems.
