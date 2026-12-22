# 0060 — A hosted task receives its initial messageId and publication outcome

> Status: Proposed · 2026-12-22
> Amends [`0033-a-host-may-run-the-tasks-it-serves.md`](0033-a-host-may-run-the-tasks-it-serves.md)
> and [`0048-a-hosted-task-knows-its-id-its-callers-chain-and-its-files.md`](0048-a-hosted-task-knows-its-id-its-callers-chain-and-its-files.md).
> Preserves [`0056-admission-and-conversation-order.md`](0056-admission-and-conversation-order.md).

## Context

Two-phase hosts that enforce idempotency and avoid irreversible side effects
before a task is durably visible in the A2A index hit two gaps in `basis-a2a`
0.30.0:

1. **Missing initial `messageId` on `HostedStart`.** `basis-a2a` already
   validates `!message.message_id.trim().is_empty()`, persists it in the A2A
   index (`Record::message_id`), and exposes `HostedReply::message_id` for
   follow-up replies, but `HostedStart` omitted it. Hosts needing a
   `(principal, message_id)` duplicate fence had to wrap `basis_a2a::router`
   in an outer HTTP middleware to buffer and double-parse JSON bodies and
   smuggle untrusted body fields into `Principal::attributes` — violating
   ADR-0048's boundary that `attributes` carry only authenticator-vouched
   claims and breaking direct `A2aService` callers.
2. **No publication or abort notification on `TaskHost`.** Because
   `TaskHost::start` returns the host's own id before `basis-a2a` writes the
   A2A index entry (`Reservation::publish`), there is an irreducible window
   between `start` returning `Ok(id)` and durable index publication:
   - If index persistence fails or the request future is canceled before
     publication (e.g. during `TaskHost::workflows().await`), `basis-a2a`
     released its own admission reservation without notifying the host.
     Two-phase hosts could not release capacity immediately and had to guess
     with a wall-clock timeout watchdog (causing both temporary capacity
     starvation and false-positive kills under I/O or scheduler stalls).
   - If a client disconnected during post-publish `store_push_config().await`,
     `A2aService::drive` could be skipped for an already-published task.
   - Hosts had to overload `TaskHost::settled` — a read-only waiter called by
     drivers, streams, and restart recovery — as a one-shot launch trigger.

## Decision

Keep the A2A protocol and `TaskHost` generic with zero caller-specific fields
or new protocol extensions, and close both gaps with strictly
backwards-compatible additions:

1. **`HostedStart::message_id: String`.** `HostedStart` (already
   `#[non_exhaustive]`) exposes the validated initial A2A `messageId`
   consistently across HTTP+JSON, JSON-RPC, and direct `A2aService` calls.
   Identity (`principal`, authenticator-vouched `attributes`, `workflows`),
   routing (`context_id`, `continues`, `metadata`), and caller deduplication
   (`(principal, message_id)`) remain strictly separate.
2. **`TaskHost::published(&self, id: &str) -> BoxFuture<'_, ()>`** (default
   no-op). Called **at most once**, in the accepting process, immediately
   after durable index publication succeeds — strictly before `drive()` /
   `settled()` and before `SendMessage` / `SendStreamingMessage` returns.
   Never called on `A2aService::open` restart recovery (`resume_unsettled`)
   or on `SubscribeToTask`.
3. **`TaskHost::aborted(&self, id: &str) -> BoxFuture<'_, ()>`** (default
   no-op). Called **at most once**, mutually exclusive with `published`, when
   `start` returned `Ok(id)` but the server did not publish the task into the
   A2A index:
   - On index persistence failure: awaited synchronously before releasing the
     context predecessor lock and admission reservation and before returning
     `INTERNAL_ERROR` to the caller, so host capacity is already free for the
     next request.
   - On pre-publish request cancellation (e.g. client disconnect during
     `TaskHost::workflows().await`): triggered asynchronously from a RAII
     drop guard on `A2aService::accept`.
4. **Cancel-safe post-publish finalization, publication gate & initial directory sync.**
   Once `Reservation::publish` succeeds, `A2aService::accept` disarms the
   abort guard immediately and runs `store_push_config` (when configured),
   `host.published`, and `self.drive` inside a detached-safe task guarded by
   a per-task publication gate and awaited by `accept`, so a client
   disconnect after publication can never strand a published task un-notified
   or undriven, and concurrent `SubscribeToTask`, `CancelTask`, workflow
   withdrawal, and `A2aService::shutdown` wait for finalization to complete
   (with `shutdown` atomically blocking post-shutdown driver creation and
   draining in-flight `published` / `aborted` callbacks).
5. **Coalesced initial directory sync and per-record update locking.**
   `Index::persist` performs a file `sync_all` before atomic `rename(2)` and,
   on initial record creation (`Reservation::publish`), coordinates Unix
   directory `sync_all` through an epoch-based group committer (`DirSyncer`):
   each publisher receives a post-rename epoch and waits until a fresh
   `File::open(dir)?.sync_all()` that started strictly *after* its own rename
   has finished. Single-publisher traffic pays zero coalescing wait, while
   concurrent publishes amortize into a shared directory flush without
   reducing per-ack durability. Subsequent in-place updates (`reached`,
   `finish`, `withdraw`) serialize via striped per-record locks so disk I/O
   runs outside the global index map mutex, and `watch_status` waits one
   `POLL` interval before background-stamping intermediate status so fast
   unobserved tasks avoid a redundant pre-`finish` `sync_all`.

## Side-Effect, Crash, and Power-Loss Boundary

- **Idempotent / reversible zone (`start`):** A two-phase host persists
  prepared metadata and its `(principal, message_id)` duplicate fence without
  performing irreversible external side effects.
- **Irreversible zone (`published` onward):** Irreversible execution starts
  only in `published(id)`. `settled(id)` remains a pure idempotent waiter.
- **Process crash (`SIGKILL` / abort) vs. power loss:**
  - *Process crash:* Guaranteed once the temp file is synced and atomically
    renamed into `tasks/<id>.json` in the OS filesystem namespace. If the
    process dies *before* `rename(2)`, `<id>.json` does not exist and no
    in-process callback can run; on restart the host reconciles unfinished
    prepared records to failed without replaying unknown side effects, keeping
    its `(principal, message_id)` duplicate fence. If the process dies *after*
    `rename(2)`, `Index::open` reloads `<id>.json` and `A2aService::open`
    awaits `settled` without re-invoking `start`, `published`, or `aborted`.
  - *Power loss / kernel panic:* Guaranteed when both the file `sync_all()`
    (before `rename(2)`) and the coalesced parent-directory `sync_all()`
    (started after `rename(2)`, completed before `Reservation::publish`
    returns and before `published(id)` runs) succeed. If opening or syncing
    the directory fails *after* `rename(2)` already made `<id>.json` visible,
    the error is logged rather than rolling back to `aborted` (which would
    contradict on-disk state across a process restart), and the group
    committer does not advance its durable epoch.

## Consequences

- **Backwards compatibility:** Zero breaking changes. `HostedStart` is
  `#[non_exhaustive]` and both new `TaskHost` methods have no-op defaults.
  Existing eager `TaskHost` implementations (Nous, Tiamat) and the default
  `basis-tasks` backend compile and behave unchanged. Ships as a
  semver-compatible patch release (recommended `0.30.1`).
- **Host simplification:** Two-phase hosts remove outer HTTP body-capture
  middlewares, double JSON parsing, `Principal::attributes` overloading,
  wall-clock publication watchdogs, and launch side effects inside
  `TaskHost::settled`.
