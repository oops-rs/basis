# 0061 — A busy refusal says so

> Status: Accepted · 2026-12-23
> Refines [`0033-a-host-may-run-the-tasks-it-serves.md`](0033-a-host-may-run-the-tasks-it-serves.md)
> and [`0056-admission-and-conversation-order.md`](0056-admission-and-conversation-order.md).

## Context

A2A has no error for "not now". `basis-a2a` answers a message it is too busy to
take with `UnsupportedOperationError` (-32004), the code it also uses for things
it will never do. Only the message text told them apart, so a client advised its
user that sending again would fail when waiting was all it took.

## Decision

A busy refusal keeps its code, `reason` and `domain`, and adds one entry to the
`ErrorInfo` metadata, on JSON-RPC and HTTP+JSON alike:

```json
"metadata": {"basisReason": "AGENT_BUSY"}
```

It means: this message was not accepted, and the same message may be once an
earlier task settles. Three refusals carry it:

- the principal's live-task quota, unless that quota is zero;
- a context whose last task is still running;
- a host's `HostError::Busy`.

The workspace's task limit, the stream cap, closed workflows, a reply to a task
that is not asking and a subscription to a settled task do not carry it.

`HostError::Busy` is told to the caller in fixed words that name no context,
because a host may be full of other callers' work.

## Consequences

Clients that do not know the entry see the error they always saw. Clients that
do must treat an unmarked refusal as unsupported, which is also what an older
server sends. The entry promises neither when nor that a retry succeeds. JSON-RPC
metadata also holds the `timestamp` `a2a-lf` adds; HTTP+JSON has never sent one
and still does not.
