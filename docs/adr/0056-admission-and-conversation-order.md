# 0056 — Scope task admission to the principal and the conversation

> Status: Accepted. Refines ADR-0030 and ADR-0033.

## Context

The prior service read the previous task before waiting for a single admission
lock. Two accepted follow-ups could both name the same predecessor. One slow
host start also delayed all other callers. Millisecond timestamps alone cannot
order two accepts that share a tick or span a clock adjustment.

## Decision

Serialize predecessor selection through durable insertion for a single
principal and context. Track in-progress admissions against the principal's
quota until their records become visible. Keep unrelated principals and
independent conversations free to start during host work. Use the same
ownership key as the index. Persist acceptance order within a conversation
and use a deterministic fallback for older records. Wall-clock timestamps
continue to describe time.

## Consequences

A concurrent follow-up sees its predecessor or the host's busy response.
Failed or abandoned admission releases its reservation. A host remains
responsible for handling its own unfinished work. The ordering guarantee
covers clones of one service, as does the service's in-memory index.
