# 0057 — Use Mentra's source path and committed turn charges

> Status: Accepted. Refines ADR-0023, ADR-0032, ADR-0054 and ADR-0055.

## Context

Mentra 0.39 keeps the active source path through compaction. Its working
messages can contain a summary and omit earlier exchanges. It also persists
a logical turn ID, provider reports and accepted tool reservations. A process
can exit after those commits but before the corresponding event reaches a
Basis observer. A continued turn's checkpoint includes its earlier attempts.

## Decision

Use the source path for transcript replay, assistant counts and identifying
a committed answer. Use working history for model context and context size.
Let the runtime decide whether a compaction snapshot can be written.

Keep the SDK's live observation scoped to one invocation. Expose Mentra's
non-consuming logical turn checkpoint for durable readers. The task driver
records its admission baseline and reconciles the current checkpoint before
recovery and before recording the result. Replace the contribution for the
same logical turn on each read. A new input must never inherit its predecessor's
charges. Inbox identities, remaining allowances and receipts belong to Basis.

## Consequences

The source path can grow beyond the active model context. Back up persisted
stores before upgrading. Mentra 0.39 can read legacy snapshots, but older
versions cannot resume a new working snapshot. Existing tasks without a
checkpoint retain their recorded totals. Unreported historical spend cannot
be recreated. A missing sample and a reported zero remain distinguishable.
