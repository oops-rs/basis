# Changelog

All six crates — `basis`, `basis-host`, `basis-tasks`, `basis-acp`,
`basis-a2a` and `basis-cli` — share one version. Decisions behind each entry
live in `docs/adr/`; this file says what changed for someone upgrading.
Releases before 0.15.0 are described by their tags and ADRs only.

## 0.31.0 — 2026-12-23

**Mentra moves to 0.41.0**, and mentra-provider stays at 0.12.0. Basis's own
API and behavior are unchanged. Rust 1.95 and JSONL schema 4 remain supported.

- A host that names `mentra` itself must raise it to 0.41 in the same change.
  Basis's public API is made of mentra's types, so two mentra versions in one
  build do not fit together: the compiler reports a trait such as
  `ExecutableTool` as not satisfied and notes "multiple different versions of
  crate `mentra`". Basis 0.30.2 fails that way beside mentra 0.41.
- `cargo tree -i mentra` should name one version.
- Mentra 0.41 adds `A2aRpcError::AgentBusy`, read from the `basisReason` marker
  basis-a2a has sent since 0.30.2, and makes that enum `#[non_exhaustive]`. See
  its [changelog](https://github.com/oops-rs/mentra/blob/v0.41.0/CHANGELOG.md).

## 0.30.2 — 2026-12-23

A security fix for `code-mode`, and one addition to `basis-a2a`. Mentra stays
at 0.40.0 and mentra-provider at 0.12.0. Rust 1.95 and JSONL schema 4 remain
supported.

- **Upgrade if you enable `code-mode`.** `rquickjs` moves from 0.14 to 0.15 for
  [RUSTSEC-2026-0709](https://rustsec.org/advisories/RUSTSEC-2026-0709): the
  older engine has use-after-free and buffer overflow bugs that ordinary
  JavaScript can reach, and `code-mode` runs model-written JavaScript in the
  host process. The feature is off by default in the SDK. An exception thrown
  by a queued job (`queueMicrotask`) now fails the script with that error; it
  was only printed before.
- **`basis-a2a` says when a refusal is only "busy".** A message refused for the
  live-task quota, for a context still working on its last task, or by a host's
  `HostError::Busy` now carries `basisReason: AGENT_BUSY` in its `ErrorInfo`
  metadata, on JSON-RPC and HTTP+JSON. The same message may be accepted once an
  earlier task settles. The code (`-32004`), `reason` and `domain` are
  unchanged, and refusals that waiting does not cure are not marked.
- **`HostError::Busy` reads differently to callers:** "the agent is busy; send
  again once an earlier task settles". The old text blamed the caller's own
  context, which was wrong when the host was full of other callers' work. A
  client that matched that text should read `basisReason`.

See [ADR 0061](https://github.com/oops-rs/basis/blob/v0.30.2/docs/adr/0061-a-busy-refusal-says-so.md).

## 0.30.1 — 2026-12-22

Additive. Mentra stays at 0.40.0 and mentra-provider at 0.12.0. Rust 1.95 and
JSONL schema 4 remain supported.

- **`basis-a2a` hosted lifecycle (`HostedStart::message_id` and `TaskHost::{published, aborted}`):**
  - `HostedStart` (already `#[non_exhaustive]`) now carries the validated
    initial A2A `messageId` consistently across HTTP+JSON, JSON-RPC, and direct
    `A2aService` calls, keeping identity (`principal`, `attributes`,
    `workflows`), routing (`context_id`, `continues`, `metadata`), and
    deduplication (`(principal, message_id)`) strictly separate.
  - `TaskHost` gains default no-op hooks `published(&self, id: &str)` and
    `aborted(&self, id: &str)` (mutually exclusive, at most once in the
    accepting process; never invoked on `A2aService::open` restart recovery or
    `SubscribeToTask`). Two-phase hosts can prepare in `start`, launch
    irreversible work in `published`, release capacity immediately in `aborted`
    on index persistence failure or pre-publish cancellation, and keep
    `settled` a pure read-only waiter.
  - Post-publish finalization (`store_push_config`, `published`, and `drive`)
    is cancel-safe and serialized behind a per-task publication gate so
    `SubscribeToTask`, `CancelTask`, workflow withdrawal, and
    `A2aService::shutdown` observe finalized state and drain in-flight
    `published`/`aborted` callbacks cleanly.
  - Index persistence coalesces concurrent Unix directory `sync_all()` calls on
    initial publish via an epoch-based group committer without weakening
    per-publish durability, moves in-place `Index::update` disk I/O outside the
    global index lock via striped per-record locks, tracks unsettled tasks per
    principal for O(live) admission checks, and defers background `watch_status`
    by one `POLL` interval so fast tasks avoid a redundant pre-`finish` sync.

See [ADR 0060](https://github.com/oops-rs/basis/blob/v0.30.1/docs/adr/0060-hosted-task-message-id-and-publication-lifecycle.md)
and the [two-phase hosted example](https://github.com/oops-rs/basis/blob/v0.30.1/basis-a2a/examples/two_phase_hosted.rs).

## 0.30.0 — 2026-12-21

**Bundled file tools, MCP and outbound A2A are now opt-in for `basis-a2a`.**
A plain dependency serves a workspace or a host's own `TaskHost`. Incoming
hop limits, deadlines and file exchange still work.

To keep the 0.29 server capabilities, select all three features.

```toml
[dependencies]
basis-a2a = { version = "0.30.0", features = ["builtin-files", "mcp", "a2a-client"] }
```

- `basis-tasks` enables these three features by default. Disable defaults
  to keep only the model HTTP binding for workspace tasks.
- `basis-host` with defaults disabled provides approval policy, live session
  control and timestamps. Enable `configured-source` for `SessionSource`,
  `ConfiguredSource`, `SessionTemplate` and `Discovery`. The default host
  kit still includes these and the bundled file tools.
- The default SDK, ACP adapter and CLI keep their previous capabilities.
  Mentra stays at 0.40.0 and mentra-provider at 0.12.0. Rust 1.95 and
  JSONL schema 4 remain supported.

See [ADR 0059](https://github.com/oops-rs/basis/blob/v0.30.0/docs/adr/0059-adapters-select-sdk-features.md)
and the [embedding guide](https://github.com/oops-rs/basis/blob/v0.30.0/docs/embedding.md#adapter-features).

## 0.29.0 — 2026-12-21

All six packages now use Mentra 0.40.0 and mentra-provider 0.12.0.
The minimum Rust version remains 1.95. The event format stays at schema 4.

### Host migration

- Call `RuntimeBuilder::with_provider_instance` for a host provider, a
  customized adapter or a provider session scope. It replaces
  `with_registered_provider`. Each runtime registers one model source.
  Single endpoints and gateway members use the same adapter setup.
- The default SDK includes `http-providers`, `builtin-files`, `mcp` and
  `a2a`. Disabling defaults now supports a host-supplied model and tools
  without an HTTP client or bundled editors. For the previous SDK
  configuration without MCP or A2A, enable `http-providers,builtin-files`.
  Enable `responses-zstd` if you select compressed request bodies.
  `responses-websocket` and `code-mode` remain opt-in.
- A model budget includes retry attempts, summary passes and post-compaction
  requests. A failed turn with non-replayable effects keeps the committed
  history. Reconcile unknown effects before continuing interrupted work.

### History and accounting

Listing conversations and reading cumulative turn checkpoints no longer
construct a runtime or create a missing directory. Basis explicitly selects
file storage even if another dependency enables Mentra's SQLite backend.
The legacy database guard remains in effect. Stop older writers and back
up stores before upgrading.

Forgetting a live conversation returns a lease error. Release the writer and
its background work before retrying. The ordinary cleanup still removes
rules and remote conversation records authored by that session.

See [ADR 0058](https://github.com/oops-rs/basis/blob/v0.29.0/docs/adr/0058-provider-and-store-boundaries.md)
and the [embedding guide](https://github.com/oops-rs/basis/blob/v0.29.0/docs/embedding.md).

## 0.28.0 — 2026-12-21

Requires Mentra 0.39.0. The lockfile keeps mentra-provider 0.11.1.
The SDK and event format have compatibility changes.

**Back up the complete Basis data directory and any custom session stores
before upgrading.** Finish active work before switching writers. The new
runtime reads old snapshots. After it saves a working snapshot, older
binaries require the backup to resume. Earlier usage and previously
discarded messages cannot be reconstructed.

- Compaction preserves the source conversation. Use
  `PreparedRun::source_history()` for original messages and `history()` for
  model context. ACP replay and task recovery follow the source conversation.
  Volatile sessions no longer create transcript snapshots on disk.
- `PreparedRun::turn_accounting()` and the `basis::store` accounting readers
  expose Mentra's cumulative usage and tool reservations for a logical
  turn. Keep its `TurnId` for later reads. Each snapshot replaces the last
  reading for that turn, including across a restart.
- JSONL schema **4** adds `model_budget` to `stopped_by`. Strict decoders
  should handle this value before accepting the new version.
- `RunSpec` limits now cover all calls on one `PreparedRun`. For a fresh
  allowance per turn, move those settings to `TurnOptions`. A turn can
  narrow the same pool. A different counter is refused. Zero token
  allowance refuses the input before admission.
- `RunReport` adds `delivery`, `output_status` and `tool_calls`. Update
  struct literals accordingly. After admission, sink failures are returned
  in the report. Awaiting an approval ends with its turn. Both typed APIs
  distinguish a final prose answer from a rejected or missing value.
- Live runs retain their workspace registrations. Drop the runs as well as
  the workspace before reusing a native tool name on the same runtime.
- Tasks checkpoint input identity and reconcile committed charges even
  after an exit before event delivery. Old active tasks lack a per-input
  checkpoint until their next admission.
- A2A records gain a per-context sequence. Follow-ups serialize within one
  context while starts reserve quota by principal.
- Code Mode returns each batch of tool results together. Calls started
  by parallel promise continuations can now stay in the same next batch
  regardless of thread scheduling.
- [Explicit host example](basis/examples/explicit_host.rs) runs offline.

## 0.27.7 — 2026-12-18

Additive. Requires Mentra 0.38.3.

- `ChildSpec` can now override a delegated child's reasoning without changing
  its parent or other provider request options:
  `ChildSpec::with_effort(Effort)` sets an effort level directly, and
  `ChildSpec::with_reasoning(Option<ReasoningOptions>)` sets full reasoning
  options (`Some(...)`) or clears the parent's reasoning to the provider's
  default (`None`). Leaving both unset still inherits the parent's reasoning
  unchanged.
- When a child policy overrides reasoning, the `spawn` approval preview
  includes `child.reasoning` (the serialized `ReasoningOptions` object when
  set, or `"cleared"` when cleared); inheriting children still omit the `child`
  key.

## 0.27.6 — 2026-12-09

Fix. Requires Mentra 0.38.2.

- A Code Mode run no longer fails with an HTTP 400 after automatic
  compaction. When compaction ran after a script's child tool calls, Mentra
  0.38.1 could keep the `code` call's result and drop the assistant call it
  answers, and chat/completions rejected the next request. Mentra 0.38.2
  keeps the pair together, and `tests/code_mode_compaction.rs` checks every
  provider request for paired tool-call IDs across that case.
- `serde_json` moves to 1.0.157 for RUSTSEC-2026-0649, -0650 and -0659, and
  the lockfile leaves the yanked `serde` 1.0.229 and `pin-project-lite`
  0.2.17.

## 0.27.5 — 2026-11-24

Fix. Requires Mentra 0.38.1.

- A task's `status.timestamp` is when it reached that status, the same in
  `GetTask`, `ListTasks`, stream status events and push. `WORKING` says when
  the work began or resumed, and `INPUT_REQUIRED` says when the task began
  waiting on its caller; a reply followed by another question is a new wait
  with a new time. Before, a running task's status carried the time it was
  accepted, and push stamped the time it noticed the change. The server
  records each status when it is reached, whether or not anyone is looking.
  A settled task keeps the time it settled (0.27.4). `ListTasks`'
  `statusTimestampAfter` and its order follow the same times. Progress notes
  in a stream still carry the moment of the note.

## 0.27.4 — 2026-11-24

Fix. Requires Mentra 0.38.1.

- The last status event of a `SubscribeToTask` or `SendStreamingMessage`
  stream (`COMPLETED`, `FAILED`, `CANCELED`) carries the time the task
  settled, the same instant `GetTask` reports. Before, it carried the time
  the task was accepted, because the stream reused the record it read when it
  opened. Tasks run on `basis-tasks` and tasks run by a host had the same
  bug.

## 0.27.3 — 2026-11-23

Additive. Requires Mentra 0.38.1.

- Agents started through `spawn` from a run with Code Mode get `code` too,
  with that run's script time, and so do their own children. Each child's
  roster decides whether it is offered: a child that inherits its parent's
  roster sees it, a `ToolRoster::only` override sees it when it names
  `code`, and `ToolRoster::hide(["code"])` opts a child out. A child's script
  composes the child's own tools under the same approver
  ([ADR-0051](docs/adr/0051-a-run-may-compose-its-tools-in-javascript.md)).
- A background ask that goes to a side conversation now says first that the
  agent was busy and that the handle is `<agent>#<n>`, so a model waits on
  the right name.
- The lockfile takes `url` 2.5.9 for RUSTSEC-2026-0592 (a stack overflow in
  `Url::origin()` on nested `blob:` URLs), which `cargo install --locked
  basis-cli` builds with.

## 0.27.2 — 2026-11-20

Additive. Requires Mentra 0.38.1.

- A task for a remote agent that is still working on one this agent started
  in the background goes to a side conversation with it: a fresh
  conversation under its own handle, `<agent>#2`, `<agent>#3`, …, so one
  agent can be asked several independent questions at once. Before, a second
  background ask replaced the first one's handle and its answer was lost,
  and asks made in quick succession all went into one conversation
  ([ADR-0053](docs/adr/0053-a-busy-remote-agent-is-asked-in-a-side-conversation.md)).
- `@<agent>#<n> <text>` continues side conversation *n*, and `@<agent>#<n>`
  alone or `wait: ["<agent>#<n>"]` collects it. A side conversation still
  working takes no second task. Side conversations are kept in memory only.
- `Spawn::side()` reports the `#<n>`; `Spawn::target()` and the preview's
  `target` stay the bare agent name, so approval rules match as before.

## 0.27.1 — 2026-11-19

Additive. Requires Mentra 0.38.1.

- Code Mode's 120-second limit counts only the script's own time. Time inside
  a child tool call no longer counts, so a script can await a slow tool or a
  delegation for as long as the run allows, and the limit can no longer cancel
  a call in progress
  ([ADR-0051](docs/adr/0051-a-run-may-compose-its-tools-in-javascript.md)).
- `RunProfile::with_code_script_time` sets that limit for one run.
- Calls a Code Mode script starts together, as with `Promise.all`, run as the
  calls of one model response do. Read-only tools run in parallel. Other
  tools, blocking `spawn` included, still run one at a time.
- A `SKILL.md` whose frontmatter nests a block such as `metadata:`, or writes
  a field as a block scalar such as `description: >`, loads. One such file
  used to fail every run that reached its directory.

## 0.27.0 — 2026-11-19

Requires Mentra 0.38.0 and mentra-provider 0.11.0.

- **Breaking Rust API change.** The re-exported `ModelInfo::created_at` field
  now uses `Option<jiff::Timestamp>`. Existing model metadata and OAuth token
  timestamps remain readable within Jiff's supported range. Instants outside
  that range return a decode error.
- Automatic compaction estimates images at 1,600 tokens each. When the
  retained turn alone exceeds the threshold, the runtime waits for more
  history to accumulate before compacting again. This release includes the
  fixes from mentra 0.36.2 and 0.36.3.
- The A2A server accepts request bodies up to 32 MiB, matching the dial
  gateway ([ADR-0052](docs/adr/0052-a-served-agent-accepts-32-mib.md)).

## 0.26.0 — 2026-11-19

Adds opt-in Code Mode to the Rust SDK. Requires Mentra 0.37.0.

- Enable the `code-mode` Cargo feature and call `RunProfile::with_code_mode()`
  on a new or resumed run to offer the `code` tool. Default builds omit the
  JavaScript engine.
- A script can call the run's built-in, native, declared subprocess and MCP
  tools with `await tools[name](args)`. Each child uses the active turn's
  approvals, hooks, budget and cancellation. Intermediate results stay in the
  script, which returns a value for the model to read.

See [Code Mode for one run](docs/embedding.md#code-mode-for-one-run) for an example.

The A2A dependency graph still includes `chrono`, which RustSec classifies as
unmaintained. This release carries the existing advisory. The protocol-crate
migration is tracked in [a2a-rs#562](https://github.com/a2aproject/a2a-rs/pull/562).
See [RUSTSEC-2026-0543](https://rustsec.org/advisories/RUSTSEC-2026-0543.html).

## 0.25.1 — 2026-11-16

Additive. Requires Mentra 0.36.1.

### A child policy can give a child more rounds

- `ChildSpec::with_max_rounds` replaces the thirty model rounds mentra lets
  a delegated child take. A child that reaches its limit fails and hands its
  parent nothing, so a host whose children read a lot — a code reviewer
  going through a large change file by file — raises it for those children.
  The parent's deadline, cancellation and shared token budget still bind
  the child. The approver's preview shows it as `child.max_rounds`.

## 0.25.0 — 2026-11-12

Breaking: requires Mentra 0.36.0. `OpenError` gains `NoWorkflows`,
`WorkflowId` and `SkillsBesideWorkflows`, so an exhaustive match needs
updating. A child-policy roster override no longer reaches past an
allow-listed parent's list.

### A run's tools and skills may be restated when its conversation resumes

- `RunProfile::with_skill_roster` (`SkillRoster::All`, `SkillRoster::only`)
  limits which of the workspace's skills the model is told about and may
  load. An empty list also takes `load_skill` off the model's tools.
- `Workspace::resume` no longer refuses a profile that states a tool roster.
  The rosters a resumed run states replace the ones the conversation's first
  run stored, in one persisted write made before anything else. A run that
  states none keeps the conversation's own, as before.
- `basis_tasks::RunSpec::with_tool_roster` and `with_skill_roster` record a
  task's rosters in its run options. Any process that attaches builds the
  run with them, and a task that continues a conversation replaces the
  rosters that conversation last ran with.
- `ToolRoster` and `SkillRoster` serialize as the constructor that made them
  (`{"hide": [...]}`, `{"only": [...]}`, `"all"`).
- A `ChildSpec` roster override under an allow-listed parent keeps only the
  names both lists hold; a `hide` override narrows the parent's list. It
  used to restore the parent's hidden names only.

### A served agent may be held to workflows (ADR-0050)

- `ServeConfig::with_workflows(Workflows)` maps each card skill to the tools
  and skills behind it. The card's `skills[]` and one declared extension
  (`Workflows::declaring(uri)`) come from it.
- `Principal::with_workflows` carries the workflows an authenticator verified
  for one request. A server with workflows refuses a principal that carries
  none, and one allowed none of the card's.
- Each `basis-tasks` run is built with only the allowed workflows' tools and
  skills, on a conversation's first message and on every later one. When
  some are closed, the model is told which and whom to ask
  (`Workflows::with_contact`).
- `HostedStart::workflows` hands a host the allowed set;
  `TaskHost::workflows` (default: none) lets a host with fixed dispatch name
  the fewer it runs.
- A task is bound to the workflows it was built with. A `GetTask` or a
  reply whose token lacks one of them stops it: the run is cancelled and the
  task is `FAILED` with a reason naming the workflow. A token carrying the
  set the task started with always passes, `CancelTask` is never judged
  against workflows, and a narrower set on any other request withdraws
  nothing. A settled task is unchanged.
- A server without workflows is unchanged.

## 0.24.2 — 2026-11-09

- Require Mentra 0.34.6 and mentra-provider 0.9.11. MCP stdio write deadlines
  cover sending requests, and concurrent Streamable HTTP calls share a
  session renewal. Background tasks get fresh IDs after restart.
- Includes the live Agent Card description update from basis-a2a 0.24.1
  (ADR-0049). All six crates share a version again.

## 0.24.0 — 2026-11-06

### A hosted task knows its id, its caller's attributes and its own files

- `HostedStart::task_id` is the A2A id callers see, minted before
  `TaskHost::start` (ADR-0048).
- `Principal::with_attribute` lets an authenticator vouch for more than a
  name, such as a gateway-signed call chain; a hosted task reads it in
  `HostedStart::attributes`. Ownership stays by name.
- `TaskHost::artifacts` (default: none) serves a host's own named artifacts
  after `result`, in any state. The id `result` is reserved.

## 0.23.0 — 2026-10-28

Breaking: `ProviderError` gains `RequestFieldsWithoutBaseUrl` and
`GatewayRequestFieldConflict`. An exhaustive match needs updating.

### A request may carry fields basis does not model

- `RuntimeBuilder::with_request_fields` adds top-level JSON fields to every
  request body sent to a base URL or to every gateway ring member, on either
  wire: a gateway's or vendor's parameter basis does not model, such as
  LiteLLM's `extra_body` (ADR-0047).
- `GatewayMember::with_request_fields`, and `request_fields` on a member in
  `gateways` / `BASIS_GATEWAYS`, add a single gateway's own fields. A field
  the runtime and a member both name is refused at `build`.
- Fields only add: a request on which mentra already set one of them (such
  as `reasoning` beside an `Effort`) fails, naming the field. Request fields
  beside a host's own provider instance, or for a preset with no base URL,
  are refused at `build` rather than dropped.
- Require Mentra 0.34.3 and mentra-provider 0.9.8, which carry the
  provider-level request fields.

### Gemini and xAI

- Require Mentra 0.34.2 and mentra-provider 0.9.7. The coding tools'
  parameter schemas are plain objects at the root, so Gemini and xAI no
  longer refuse every run that offers them ("`edit` functionDeclaration
  parameters schema should be of type OBJECT"; "tool parameter root must be an
  object type"). The Responses wire accepts reasoning events without
  `summary_index`, which LiteLLM omits for Gemini. Hosts on 0.22.2 can pick
  both fixes up with `cargo update -p mentra -p mentra-provider`.

## 0.22.2 — 2026-10-27

- `cargo install basis-cli` now uses the same size-oriented release profile as
  workspace builds: symbol stripping, `opt-level = "s"`, LTO, and one codegen
  unit. The profile is retained in the published CLI manifest; CI inspects the
  generated crate archive to reject missing or drifting settings.
- Require Mentra 0.34.1: shell scheduling reads its fixed execution category
  without rebuilding the tool's JSON schema. Scheduling classification,
  approval previews, and command execution are unchanged. This upstream patch
  also includes additive owned `ToolProgress` handles for work that outlives a
  tool call.
- Adopt mentra-provider 0.9.6 and resolve Tokio 1.53.3, zstd 0.14.3,
  zstd-safe 8.2.0, and zstd-sys 2.1.2 in the release lockfile, addressing
  RUSTSEC-2026-0386, RUSTSEC-2026-0391, RUSTSEC-2026-0398,
  RUSTSEC-2026-0403, and RUSTSEC-2026-0410.
- Retain the existing feature selection and panic unwinding. Applications
  embedding the Basis SDK still use their own root release profiles and must
  resolve the patched dependencies in their own lockfiles; upgrading Basis
  does not change their build settings.

## 0.22.1 — 2026-10-22

- `basis-tasks::Tasks::with_gateway_ring_observer` observes the ring of
  every task the process drives, including children settled with a parent.
  `basis-a2a::ServeConfig::with_gateway_ring_observer` forwards the same
  observer to its workspace tasks and refuses it for hosted tasks, whose
  runtime the host owns. The callback is process-local and is never written
  into durable task settings; gateway selection and approval are unchanged.
- The release lockfile updates `rustls-webpki` to 0.103.16 and `webpki-roots`
  to 1.0.10, fixing RUSTSEC-2026-0382 and RUSTSEC-2026-0381. Applications
  embedding Basis must resolve these patched versions in their own lockfiles.

## 0.22.0 — 2026-10-22

**Breaking, silently: the SDK no longer reads `config.json` on its own.**
`Workspace::open` used to discover `.basis/config.json` and the global
`config.json`; it now reads one only when the host hands it over
(ADR-0046). A host that relied on that passes
`Config::discover(workspace, global_dir)` or
`ConfigLookup::Discover.load_default(workspace)` to `with_config`. The
`basis` CLI — `spawn`, `acp`, `serve a2a` — asks for it and behaves as
before.

Also breaking: `Config` gains a public `gateways` field; `ConfigError` gains
`WorkspaceGateways`; `ProviderError` gains `GatewayCredentialMissing`,
`GatewayCredentialUnreadable`, `InvalidGateways` and `GatewaysBesideBaseUrl`.
A struct literal or an exhaustive match needs updating.

### A gateway ring is configuration

- The global `config.json` takes `gateways` — members in preference order,
  optionally with `failure_threshold`, `cooldown_secs` or `sticky` — and
  `BASIS_GATEWAYS` takes the same JSON, for a host configured only by its
  environment (ADR-0045). Refused in a workspace file and beside `base_url`.
- A member names where its key lives: `api_key_env` / `api_key_file`, or
  `GatewayMember::with_api_key_env` / `with_api_key_file`. Read at build; a
  missing one is a build error naming the member.
- `strip_model_prefix` / `GatewayMember::with_model_prefix_stripped` sends a
  member bare model ids, for a relay that serves the same model under a
  different name (mentra's `StripModelPrefix`).
- mentra's `GatewayRingEvent` renders as one log line.

### The SDK reads no config file it was not handed

- `WorkspaceBuilder::with_config_file(path)` reads exactly that file at
  open, as the host's own; `with_config(Config)` as before. Unset is no
  configuration file.
- `Config::read_file(path)` reads one named file; `ConfigLookup` (`None`,
  `File`, `Discover`) states the choice as a value, with `load` /
  `load_default`.
- `basis-host`'s `Discovery` gains `config`; `basis-a2a`'s `RunDefaults`
  and `basis-tasks`'s `RunSpec` gain `with_config`. A task records its
  lookup; a record from before the field keeps discovering.

## 0.21.0 — 2026-10-21

Breaking: built on mentra 0.33. `OpenError` gains `ExtensionDeclared` and
`ExtensionRequired`, so a host matching it exhaustively needs arms.
`TurnOptions` gains a public `locals` field, so a struct literal without
`..TurnOptions::default()` needs it.

### A turn carries locals its tools read

- `TurnOptions::locals` / `with_locals` attach a `RunLocals` — values keyed
  by type, re-exported from mentra — that every tool the turn calls reads
  with `ToolContext::run_local::<T>()` (ADR-0044). The run's own
  (`PreparedRun::with_bounds`) are the floor; the turn's layer on top. A
  delegated child, blocking or background, reads its parent's. One
  workspace's native tools can now serve many callers, each turn seeing its
  own, instead of opening a workspace per caller.

### A hosted agent speaks an extension of its own

- `AgentIdentity::with_extension(AgentExtension)` declares a host's own
  extension on the card — uri, description, params — after basis's hops and
  approval extensions (ADR-0043). `A2aService::open` refuses one marked
  `required`, which nothing would enforce, and one whose URI basis declares
  or that is declared twice.
- `HostedStart` carries `metadata` (the message's), `request_metadata` (the
  `SendMessage` request's — where `dial --meta` and `spawn`'s `metadata`
  land) and `extensions` (the URIs the message names), each exactly as sent
  and empty when absent.

### A hosted task's deadline is kept

- A hosted task still unsettled at its deadline (`HostedStart::deadline_ms`)
  is now canceled by the server through `TaskHost::cancel`, once — as a
  `basis-tasks` task's deadline always ended it — including one resumed after
  a restart with its deadline already past. The server goes on awaiting it,
  so the standing the host reports is what the caller sees.

## 0.20.1 — 2026-10-20

No breaking changes.

### A host's task scope reaches a background child

- `RuntimeBuilder::with_task_scope` (and `SpawnTool::with_task_scope`) wraps
  every future `spawn` spawns for a background child. The hook is called
  synchronously on the spawning task, before the spawn, so a host whose
  tools read tokio task-locals — which conversation, which caller — can
  snapshot them there and re-scope them onto the future it hands back.
  Without it a background child's tools found the locals unset, since a
  task-local does not cross `tokio::spawn`; blocking delegations never had
  the problem. `basis::tools::{TaskScope, TaskFuture}` name the types. A
  scope that drops the future without running it is reported to the model
  as a failed delegation rather than waited for.

## 0.20.0 — 2026-10-20

Breaking: `SpawnMode` gains `Wait`, so a host matching it exhaustively needs
an arm. `spawn`'s input schema no longer requires `input` on a runtime with an
agent ledger (every one basis builds), since a wait has none.

### A delegation may run in the background ([ADR-0042](docs/adr/0042-a-delegation-may-run-in-the-background.md))

- `spawn` takes `background: true` beside `input`: the task — for a subagent,
  a teammate or a remote agent — starts on a task of its own and the call
  returns its handle at once: the subagent's id, the teammate's name or id,
  the remote agent's name. A command cannot run in the background.
- The answer arrives on its own: a child that finishes while the model is
  doing something else leaves its result with mentra's `Deferred` handle, and
  the runner puts it in front of the model before the next request, as a
  `<delegation-result agent="…" id="…" status="…">` carrying the delegation's
  own record and the child's end on the parent's stream.
- `wait: [handles]` in a call with no `input` collects one or more — all of
  them, or the first to finish with `any: true` — and `@<handle>` alone
  collects one. A result a wait collected is never also delivered on its own.
- A turn does not end while a child it started is still running: basis's
  own round strategy (`JoinAtEnd`, composed in front of the host's) joins the
  children when the model ends its turn, and mentra runs one more round so the
  model reads what they answered. Children run on the parent's
  `RunOptions::child` — its cancellation, stop, deadline and token counter.
- `RuntimeBuilder::with_delegation_width` (and `SpawnTool::with_delegation_width`)
  caps how many of one agent's delegations run in the background at once;
  `DEFAULT_DELEGATION_WIDTH` is four. Checked in the preview like depth, so
  no approval and no remembered rule lifts it. Zero turns the feature off.
- The approver's preview carries `background: true` on a start and
  `wait`/`any` on a wait; a wait presents as read-only (`None`) and is never
  asked. A background start is mentra's `Background` approval category and
  `BackgroundJob` execution category. `SPAWN_BACKGROUND_FIELD`,
  `SPAWN_WAIT_FIELD` and `SPAWN_ANY_FIELD` name the fields.
- A child's remote conversations are its own, so two background children may
  each hand the same remote agent a task.
- Needs mentra 0.32.0.

## 0.19.0 — 2026-10-15

Breaking: `peer::Message` gains `files` and every `Outcome` variant gains
`files: Vec<Attachment>`, so a host that implements `Peer` or matches an
outcome exhaustively by field needs them. The A2A server's card lists `*/*`
as its input modes and `text/plain`, `*/*` as its output modes, and accepts
request bodies up to 16 MiB.

### A delegation carries files ([ADR-0041](docs/adr/0041-a-delegation-carries-files.md))

- `spawn` takes an optional `files` list of workspace paths beside `input`,
  read under the file tools' read policy and bounded at 6 MiB together. A
  remote agent receives them as A2A `raw` file parts after the text; an
  agent here shares the workspace and is told the paths. A command or a wait
  refuses them. Offered in the schema with `metadata`; shown in the
  authorization preview under `files`.
- Files a remote agent returns are saved under the calling agent's
  `.basis/inbox/<task-id>/` and named in the tool result, outside the
  agent's frame. A file by URL is never fetched; it stays a URL in the text.
- `read` shows PNG, JPEG, GIF and WebP images to the model (mentra), so a
  saved screenshot can be looked at.
- `basis::agents::Attachment` is the file type the peer contract carries;
  `basis::media` re-exports mentra's media-type helpers.
- `basis-a2a` accepts any inline file (revising ADR-0030 §6): a textual one
  is read into the prompt as before, any other is saved under the served
  workspace's `.basis/inbox/<id>/` and named; a file by URL is still refused.
- A task the A2A server spawns is offered `attach_file`, which copies a
  workspace file into its answer (`RunSpec::answering`,
  `Tasks::answer_files`); the completed task's `result` artifact carries
  them as file parts after the text.
- Needs mentra 0.31.0.

### Fixed

- A failed send's guidance no longer carries runs of spaces where its lines
  were meant to join.

## 0.18.1 — 2026-10-14

No breaking changes.

### A delegation carries parameters ([ADR-0040](docs/adr/0040-a-delegation-carries-parameters.md))

- `spawn` takes an optional `metadata` object beside `input`: parameters for
  the remote agent a task is handed to, as `{"project": "lama"}` when the
  agent's card asks for some. Over A2A they are the request's `metadata`
  (`params.metadata`), beside the message; the message's own metadata stays
  the hops extension's. Offered in the schema only when there are remote
  agents.
- Only `@<agent> <task>` takes it: a command, a local task, a wait and a name
  that is a teammate here refuse it, saying how to use it.
- The authorization preview shows it under `metadata`, absent when the call
  gave none. `peer::Message` gains `metadata` and `with_metadata`.
- Needs mentra 0.30.1.

## 0.18.0 — 2026-10-14

### The core speaks to a peer ([ADR-0038](docs/adr/0038-the-core-speaks-to-a-peer.md))

- Naming is core, A2A is a feature. `basis::agents` — `AgentResolver`, the
  resolver chain, the conversation record and `spawn`'s whole `@<name>`
  path — needs no cargo feature. A resolver answers with `Resolved::new(peer,
  name, endpoint)`, where `peer` is any `Arc<dyn Peer>`: one method hands a
  `Request` over within `ExchangeBounds` and returns an `Outcome` (replied,
  finished, working, needs input, needs authorization, failed) or a
  `PeerError`; one reports the output cap. The decision table in `spawn` is
  written against those and nothing else.
- `basis::a2a::A2aPeer` is mentra's client as a peer — the exchange, the
  hops extension, the framing — and `Resolved::over_a2a(client, name)` is the
  one-line way a host's resolver uses it. The `a2a` feature gates exactly
  that module: a2a.json, the configured set, reload, watch and the adapter.
- `WorkspaceBuilder::with_agent_resolver`, `Workspace::remote_agents`,
  `Workspace::remote_conversation` and `PreparedRun::with_remote_conversations`
  are plain API in every build. `RunError` gains `Forget` for a conversation
  record that could not be removed.
- The core's vocabulary is the core's: `Workspace::a2a_agents` is
  `remote_agents`, the `RunStarted` event's and `RunContext`'s `a2a_agents`
  field is `remote_agents`, and `Runtime::a2a_hop` /
  `RuntimeBuilder::with_a2a_hop` are `hop` / `with_hop` — a hop is a hop
  whatever carried it. `a2a_files` keeps its name: it is about a2a.json. A
  build without the feature sees no A2A name outside the `a2a` module.

### Frontmatter is read without a YAML library

- Templates and memories are read with `mentra::frontmatter` (mentra 0.30.0):
  the same flat `key: value` reader `SKILL.md` uses, so the three conventions
  share one scanner and one grammar. `serde_yaml_ng`, and the archived
  `unsafe-libyaml` under it that failed cargo-deny (RUSTSEC-2024-0449), are
  gone from basis. `MemoryKind::as_str` and `MemoryKind::parse` name the
  `type` values; `basis::memory::file_contents` writes quoted values the
  reader takes back exactly.
- mentra 0.30.0 also announces a teammate's later turns as
  `SubagentResumed` rather than a repeated spawn, and keeps one snapshot
  entry per teammate.

### The header reports bindings ([ADR-0039](docs/adr/0039-the-header-reports-bindings.md))

- `run_started` carries `bindings`, one `{kind, files, names}` entry per
  binding the build has — `mcp` for `.mcp.json` and its servers, `a2a` for
  `a2a.json` and its agents — in place of `mcp_files`, `mcp_servers` and
  `a2a_files`. `basis::event::Binding` is the type, and every binding is
  live: `PreparedRun::with_binding` takes a `BindingSource` read each time a
  header is written. A new binding adds one source at the workspace's open
  and touches nothing else. `EVENT_SCHEMA_VERSION` is 3.

### An agent is named ([ADR-0037](docs/adr/0037-an-agent-is-named.md))

- `@<name>` is resolved. `WorkspaceBuilder::with_agent_resolver` installs the
  host's `AgentResolver`, asked before the set `.basis/a2a.json`, the global
  file and `A2aConfig::supplied` configure; the first answer other than
  unknown stands. A resolver hands back a connected `A2aClient` plus the
  agent's id, canonical name and endpoint (`Resolved`); basis keeps the
  conversation under the id, the hop, the exchange and the one `spawn` door.
  `route`, `taught` and `on_change` have defaults, so a resolver over names it
  cannot list teaches one sentence instead.
- A name no resolver knows is a **teammate**: a subagent made under that name
  on the first `@<name> <task>` and continued by every later one, kept on the
  calling agent's ledger row for as long as it lives. It is minted through the
  child policy, whose `ChildContext::name` now says which name, and run on the
  parent's bounds. A reply opens with its name and id; `@<id>` reaches it
  whatever it is called, and `spawn`'s description lists the caller's
  teammates. A name already bound to a teammate stays bound when a remote
  agent appears under it.
- `spawn` gains an optional `reach` field — `auto` (default), `remote`,
  `local` — and `RuntimeBuilder::with_reach_policy` fixes the default and the
  allowed values. The authorization preview adds `reach` (the decision, never
  `auto`) and `agent_id` once known; a teammate declares `LocalState`, a
  remote agent `External`.
- A target name may be namespaced with `/` between parts: `@team/reviewer`,
  `!@team/box`. A namespaced name always means a resolver's agent.
- `Workspace::remote_agents` (`a2a_agents` until ADR-0038) reports every
  taught name, the host's resolver's first, one entry per name.

### Breaking

- **`@<unknown> <task>` makes a teammate instead of being refused.** A host
  that serves only remote agents, or wants the old refusal, sets
  `RuntimeBuilder::with_reach_policy(ReachPolicy::fixed(Reach::Remote))`.
- A remembered `spawn` rule that globs `target` with `*` no longer matches a
  namespaced name: mentra's glob does not cross `/`. Write `**` for every
  agent or `team/*` for a team, as the `cwd` key already requires.
- **Renamed** (ADR-0038): `Workspace::a2a_agents` → `remote_agents`, the
  `a2a_agents` field of `RunStarted` and `RunContext` → `remote_agents` (a
  wire-schema change for a client reading the event stream),
  `Runtime::a2a_hop` → `hop`, `RuntimeBuilder::with_a2a_hop` → `with_hop`.
- **`run_started` schema 3**: `mcp_files`, `mcp_servers` and `a2a_files` are
  gone; read `bindings` and pick the `kind`. `RunContext` loses the same three
  fields; bindings are sources on the run.
- A template or memory frontmatter block that used YAML beyond flat
  `key: value` lines — a list, a nested mapping, a block scalar — is refused
  with a message saying so, where it was silently ignored before. Quote a
  value to keep it as text.
- The authorization preview of a `@<name>` delegation carries two more keys,
  `reach` and (when known) `agent_id`; a rule matching the whole serialized
  input exactly needs updating, one globbing around `target` does not.

## 0.17.0 — 2026-10-13

### A server may authenticate its own way ([ADR-0036](docs/adr/0036-a-server-may-authenticate-its-own-way.md))

- `basis-a2a` decides who a request is from with an `Authenticator`: given
  the request's head (`RequestHead` — method, URI, headers, never the body),
  it returns a `Principal` or a `Refusal` (`401` with its `WWW-Authenticate`
  challenge, or `403`), asynchronously, before any body is read. Give one
  with `ServeConfig::with_authenticator`; a server behind a gateway that signs
  a token per request accepts exactly those.
- The authenticator declares the card's `Security` — its schemes, and which
  a caller must present — so a JWT checker can advertise HTTP bearer with
  `bearerFormat: "JWT"`. One that declares none is held to a tokenless
  server's rules: loopback only, no extended card, push and asking only with
  trusted anonymous callers.
- Named tokens and the tokenless anonymous caller are the default
  authenticator: with none given, every server, card and `401` is unchanged,
  including `basis serve --a2a`.
- `Principal::new` accepts `:` (for names like `anon:dev_…`).

### Breaking

- `OpenError` gains `TokensWithAuthenticator`: a config with both tokens and
  an authenticator is refused at `open`, since the authenticator replaces the
  tokens. A `match` on `OpenError` needs an arm for it.

## 0.16.2 — 2026-10-12

No breaking changes.

### A hosted task may ask its caller ([ADR-0034](docs/adr/0034-a-hosted-task-may-ask-its-caller.md))

- A `TaskHost` pauses a task on a question by reporting
  `HostedStanding::InputRequired { parts }`: the task is
  `TASK_STATE_INPUT_REQUIRED` with those parts as the agent's status message.
  A blocking send answers there, a stream closes there, push hears it, and the
  task still counts as live and can be canceled.
- The caller's reply — a message carrying the task's `taskId` — reaches the
  host through the new `TaskHost::reply(id, HostedReply)`, and the same task
  resumes. The method has a default that refuses ("this agent takes no
  replies"), so existing hosts compile and behave unchanged.

### A host may key a run's remote conversations ([ADR-0035](docs/adr/0035-a-host-may-key-remote-conversations.md))

- `PreparedRun::with_remote_conversations(key)` keeps what `spawn "@agent …"`
  remembers — the remote context and any outstanding task — under a host's
  key instead of the calling agent's id, so a host that mints a fresh agent per
  chat message can answer a remote agent's question in the next message.
  Records live in `a2a_conversations/keys/`, are replaced atomically, and are
  last writer wins across processes.
- `Workspace::remote_conversation(key, agent)` reports whether a key's
  conversation with an agent is `Open`, `Working` or `InputRequired`.

## 0.16.1 — 2026-10-12

- `ServeConfig::with_task_deadline` sets how long a served task may run,
  for a hosted server as well as a `basis-tasks` one. A caller's deadline
  still clamps it. Before this a hosted task could never run past
  `basis-tasks`' 30-minute default. No breaking changes.

## 0.16.0 — 2026-10-12

### A host may run the tasks it serves ([ADR-0033](docs/adr/0033-a-host-may-run-the-tasks-it-serves.md))

- `basis-a2a` serves either a workspace's `basis-tasks` (unchanged, the
  default) or a host's own tasks. A host implements `TaskHost` (`start`,
  `standing`, `cancel`, `settled`, `progress`) and opens
  `ServeConfig::hosted(identity, state_dir, host)`. Every A2A feature above
  the seam — both bindings, the card and extended card, principals, quotas,
  stream caps, hops, push — works the same for both.
- A hosted task completes with the parts its host returns (text, data or
  both) as its one `result` artifact. Its A2A id is minted by the server.
- A hosted config refuses `with_shell`, `with_run_defaults`,
  `with_data_dir` and any approval but `Never` at `open`
  (`OpenError::NotForHostedTasks`), rather than ignoring them.

### Breaking

- `A2aService::get_task`, `list_tasks` and `subscribe_to_task` are now
  `async`: a hosted backend answers where a task stands asynchronously.
- `OpenError` gains `NotForHostedTasks` and `StateDir` (it is not
  `#[non_exhaustive]`).

## 0.15.1 — 2026-10-10

- The minimum supported Rust is now **1.95** (was 1.88), the release that
  stabilizes the `if let` match guards `spawn` and the declared-tool manifest
  use; CI's MSRV job and current stable's lints are aligned with it (#2). No
  API changes. A crate on edition 2024 (resolver 3) that declares an older
  `rust-version` keeps resolving 0.15.0.

## 0.15.0 — 2026-10-10

Built on mentra 0.29.0, with `rust-version = "1.88"`.

### A2A in full ([ADR-0030](docs/adr/0030-a2a-is-spoken-in-full.md))

- Every A2A v1.0 method, in both directions, over JSON-RPC and HTTP+JSON
  (served under `<endpoint>/json`). gRPC remains deferred.
- `spawn "@agent …"` follows the remote task's stream when the card offers
  one, falls back to polling, and never sends a task twice.
- The server serves push notifications (durable, retried for 24 h, webhook
  addresses checked; `--push`, `--allow-private-webhooks`), an operator's
  extended card (`--extended-card`), data parts and inline text files.
- A served agent can ask its caller to approve a consequential call
  (`--approve prompt`, `--ask-deadline`; `docs/a2a/approval-v1.md`).
- Several principals per server (`--principal NAME=VAR`), each seeing only
  its own tasks, with per-principal caps on live tasks and open streams.
- Hops and deadlines travel with every delegation (`docs/a2a/hops-v1.md`,
  `--hop-cap`, default 8); a deadline only ever shrinks across a hop.
- A tokenless loopback server refuses requests a web page could forge, and
  refuses to start with push or asking enabled unless
  `--trust-anonymous-callers` is given. Callers are authenticated before a
  body is read.

### Live remote agents ([ADR-0031](docs/adr/0031-remote-agents-are-live.md))

- `Workspace::reload_a2a` re-reads `a2a.json` and applies the difference by
  name; a file that fails to read leaves the set untouched.
- `Workspace::watch_a2a` polls the files and reloads on a settled change. On by
  default in the ACP host and whenever basis-tasks drives a task (which
  covers `basis serve --a2a`); `SessionTemplate::with_a2a_watch` turns it off.
- An unreachable agent is retried when asked for, at most every 30 s.
- Running sessions are told the new set on their next model request.

### Interrupted turns and cancel ([ADR-0032](docs/adr/0032-an-interrupted-turn-is-continued.md))

- A crash during a tool round used to settle the task **Succeeded** with
  partial text. It now leaves an interrupted turn: the running call is closed
  as of unknown effect, never re-run, and the next attach continues the turn.
- A cancel cuts the running turn short instead of waiting for it to end, so
  A2A `CancelTask` answers `CANCELED`.
- A host that shuts down records nothing; `A2aService::shutdown` and
  `Tasks::with_stop` make that explicit.

### Breaking

- `Workspace::a2a_agents()` returns `Vec<String>` (the set can change).
- `Workspace::watch_a2a` returns `Result<A2aWatch, A2aWatchError>`.
- `A2aService`'s request methods take `caller: &Principal`; `OpenError` has
  new variants (`Principals`, `ExtendedCardWithoutToken`, `NeedsToken`).
- `InboundApproval` gains `AskCaller { deadline }`.
- mentra 0.29.0's own breaks reach a host that uses `mentra::a2a` directly:
  `A2aRequest`, `A2aSend` and `A2aError` are `#[non_exhaustive]`.
