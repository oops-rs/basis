# 0058. Use a single model contract and read conversations directly

## Context

An embedded host may implement its own model and tools. Opening a session
list needs only a store and a workspace identity. In Basis 0.28 even a
list constructed a runtime with a placeholder OpenAI credential. A host
instance was kept in a closure so that the builder could choose between
two provider traits. Turning off MCP removed discovery while its client
stayed linked.

A host can enable SQLite for its own use through another Mentra dependency.
Cargo then combines features. Selecting Mentra's default backend could make
Basis write a SQLite database into the directory its own readers expected
to contain a file store.

## Decision

Basis 0.29 uses Mentra 0.40. The six existing crates retain their roles.
A host supplies a `Provider` through `with_provider_instance`. The same call
accepts a configured adapter, an owned instance or a shared handle. A host
instance bypasses credential lookup. Conflicting explicit settings still
fail at build time. A single endpoint and every member of a gateway ring
use the same adapter construction. Lookup uses the registered descriptor.

The SDK defaults enable model HTTP adapters, split file tools, MCP and A2A.
Each has its own Cargo feature. WebSocket, Zstd compression and Code Mode
are opt-in. A host-only build requires an explicit provider and leaves the
file tool profile empty. Custom tools retain workspace access checks.
The CLI continues to use the full default SDK.

Basis explicitly selects Mentra's file store for every durable history
root. Archive and remote conversation paths derive from that store.
Ephemeral history selects volatile storage. Session listing and both turn
accounting lookups borrow the store's reader. Inspection requires no model,
lease, recovery or file creation.

Forgetting claims the conversation through Mentra's deletion operation.
A live writer blocks deletion before Basis removes any associated rules or
records of remote work. After release, deletion also removes the wider
rules authored by this conversation. A caller can repeat a partially
completed cleanup. The legacy workspace database guard from ADR 0023
continues to apply.

## Consequences

Use `with_provider_instance` in place of `with_registered_provider`.
An embedder previously using `default-features = false` can preserve the
old model and file surfaces by enabling `http-providers` and
`builtin-files`. Enable `responses-zstd` when requesting compressed bodies.

Model attempts include compaction and retry calls. Durable turn accounting
remains a replacement snapshot. The task layer owns receipts and cumulative
limits. The run event format stays at schema 4. Interrupted work with
external effects requires reconciliation before continuation.

The SDK checks exercise a host provider, both remote clients separately,
the endpoint and editor configuration, and the full workspace. Store tests
cover empty reads, a live writer, identical inputs with distinct turn IDs
and deletion after release.
