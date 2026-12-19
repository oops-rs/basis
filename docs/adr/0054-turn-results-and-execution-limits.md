# 0054 — A turn reports execution independently of event delivery

> Status: Accepted. Refines ADR-0010, ADR-0014, ADR-0024 and ADR-0032.

## Context

A writer can close before the first model request, after a tool has executed,
or on the final event. Returning the same I/O error in all three cases makes
the host guess whether it can repeat the work. A pending approval can also
outlive the request it answers and prevent a completed turn from returning.
A model can complete a working turn with prose even when the host asked for a
typed value. A lossy presentation stream cannot settle any of these questions.

## Decision

- A refused header prevents execution. Once admitted, every ordinary, continued
  or typed turn returns its execution report even on a failed write. Report
  the first failed event and stream loss separately. Stop writing to a failed
  sink. The CLI owns the exit policy for its required JSONL output.
- Scope approval futures to the requesting turn. On completion or abandonment
  stop asking and drain only presentation events. A host that blocks a thread
  inside a synchronous callback still owns that thread.
- Use the same turn lifecycle for every result shape. Classify typed endings
  from this turn's committed messages, actual terminal attempts, validation
  decisions and typed failures. Keep the original runtime error available.
  The host decides whether prose is useful or a retry is appropriate.
- Limits named for a run cover that prepared conversation's calls. Single-call
  options can narrow them. Anchor a relative run deadline once. A shared
  BudgetPool still accounts across runs. The token limit stays soft within
  a model round. Identify exhaustion of the model request allowance alongside
  deadline, token and tool limits.
- A minted or resumed run retains the registrations needed by its session
  until it ends. Holding the entire workspace stays optional. Disposing a
  workspace with no live runs still releases its resources immediately.

## Consequences

Hosts inspect execution and delivery separately. Adding report fields affects
callers constructing literals. A new wire bound needs a schema revision.
Multi-turn hosts wanting a fresh allowance on each call use TurnOptions.
Runtime-wide accounting and tool admission continue to belong to Mentra.
Code Mode stays an optional Basis binding over the same dispatcher.
