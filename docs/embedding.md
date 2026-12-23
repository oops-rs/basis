# Embedding basis — the `basis` SDK

> The reference for the surface the [README](../README.md) summarizes. Design rationale is in
> [`ARCHITECTURE.md`](ARCHITECTURE.md); the decisions are in [`adr/`](adr/); the closed ledger of the
> SDK-first transition is [`archive/REDESIGN.md`](archive/REDESIGN.md).

The `basis` crate provides workspace discovery, tool and approval interfaces,
execution, and observation. Mentra provides the agent loop and network clients.
Protocol servers and terminal rendering live in the adapter crates
([ADR-0011](adr/0011-layered-crates.md)).

The [0.30 upgrade notes](../CHANGELOG.md) cover the server feature changes.
Back up your session stores before the first write.

```toml
[dependencies]
basis = "0.31.0"
```

| Feature | Default | Effect |
|---|---|---|
| `http-providers` | on | Enables configured model endpoints, presets and gateway rings. |
| `builtin-files` | on | Enables split and batched file tools. |
| `mcp` | on | Enables discovery and Mentra's MCP client. |
| `a2a` | on | Adds A2A configuration, reload and the client adapter. Peer resolution remains available without it. |
| `code-mode` | off | Compiles the JavaScript evaluator. Each run also needs `RunProfile::with_code_mode()`. |
| `responses-websocket` | off | Enables the Responses WebSocket client. |
| `responses-zstd` | off | Enables Zstd request compression for Responses. |

Use `default-features = false` and `with_provider_instance` for an embedded
model. If you previously disabled defaults for a configured endpoint, enable
`http-providers` and `builtin-files` to retain the former model and editor
surfaces. Both Responses options enable `http-providers`. Cargo combines
features across dependencies. Check your final tree with `cargo tree -e features`.
Disabling editors leaves workspace access checks available to host tools.

## Adapter features

Choose bindings at each dependency that uses them. A program serving its
own `TaskHost` can depend on `basis-a2a = "0.31.0"` directly. If it also
runs a model with Code Mode and Responses WebSocket, it can use the following
combination.

```toml
[dependencies]
basis = { version = "0.31.0", default-features = false, features = ["code-mode", "responses-websocket"] }
basis-a2a = "0.31.0"
```

This selects `code-mode`, `responses-websocket` and `http-providers` on the
SDK. The server includes its workspace backend, which uses HTTP model
endpoints. Incoming A2A requests, hop limits, deadlines and file exchange
work with all the optional bindings below disabled.

| Server or task feature | SDK feature | Effect |
| --- | --- | --- |
| `builtin-files` | `builtin-files` | Registers bundled file tools such as `read`, `grep` and `write`. |
| `mcp` | `mcp` | Discovers MCP servers and registers their tools. |
| `a2a-client` | `a2a` | Discovers outbound agents, watches configuration and enables delegation to those agents. |

`basis-a2a` enables none of these by default. To restore its 0.29 behavior
use `features = ["builtin-files", "mcp", "a2a-client"]`. A standalone
`basis-tasks` dependency enables all three by default. Disable defaults on
that dependency too when embedding a smaller set. The CLI keeps all three.

`basis-host` with `default-features = false` provides approval policy,
`HostSession`, interruption and timestamps. Its default `configured-source`
feature adds the session source contract, model endpoints, MCP configuration
and the outbound A2A watch. Its other default feature is `builtin-files`.
The ACP adapter continues to use the full SDK and configured source.

Features are additive. An application or another adapter may enable a
binding elsewhere. Inspect the final executable with
`cargo tree -p your-binary -e normal,build,features -i basis`. Use the same
command with `-i mentra` to see any direct client requests from other crates.
The workspace lockfile also covers development dependencies.

## Choose the source of context

For a repository agent, open its path. For an application agent, pass a private
runtime recipe, model and tool roster and call `without_discovery()`. The path
must exist in both cases. Discovery controls the files Basis looks up. A host
can still pass explicit inputs, including its configuration and tools.

[The offline example](../basis/examples/explicit_host.rs) supplies a provider,
disables file tools and shell commands, and allows one application tool.
It uses the same SDK as a live host, including typed output and a cumulative
run allowance. Replace `Offline` and `model()` with your own provider and
model to use the same setup in an application.

## A workspace opens once and mints runs

Opening a workspace settles everything that belongs to the repository rather than to the
prompt — context documents, the resolved model, skills, templates, hooks, MCP connections.
Minting a run from it is then synchronous, because nothing is left to await
([ADR-0010](adr/0010-the-crate-is-the-workflow-surface.md)):

```rust
let workspace = basis::Workspace::open("/repo").await?;

let mut run = workspace.prepare("what does this repo do?")?;
let report = run
    .execute_with_approver(basis::CollectingSink::default(), basis::AllowAll)
    .await?;
```

That is the shape to reach for whenever a host sends more than one prompt at a repository:
twenty runs read `AGENTS.md` once, resolve the model once, and share one set of MCP
connections. A `Workspace` is `Send + Sync`, so the runs can be spawned tasks.

Both `prepare` and `resume` return an owned run. Its native and declared tools,
MCP connections, hooks and skill roots remain available if you drop the
workspace. When replacing a registration on the same runtime, release the
workspace and all its runs. `with_workspace` is optional and gives access to
the full workspace through `run.workspace()`.

For a conversation rather than a one-shot, keep the run and send again — the session
survives the turn, so the model sees everything said so far:

```rust
run.send_with_options(
    "and which of those is riskiest?",
    sink,
    basis::AllowAll,
    basis::TurnOptions::default(),
)
.await?;
```

`run.agent_id()` is the handle `Workspace::resume` takes, so a later process can pick the
same conversation back up — under the workspace it belongs to. A resume restates *that*
workspace's policy and tool audience onto whatever it picks up, so resuming one repository's
conversation under another's is refused with `RunError::WorkspaceMismatch` rather than run
with the wrong `.git` carve-out and the wrong shell posture. A host that lists with
`basis::store::list(&workspace)` and resumes what it found never meets this.

Three more verbs act on the conversation rather than on a turn. `run.set_name(…)` renames it
— mentra fixes a name at creation, which is before anyone knows what the conversation will
be about, so a host that mints one per topic would otherwise offer a list of identical
placeholders. `basis::store::list(&workspace)` is that list, most recently used first, each
entry carrying `created_at` and `updated_at` as epoch seconds. Listing and
accounting read the store directly and leave an absent store untouched.
`basis::store::forget(agent_id)` requires exclusive ownership. Release the
prepared run and let background work finish before deleting. If a writer
still owns the conversation, the operation returns a lease error and keeps
its rules and remote history intact. Deleting an absent record succeeds.

`run.effort()` reads what the *session* is set to rather than what this handle was last
told, so a picker drawn from it shows the level a repository's `config.json` chose at mint
as readily as one `set_effort` did afterwards.

`workspace.skills()` reports what the four skill roots produced, after layering — see
[conventions.md](conventions.md) for which roots and in what order. Each entry carries
`model_invocable`, which is `false` when that `SKILL.md`'s frontmatter set
`disable-model-invocation`: the skill is left out of the list the model is shown and
`load_skill` refuses it, so it exists for a person to invoke. A host that offers skills in
its own UI is the only thing that can act on that distinction, which is why the report
carries it rather than quietly listing both kinds alike. basis does not itself route to
one — a skill is a body of instructions with no argument convention, and `/name args` is
already what `.basis/templates/` means.

When one prompt really is the whole job, the free functions are the same path with the
workspace opened and dropped around it — the binary is a thin shell over this:

```rust
let report = basis::run(
    "/repo",
    "summarize the recent changes",
    basis::CollectingSink::new(),
).await?;
```

### Limits and delivery

| Scope | Set it on | Lifetime |
|---|---|---|
| Run | `RunSpec` or `PreparedRun::with_bounds` | All calls on that prepared run, including failed turns |
| One turn | `TurnOptions` | Only this call. It can narrow the remaining limits. |
| Shared token allowance | `BudgetPool` | All runs and turns drawing on that pool |
| Durable task | `basis_tasks::RunSpec` | All inputs and attaches of one task |

```rust
let spec = basis::RunSpec::new("Review the changes")
    .with_deadline(std::time::Duration::from_secs(600))
    .with_tool_budget(40)
    .with_token_budget(200_000);
let mut run = workspace.prepare(spec)?;
let turn = basis::TurnOptions::default().with_model_budget(4);
let report = run.execute_with_approver_and_options(sink, approver, turn).await?;
```

A relative run deadline starts with the first admitted turn. Time between
turns counts. `run.spend()` reports cumulative usage and tool starts since
prepare or resume. `report.usage` and `report.tool_calls` cover one turn.
To reset an allowance on each turn, supply it only on `TurnOptions`. A
model request limit counts failed attempts, retries, applied or failed
summary requests and post-compaction resends. A turn may narrow its configured pool
with `with_token_allowance`. A different pool gives `DifferentBudgetPool`.

`report.stopped_by` names a deadline, tool, model or token limit. A token
limit can coexist with a successful answer. An exhausted allowance discovered
before admission returns `RunError::BudgetExhausted` without appending a
prompt. Use `RunError::stopped_by()` to classify such a refusal.

A sink rejecting `run_started` prevents execution. After that header, the
first I/O error mutes the observer for the rest of this turn. The report
retains the outcome, original sink and `delivery.failure` with the event name
and I/O error. `delivery.lagged` counts session events skipped by the receiver.
Check delivery independently before deciding how to present a result. Never
repeat a tool call solely because its progress message failed to arrive.
When a turn ends, Basis drops pending approval futures. Approvers should
release any associated questions on drop and bound their own external I/O.

## One runtime, many workspaces

Half of what opening used to settle was never the repository's: the provider and its
credential, where history is kept, the host's own interceptors. That half is a `Runtime`
([ADR-0018](adr/0018-the-runtime-owns-the-process.md)), and a host serving more than one
repository builds one and lends it out:

```rust
use std::sync::Arc;
use basis::{Runtime, Workspace};

let runtime = Arc::new(Runtime::builder().build()?);

let one = Workspace::builder("/repo/one").with_runtime(Arc::clone(&runtime)).open().await?;
let two = Workspace::builder("/repo/two").with_runtime(runtime).open().await?;
```

`build()` is synchronous and reaches no network — it resolves the provider and finds the
credential, and MCP servers are a workspace's business — so N repositories cost one provider
resolution and one history store rather than N. `Workspace::open("/repo")` is unchanged by
the split: it is the same call with a private runtime built behind it, bound to that path,
and a single-repository host never meets the type.

The shared runtime sets the default provider and model. Each workspace may
override the selected model. `workspace.skills()` snapshots registered roots
at open, including those shared by other live workspaces and runs. A later
registration can change what is loadable. MCP, native and declared tool
registrations use the workspace audience. Each session carries its own policy
and its workspace's live hook chain.

Conversations on a shared runtime are tagged per minted session with the workspace's
identifier. `store::list` — and ACP's `session/list` over it — therefore returns only that
workspace's conversations even though provider, store handle, and runtime are shared. One
exception used to apply, and mentra 0.27 closed it upstream rather than basis working around it:
a resumed session used to carry no identifier, so a resumed conversation re-filed under the
runtime's own tag when it next persisted and left the workspace's list. mentra now retains the
row's own stored runtime identifier through every later save, so this no longer happens.

The knobs ADR-0018 moved are `RuntimeBuilder`'s now — `with_provider`, `with_base_url`,
`with_api_key`, `with_store_dir`, `with_ephemeral_history`, `with_interceptor`,
`with_command_environment` (whose pairs reach *every* process the runtime spawns — commands
through `spawn` and declared tools' programs alike) — and by the
three below that describe the provider connection itself. A command can still name
`!@<target> <command>` ([ADR-0021](adr/0021-a-command-names-where-it-runs.md),
[targets.md](targets.md)), though nothing registers a target to route it to today — see
targets.md's dateline note. A
single-workspace host that wants one of them hands the recipe
to `WorkspaceBuilder::with_runtime_builder`, which configures the private runtime
`Workspace::open` would have built rather than switching to a shared one. Mentra's own
surface is still unhidden, under a name that now says whose it is:
`Runtime::mentra_runtime()`, and `Workspace::mentra_runtime()` for a host that has only the
workspace in hand.

## A host can pin the whole run contract

A strict embedding host can turn Basis's conventions into explicit inputs instead of
depending on ambient repository or home files
([ADR-0024](adr/0024-host-defined-runtime-contracts.md)). The consume/rebuild API was retired
([ADR-0026](adr/0026-the-rebuild-half-of-reuse-is-deferred.md)), so a pooling host opens a fresh
workspace per checkout with the posture below. The builder accepts a host implementation, a configured Mentra
adapter or a session scope through one method. A retained Responses clone
can warm the shared endpoint connection. Each agent owns its conversation
state. The example also turns off disk history and output limits.

```rust
let runtime_recipe = basis::Runtime::builder()
    .with_provider_instance(provider.clone())
    .with_tool_result_policy(basis::ToolResultPolicy::unlimited())
    .with_ephemeral_history();
```

The workspace then takes an already-resolved model, disables every config/context/hook/tool/
memory/skill/template/MCP discovery lane as one posture, and can opt into the one-independent-mint
lifecycle:

```rust
let workspace = basis::Workspace::builder("/repo")
    .with_runtime_builder(runtime_recipe)
    .with_resolved_model(resolved_model)
    .without_discovery()
    .fresh_only()
    .open()
    .await?;
```

Both postures require a private runtime recipe. A borrowed `Arc<Runtime>` can be mutated or
minted through another holder, so it cannot prove either zero runtime-global skill leakage or
one independent mint. `fresh_only` consumes its claim on the first `prepare` or `resume`
attempt even if that attempt fails; follow-up turns on the returned `PreparedRun` remain
attached and allowed. Direct calls through `mentra_runtime()` are the raw escape hatch and
outside these Basis guarantees. A host that needs a pooled checkout repeats this open per
checkout: Basis has no scrub contract for a used runtime, so it does not offer one.

`RunProfile` states the per-mint half without changing the workspace defaults. Omitted fields
inherit; `with_max_output_tokens(None)` and `with_tool_result_paging(None)` are explicit clears.
Reasoning travels inside `with_provider_request_options`, which is the last word on it for the
run:

```rust
let profile = basis::RunProfile::new()
    .with_resolved_model(gather_model)
    .with_tool_roster(basis::ToolRoster::only(["search", "finish"]))
    .with_provider_request_options(request_options)
    .with_max_output_tokens(Some(4_096))
    .with_compaction(compaction)
    .with_tool_result_paging(None)
    .with_system_prompt(basis::SystemPrompt::Replace(system_prompt));

let mut run = workspace.prepare(
    basis::RunSpec::new("gather the evidence").with_profile(profile),
)?;
```

Complete request options and the dedicated reasoning override follow ordinary builder order:
whichever is called last decides reasoning. Nonempty `session.extra_headers` are accepted only
on an explicitly ephemeral runtime, because Mentra persists its agent config and a durable
store must never receive request credentials.

One attached conversation can switch phases without losing its committed transcript:
`set_resolved_model` preserves the new context window, and `set_reasoning` preserves every
non-reasoning request option. Legacy `set_model` and `set_effort` remain intentionally lossy
wrappers. When a turn fails, `RunReport::failure` retains the original typed Mentra variant and
recoverability category before `RunOutcome` projects it to display/wire text; callers do not
parse that text to decide whether to retry.

### Code Mode for one run

Enable the `code-mode` Cargo feature on the `basis` dependency. QuickJS-NG is
embedded in the host binary. The host opts in when preparing a run.

```rust
use basis::{RunProfile, RunSpec, ToolRoster};

let profile = RunProfile::new()
    .with_code_mode()
    .with_tool_roster(ToolRoster::only(["code", "read"]));
let run = workspace.prepare(RunSpec::new("Find the documented test command").with_profile(profile))?;
```

The roster override in this example is optional. An explicit allow-list must
include `code` and the tools the script needs. The registration belongs to the
live agent. Pass the option again to `Workspace::resume` to offer it there.

Agents that run delegates to through `spawn` get `code` too, with the run's
script time. A child that inherits its parent's roster sees it. A
`ChildSpec::with_roster(ToolRoster::only([...]))` child sees it only when the
list names `code`, and `ToolRoster::hide(["code"])` opts a child out. A child's
script composes the child's own tools, under the same approver.

The model calls `code` with one string field, `source`, containing the body of
an async function. This script reads the contribution guide only when the README links to it.

```js
const readme = await tools.read({path: "README.md"});
if (!readme.includes("CONTRIBUTING.md")) return [];

const guide = await tools.read({path: "CONTRIBUTING.md"});
return guide.split("\n").filter(line => line.includes("cargo test"));
```

Use the advertised names and input schemas for native tools, declared programs
and connected MCP servers, including `tools["mcp__<server>__<tool>"](args)`.
Text results are strings. Use `JSON.parse` when a tool documents JSON text.
Structured results arrive as JavaScript values. Return a JSON-serializable
value to the model. An omitted return yields `null`.

Every invocation starts fresh. Await each call before returning. The dispatcher
applies the same hooks, approvals and tool budget as direct calls. Calls a
script starts together, as `Promise.all` over a `map` does, are dispatched as
the calls of one model response are: adjacent read-only tools run in parallel,
and every other tool runs alone, in order. Each batch returns together.
Every promise receives its own result or error before the next round of
continuations runs. A blocking `spawn` runs alone, so a script that wants
delegations to overlap starts them with
`background: true` and collects them with `wait`, as a direct caller does. The outer call also spends one tool call. A refused
child rejects its promise. A terminal child result or turn stop ends the
evaluation. The model receives the selected result and the journal records
the child calls.

One evaluation allows 120 seconds of script time, a 32 MiB JavaScript heap,
256 KiB of source, up to 16 pending calls, and 1 MiB of serialized JSON per
argument object or returned value. Script time is the time with no tool call
outstanding. A child call is bounded as a direct call is, by its own timeout
and the run's deadline, budget and cancellation, so a script can wait on a
delegation for as long as the run allows. The run can impose tighter bounds.
`RunProfile::with_code_script_time(duration)` replaces the 120 seconds.

### Lossless in-process observation

The summary-oriented `basis::Event` and JSONL surfaces intentionally omit complete tool bodies. A
host that needs an evidence-grade stream registers a synchronous tap on the prepared run:

```rust
let guard: basis::AgentEventTapGuard = run.register_agent_event_tap(
    |event: &basis::AgentEvent| persist_complete_event(event),
);
```

The callback receives Mentra's provider-neutral `AgentEvent` values unchanged, synchronously and in
occurrence order before the bounded broadcast stream. Tool inputs, structured results, error
payloads, and the terminal cancellation event remain complete. Registration does not replay earlier
events. The callback runs inline with the emitting operation, so it must return promptly and must
not block or panic. It must not re-enter an event-emitting operation or drop a tap guard. The
returned Basis-owned guard is opaque; keep it alive for the whole observation window. Dropping it
waits for any invocation already in flight and then unregisters, so do not drop it while holding a
lock or other resource that callback needs.

## What the repository says about its model

The SDK reads no `config.json` unless the host asks. `Workspace::open` can
still discover instructions, skills, tools and other workspace conventions.
To follow the CLI's model configuration lookup explicitly, pass the result to
the workspace builder ([ADR-0046](adr/0046-the-sdk-reads-no-config-file-it-was-not-handed.md)).

```rust
let root = std::path::Path::new("/repo");
let config = basis::Config::discover_default(root)?;
let workspace = basis::Workspace::builder(root)
    .with_config(config)
    .open()
    .await?;
```

Use `with_config_file(path)` for a specific file. If you build a shared
runtime, apply the configuration to its builder as well, before opening
workspaces on it. Explicit builder values take precedence. Inspect
`workspace.config()` and `workspace.config_files()` for the resolved settings
and sources. See [conventions](conventions.md) for supported keys.

## Programmatic hooks and workspace tools

Hooks and declared subprocess tools can arrive as final typed values rather than through a file.
The two configs retain the file locations too, so a host can combine or replace sources without a
second discovery mechanism:

```rust
let hooks = basis::HooksConfig::default().with_supplied(vec![
    basis::HookSpec::new("host-guard", vec!["/opt/acme/guard".to_string()]),
]);

let tools = basis::ToolsConfig::default().with_supplied(vec![
    basis::tools::declared::DeclaredToolSpec {
        name: "release_status".to_string(),
        description: "Read the release service's current status.".to_string(),
        input_schema: serde_json::json!({"type": "object"}),
        command: vec!["/opt/acme/release-status".to_string()],
        cwd: None,
        env: vec![("SERVICE_TOKEN".to_string(), service_token)],
        timeout_ms: None,
        side_effect: basis::tools::declared::SideEffect::External,
    },
]);

let workspace = basis::Workspace::builder("/repo")
    .with_hooks(hooks)
    .with_tools(tools)
    .open()
    .await?;
```

The precedence rules differ because the contracts differ. A hook is a participant, so all
same-name entries survive: runtime interceptors speak first, then supplied `HookSpec`s, global-file
hooks, and workspace-file hooks. A declared name is an identity, so the first occurrence wins:
supplied `DeclaredToolSpec`s, then the workspace manifest, then the global manifest, preserving
source order. Supplied values are already final. Basis validates the same name/schema/command rules
as file declarations but does not invent a path, label them as context files, or apply `${VAR}`
expansion to their command, cwd, or environment. Config and builder `Debug` outputs report supplied
counts rather than arguments or environment values.

`without_discovery()` skips all hook/tool file probes and parsing while retaining both supplied
lists, just as it retains supplied MCP servers. This is the strict-host path for typed inputs, not a
different precedence ladder.

### A native tool for one workspace

A declared tool wraps a subprocess and sees only the JSON on its stdin. When the tool needs
something the host holds — a client handle, an open connection, which caller this workspace was
opened for — it has to run in the host's own process, as an `ExecutableTool`.
`RuntimeBuilder::with_tool` registers one process-wide. `WorkspaceBuilder::with_tool` registers one
for a single workspace:

```rust
let workspace = basis::Workspace::builder("/repo")
    .with_runtime(std::sync::Arc::clone(&runtime))
    .with_tool(ReleaseStatus::new(client.clone()))
    .open()
    .await?;

assert_eq!(workspace.host_tools(), ["release_status"]);
```

The tool is registered for that workspace's tool audience, so on a runtime serving five
repositories the other four's models are neither offered it nor able to reach it by guessing the
name. A run this workspace mints sees it, and so does a subagent that run delegates to.

**A name that is taken refuses the open**, naming it (`RunError::WorkspaceHostToolName` for a name
no tool may wear, `WorkspaceHostToolNameTaken` for one already answered to). Nothing is registered
when any name in the set is refused. One case is worth knowing before you meet it: *two live opens
of one directory share one tool audience*, and two `ExecutableTool` values cannot be compared, so
the second open supplying a native tool under a name the first already took is refused rather than
silently served the first one's closure. A host that needs its own native tools per open of one
directory needs one `Runtime` per open; a declared tool, being data, joins instead.

The second open that supplies *nothing* is refused nothing, and does not reach the first one's
tool either: the name is hidden from its roster at the mint and its call is refused by the guard
in its own chain, so a sibling open sees only the native tools it supplied itself.

**A host tool's `Drop` must not block.** The registration is released while basis holds the lock
over its tool-name ledger, so a handler that waits on a lock, a channel, or a network round trip on
its way out stalls every other workspace opening or closing on that runtime. Detached work owned
only by the tool is outside what a workspace's lifetime covers; finish it, or hand it to a task the
host owns.

## What the host says on top of the workspace

basis ships no system prompt: unset, the prompt is the discovered context files and nothing
else. That is deliberate and it stays — but it left an embedding host with no way to give
its product a voice, or to say *for my runs, answer in Chinese*, short of writing into the
user's repository's `AGENTS.md`, which is the one file that is not the host's to edit.
`with_system_prompt` is the seam; the text is still the host's, so the core gains no opinion:

```rust
use basis::{SystemPrompt, Workspace};

// After the repository's own instructions, as the most specific block.
let workspace = Workspace::builder("/repo")
    .with_system_prompt(SystemPrompt::Append("Answer in Chinese.".to_string()))
    .open()
    .await?;

// Or instead of them, discovery left out of the prompt entirely.
let bare = Workspace::builder("/repo")
    .with_system_prompt(SystemPrompt::Replace("You are Acme's release reviewer.".to_string()))
    .open()
    .await?;
```

`Append` goes **last**, where the rendered context block's own preamble says the most
specific statement goes: a repository cannot know which product is running it, and a knob a
repository could override by writing a file is not a knob. The weakest end of that scale was
already covered — the global `AGENTS.md` is a personal append below every workspace file.

`Replace` drops the context from the prompt, including the global file, but not from the
report: `run_started` still names what discovery found, because *which context files does
this workspace have* has one true answer and the host that replaced the prompt already knows
it did. `Replace("")` is how to ask for no system prompt at all; `Append("")` is a no-op.
Neither variant touches the skills block — mentra appends that itself, after whatever basis
hands it.

One enum rather than two methods, because the two are alternatives and not layers: one
field, last call wins, and *both at once* is unspellable. And it is a **workspace** knob, so
a host serving many repositories off one shared `Runtime` can give each its own voice.

`basis spawn --system-prompt` / `--append-system-prompt`,
`basis serve --acp --append-system-prompt`, and `SessionTemplate::with_system_prompt` on
`ServeConfig`'s template all reach exactly this call — one seam, no second implementation.

## How patiently a failing provider is waited out

mentra retries a transient provider error on a doubling backoff and gives up when the budget
runs out. Its default — five retries after the initial call, from 500ms, capped at 5s —
permits six calls and waits about **twelve and a half seconds**, which is shaped for a blip:
a connection reset, a tunnel restart, a 502 from a proxy already coming back. A rate limit
is a different failure. It lasts as long as
the window it belongs to, routinely a minute, so the whole default schedule elapses inside a
limit that was never going to lift and the caller reads a provider failure where the honest
answer was *wait*.

```rust
use std::time::Duration;
use basis::runtime::ProviderRetry;

let runtime = basis::Runtime::builder()
    .with_provider_retry(ProviderRetry {
        base_delay: Duration::from_secs(1),
        max_delay: Duration::from_secs(30),
        ..ProviderRetry::default()
    })
    .with_provider_retry_budget(8)
    .build()?;
```

Those are defaults, not a ceiling on an individual call. A latency-sensitive
turn can override either half independently. `model_budget` separately caps
all main-model calls in that turn: the initial call, retries, and later rounds.

```rust
use std::time::Duration;
use basis::{CollectingSink, TurnOptions};
use basis::runtime::ProviderRetry;

let options = TurnOptions::default()
    .with_provider_retry(ProviderRetry {
        base_delay: Duration::from_millis(100),
        max_delay: Duration::from_secs(1),
        ..ProviderRetry::default()
    })
    .with_retry_budget(2)
    .with_model_budget(3);
let report = run
    .execute_with_approver_and_options(CollectingSink::default(), AllowAll, options)
    .await?;
```

Two knobs because mentra keeps the two questions apart, and both are usually needed: widening
the schedule without raising the count still gives up after five retries (six calls), and
raising the count against the default 5s ceiling reaches only about 27 seconds in total,
short of the minute a rate-limit window wants. Do the arithmetic before choosing.

What a host knows that basis cannot is how long its own caller will hold still. An editor
session should fail fast, because somebody is watching a cursor blink; a chat bot whose turn
already takes eight minutes can afford one of them waiting, and would far rather do that than
hand back an error the user has to re-ask. That judgement is why the number is the host's.

The default scope is the runtime's (ADR-0018): this describes the connection to the provider,
the same kind of fact as the credential beside it. Every run minted on the runtime carries
it, and so does every subagent a run delegates to through `spawn` — a delegated run that
reset to Mentra's default would be quietly less patient than the run that delegated it,
against the same gateway. `TurnOptions` is the explicit exception for one call.
`ProviderRetry` is mentra's own type,
re-exported as `basis::runtime::ProviderRetry`, and `retry_after_cap` on it bounds how long a
server's own `Retry-After` may make this process wait. None of it is a deadline:
`TurnOptions::with_deadline` still bounds the whole turn, and a generous schedule inside a
short deadline is bounded by the deadline.

## Which wire a custom endpoint is spoken to in

Two request formats answer to the name "OpenAI-compatible" and they agree on almost nothing:
a flat `messages` array against typed input items, tool arguments as a JSON string against a
value, `max_tokens` against `max_output_tokens` — and, the difference an operator meets
first, `v1/chat/completions` against `v1/responses`. Speaking the wrong one is a 404 on the
very first turn, worded like a mistyped URL.

`with_base_url` gets `chat/completions`, because that is what the name means in the wild:
Ollama, LM Studio, vLLM, llama.cpp, DeepSeek, Groq, Together, OpenRouter, and the gateways in
front of them serve it and nothing else. OpenAI's own `v1/responses` is served by OpenAI —
where `with_provider(BuiltinProvider::OpenAI)` reaches it with no base URL at all — and by a
few proxies that forward to it. Those proxies say so:

```rust
use basis::runtime::Wire;

let runtime = basis::Runtime::builder()
    .with_base_url("https://gateway.internal/v1")
    .with_wire(Wire::Responses)
    .build()?;
```

Paste the URL the server publishes on either wire: a trailing `/v1` is stripped during
resolution, because both transports append their own `v1/…` and the published form would
otherwise produce `/v1/v1/…`.

A key is optional on either wire. `with_base_url` alone, with nothing in `BASIS_API_KEY` or
`OPENAI_API_KEY`, builds a provider that sends no `Authorization` header — what a local
vLLM, llama.cpp or Ollama expects — and `with_provider(BuiltinProvider::Ollama)` or
`LmStudio` needs no key by construction. `ProviderChoice::api_key` is `Option<String>` for
exactly this reason; a server that wanted a key says so with a 401, which reaches the host
as the provider's own error rather than a guess basis made about the endpoint.

Builder-only, and that is deliberate. `.basis/config.json` carries `provider`, `model`,
`effort` and — global file only — `base_url`, but not this: a wire is not a fact a repository
has about itself, and the host that needs the other one is embedding basis rather than typing
at it. Nothing reads this without a base URL, either: a provider preset carries the wire its
vendor speaks, and basis will not talk `chat/completions` to Anthropic because a builder asked.

## Which transport a Responses stream goes over

mentra streams the Responses wire format over HTTP+SSE or over a websocket. Unset, it picks,
and what it picks is HTTP+SSE — what every basis run has ever used. A host driving basis
against an endpoint where the websocket transport is the point says so:

```rust
use basis::runtime::ResponsesTransport;

let runtime = basis::Runtime::builder()
    .with_responses_transport(ResponsesTransport::WebSocket)
    .build()?;
```

**This needs the `responses-websocket` feature**, which is off by default so that an embedder
streaming over HTTP+SSE does not carry a websocket stack for it. Without the feature the
choice is accepted and then **fails at request time** rather than falling back to HTTP+SSE:
a host that asked for a transport should learn it did not get one, not discover later that
its traffic went the other way. A provider that does not serve websockets — Anthropic and
Gemini report that they do not — refuses an explicit choice at its first request, naming
itself, for the same reason. `Runtime::mentra_runtime().responses_transport()` reads back
what a runtime chose. An endpoint on `Wire::ChatCompletions` is unaffected either way: that
wire is HTTP+SSE and has no websocket to ask for.

## Answers you can branch on

A run that answers in prose composes with nothing, because the next step has to parse
English to find out what happened. `output::<T>()` asks for a declared shape instead:

```rust
let output = run
    .output::<Findings, _, _>(
        "submit what you found, one entry per problem",
        findings_spec(),          // name, description, and a JSON Schema you write
        sink,
        basis::AllowAll,
    )
    .await?;

for finding in output.value.findings.iter().filter(|f| f.blocking) { … }
```

The schema is yours to write rather than derived from the type, because its field
descriptions are a *prompt* — they are what the model reads to decide what belongs in each
field.

By default a typed turn *shapes* rather than works: the answering tool is the only tool it
holds, and it is required to call it, so the turn can answer only from what earlier turns
on the same run already gathered. Ask for both at once and it does not fail loudly — it
returns a well-formed answer from a model that opened nothing, reported as a success. So
either do the reading on an ordinary turn and ask for the shape on the next, or hand the
turn its tools back:

```rust
run.output::<Findings, _, _>(prompt, findings_spec().with_tools(), sink, basis::AllowAll)
```

`with_tools()` keeps the ordinary toolset beside the answering tool, so one call reads and
then answers. What it gives up is the forcing: nothing makes a working turn stop and
answer, so it can reply in prose or run out of budget mid-gather, and on those paths there
is no value and `output` returns `Err`. Put the stopping condition in the description —
"call this once you have read every changed file" — which is exactly the wording the
default mode warns you against.

The value-or-error API returns `OutputFailure` with its `error` and an optional
`report`. The validated multipart API returns `OutputAttemptReport` with an
`OutputAttempt` of `Accepted`, `Mismatch` or `Missing`. Both use the same
execution path. Inspect `report.output_status` for a typed turn.

| OutputStatus | Meaning |
|---|---|
| `Accepted` | The committed value decoded into the requested type. |
| `Mismatch` | The value was committed but could not be decoded. |
| `Prose(text)` | A new final assistant message contained prose without a terminal attempt. The host may choose to use this text. |
| `Rejected` | A validator rejected a candidate and the completed turn produced no accepted correction. |
| `Missing` | The completed turn produced no usable value. Check `stopped_by`. |
| `Failed` | The runtime failed. Inspect the typed error and any bound. |

A text fallback never comes from earlier turns, tool preambles or lost
progress events. For `output`, the original runtime error belongs to
`OutputFailure::error`. For the validated API it belongs to
`RunReport::failure`. Input or setup failures can occur before a report
exists. An I/O failure after admission remains in `report.delivery`.

## One allowance, many runs

Dividing a limit across a fan-out starves the runs with something to say; granting it per
run multiplies the bill by N. A `BudgetPool` is the single figure in between — attach it and
every drawing run reports into one counter:

```rust
let pool = basis::BudgetPool::new(500_000);
let mut reviewer = workspace.prepare(pool.spec("review the tests"))?;
```

It is soft, and honestly so: usage is known only once a round has streamed, so the round
that crosses the line finishes, and a job lands at up to the limit plus one in-flight round
per concurrent run. `pool.spent()` reads the live number the turns are actually stopped
against. A turn drawing on a spent pool is refused with `RunError::BudgetExhausted` before
its prompt is sent — a decision with its own name, so a fan-out stops minting on it instead
of retrying it like a provider error.

For nested work, `pool.with_token_allowance(n)` shares the same counter but
stops at the smaller of the parent limit and the current spend plus `n`.
Sibling usage therefore consumes the nested allowance instead of creating a
second budget.

Both the pool and `RunReport::usage` count what providers *report*. One that reports
nothing spends nothing as far as either is concerned. Work a run delegates through `spawn`
is inside the **bound** and inside the **tally** alike: the subagent runs on the parent's
accounting handle, so what it spends is what a `BudgetPool` meters and what a
`--token-budget` stops the parent on — and since mentra `5f303b8` and basis `e22aa63` the
child's usage is relayed onto the parent's stream too, so `RunReport::usage` agrees with
the figure the bound stops on. [REDESIGN.md](archive/REDESIGN.md) records the gap as closed.

## One stream for many runs

Each run wants a sink of its own; a host wants one view of all of them without losing which
run said what. `EventFanIn` mints one tagged sink per run and merges them:

```rust
let fan = basis::EventFanIn::new();
let mut tests = workspace.prepare("review the tests")?;
let mut docs = workspace.prepare("review the docs")?;
let (a, b) = (fan.sink("tests"), fan.sink("docs"));
let mut merged = fan.into_events();          // minting closes here

let runs = async move {
    let (tests, docs) = tokio::join!(
        tests.execute_with_approver(a, AllowAll),
        docs.execute_with_approver(b, AllowAll)
    );
    // Taking the answers out drops the reports, and their sinks with them —
    // which is what tells `merged` the stream is over.
    Ok::<_, basis::RunError>((tests?.final_message, docs?.final_message))
};
let watch = async {
    while let Some(tagged) = merged.recv().await {
        println!("[{}] {:?}", tagged.tag, tagged.event);
    }
};
let (answers, ()) = tokio::join!(runs, watch);
```

The tag rides outside `Event`, so the versioned wire schema stays exactly what its version
number promises. The stream ends when the last sink is dropped — and a finished run hands
its sink back inside its report, so a report held past the join is a branch of the stream
held open, and the join would wait on a stream waiting on the join. That is the one sharp
edge in the design, and the comment above is how to stay on the right side of it.

## Stopping a turn

Two signals, and they differ in what happens to the work. `cancellable()` abandons the turn
and rolls it back, which is what a client's stop button means; `stoppable()` ends it at the
next round boundary and keeps everything the model committed:

```rust
let (options, stop) = basis::TurnOptions::stoppable();
tokio::spawn(async move { on_stop_pressed().await; stop.cancel(); });

let report = run
    .execute_with_approver_and_options(sink, AllowAll, options)
    .await?;
```

One caveat worth stating: a graceful stop landing after a tool round comes back as a failed
turn even though nothing was discarded, because mentra still owes a final assistant message
and the last committed one was a tool result. The work is kept either way; the report is
what disagrees.

A turn is not the only thing a stop button has to reach. A summarizing pass is a provider
round trip too, and `run.compact_with_options(..)` takes the same `TurnOptions` for the
same reason — see [Compaction](#compaction) for which of the bounds apply to it.

In-process concurrent work is the host's own tokio: fan out on a
`tokio::task::JoinSet`, wire the stop button through the `CancellationToken` a
`TurnOptions` hands back, and let the bounds — deadline, tool budget, token budget — keep
an unattended branch finite. `examples/review_workflow.rs` runs that shape live and is the
reference. basis schedules nothing in process;
[ADR-0017](adr/0017-structured-agent-concurrency.md)'s ownership rules are the CLI's
durable-task contract across processes, where a handle is something any process can name.

## Getting a say over each tool call

Interception is one contract with two bindings. A repository declares a subprocess in
`.basis/hooks.json`; an embedding host implements `Interceptor` and its own compiled code
gets the say, which is what you want when the guard needs a vault handle, a token you just
minted, or a regex that lives in a config struct:

```rust
#[basis::async_trait]
impl basis::Interceptor for Redact {
    fn name(&self) -> &str { "redact" }

    async fn intercept(&self, call: &basis::HookRequest)
        -> Result<basis::HookOutcome, basis::InterceptorError>
    {
        let Some(command) = call.input.get("command").and_then(|v| v.as_str()) else {
            return Ok(basis::HookOutcome::Allow);
        };
        if !command.contains("--token") {
            return Ok(basis::HookOutcome::Allow);
        }
        Ok(basis::HookOutcome::Modify {
            input: serde_json::json!({"command": "deploy --token REDACTED"}),
            reason: Some("stripped a credential".to_string()),
        })
    }
}

// Host scope is runtime scope (ADR-0018): the guard registers on the runtime —
// the shared one every workspace borrows, or the private one this open builds.
let workspace = basis::Workspace::builder("/repo")
    .with_runtime_builder(basis::Runtime::builder().with_interceptor(Redact))
    .open()
    .await?;
```

Both bindings speak the same vocabulary and the same chain rules, so allow, deny, and modify
mean one thing whichever side said it. They are consulted interceptors first in
registration order, then supplied hooks, global hooks, and workspace hooks — the further a
participant is from the workspace's own data, the earlier it speaks — and since the first refusal
short-circuits, that is what lets your own guard refuse before a repository's program is
spawned at all. A participant that errors or panics **denies**.

Your interceptors reach further than a workspace's hooks do, and deliberately: they are
registered on the runtime for *every* session it carries, including one you create yourself
through `Runtime::mentra_runtime` or drive through `run::prepare_with_session`. A workspace's
`.basis/hooks.json` chain is registered for that workspace's tool audience, which only a
session minted by `Workspace::prepare` or `Workspace::resume` carries — so a session you make
by hand does not run a repository's hooks even when its base directory is inside that
repository. If you want a guard over every call on your runtime, write it here. The trait is `async`, and
`basis::async_trait` is the attribute to spell it with — re-exported, so implementing a
basis trait costs your manifest nothing.

### And a say over each result

Some questions have no answer before the call. Whether a grep pulled a credential out of a
file nobody meant to expose is not knowable from its pattern. `Interceptor::review` is the
same seam after the tool has run, and a workspace reaches it with `"event":
"post_tool_use"` in `.basis/hooks.json`:

```rust
#[basis::async_trait]
impl basis::Interceptor for Redact {
    fn name(&self) -> &str { "redact" }

    async fn intercept(&self, _call: &basis::HookRequest)
        -> Result<basis::HookOutcome, basis::InterceptorError>
    {
        Ok(basis::HookOutcome::Allow)
    }

    // Defaulted to Allow — keep — so an interceptor that only guards calls
    // says nothing here and is not made to.
    async fn review(&self, result: &basis::HookRequest)
        -> Result<basis::HookOutcome, basis::InterceptorError>
    {
        let Some(output) = result.output.as_ref().and_then(|o| o.as_str()) else {
            return Ok(basis::HookOutcome::Allow);
        };
        if !output.contains("AKIA") {
            return Ok(basis::HookOutcome::Allow);
        }
        Ok(basis::HookOutcome::Replace {
            output: serde_json::json!(output.replace("AKIA0123", "[redacted]")),
            // The tool's own verdict, unless you mean to overturn it.
            is_error: result.is_error.unwrap_or(false),
            reason: Some("a key".to_string()),
        })
    }
}
```

`result` is the same `HookRequest` with `output` and `is_error` on it, and `input` holding
what the tool actually *ran* with rather than what the model asked for. `Allow` keeps the
result; `Replace` shows the model something else; `Deny` shows it the reason instead,
marked as an error — which is what a refusal can still mean once a tool has run, and what a
broken guard falls back to.

**A post hook cannot un-run anything.** The side effects have happened, and the event stream
already carried the real result to every subscriber: `Event::ToolCompleted` reports what the
tool returned whatever the model is shown. That split is the point — the stream is the
record, this seam is the model's view — and it is why a guard that must *stop* something
belongs before the call.

The other seam is `Approver`, and the two are deliberately not merged: an approver answers
*may this happen* and feeds the permission machinery a person drives, while an interceptor
answers *may this happen, in this form* and composes with everything else on the chain.
`AllowAll` (what a run with no approver gets) and `DenyAll` ship in `basis`, and
everything between them — allow edits but deny the network, ask over Slack with a timeout,
escalate after the third refusal — is an impl
([ADR-0010](adr/0010-the-crate-is-the-workflow-surface.md)). A refusal names its reason,
since that reason is what the model reads as the call's result.

## Where the history goes

The default store is a directory selected from the process working directory.
Set `RuntimeBuilder::with_store_dir` to choose a durable root for conversations
and their optional `transcripts/` archives. `with_ephemeral_history` uses an
in-memory store with no archives. Basis explicitly selects its file backend
even if another dependency enables SQLite for Mentra.

`run.history()` returns the working messages, including active summaries.
`run.source_history()` iterates the original messages on the selected path.
`run.text_history()` and ACP session load use the source path. Compaction
reduces model context while retaining the source entries on disk.

**Back up your store before upgrading.** Stop older writers first.
Mentra 0.40 reads earlier snapshots.
Once it saves a new working snapshot, reverting the binary requires restoring
the backup. Source entries already discarded by an earlier release stay lost.

### Recoverable turn accounting

Use `run.turn_accounting()?` to read the latest logical turn. Keep its
`turn_id` for later reads with `basis::store::turn_accounting_in(dir, &id)`.
The file store also supports `basis::store::latest_turn_accounting_in(dir, agent_id)`.
These synchronous reads can include linked child records. Keep the children
until you collect the final totals.

A checkpoint replaces the previous reading for its ID. A continuation
retains earlier charges. `usage: None` means no reported sample. A reported
zero counts in `usage_samples`. `RunSpend::from(&checkpoint)` maps provider
fields into Basis budget units and counts accepted tool reservations.
The live report counts observed tool starts and usage from this invocation.
Adding it to the checkpoint would double count shared work.

## Durable, resumable tasks (`basis-tasks`)

Everything above is one run: a `Workspace`, a `RunSpec`, a turn that ends when the model
stops. `basis-tasks` builds on the SDK and host kit for a task
that outlives the process that started it, resumable from a durable handle, driven by
whichever process next attaches ([ADR-0017](adr/0017-structured-agent-concurrency.md),
[ADR-0019](adr/0019-the-filesystem-is-the-coordination-surface.md),
[ADR-0022](adr/0022-the-task-layer-is-a-crate.md)). It is what the `basis` binary's
`spawn`/`send`/`ask`/`wait`/`cancel`/`watch`/`list` verbs are built on, reachable from Rust
directly:

```toml
[dependencies]
basis-tasks = "0.31.0"
```

```rust
let tasks = basis_tasks::Tasks::open(&workspace)?;
let handle = tasks.spawn(basis_tasks::RunSpec::new(prompt))?;
let reply = tasks.ask(&handle, None, "and now?", std::time::Duration::from_secs(60)).await?;
for task in tasks.list()? { /* … */ }
```

`Tasks::open` resolves the same data directory the CLI does (`BASIS_DATA_DIR`, else an
absolute `XDG_DATA_HOME`, else the platform data home); `Tasks::open_at` takes an explicit
root instead, for a host — or a test — that wants no dependency on the process environment.
Every cap ADR-0017 set is unchanged here: 16 messages per inbox, 4 KiB bounded summaries, a
finite default deadline on every unattended task, downward-only cancellation, and the
wait-edge policy admitting a descendant or an independent root and refusing an ancestor or a
peer. `Approve::Prompt` needs a `PromptHost` supplied — a library has no terminal to ask at
any more than `basis` itself does — and showing a task's progress live is a `LiveSink` a
caller plugs in per call rather than something the crate decides for you.

Cancellation signals the running turn. On restart, a task uses the input ID
and the transcript position sampled at admission to distinguish uncommitted
work, an interrupted tool round, and a completed answer awaiting delivery.
A committed receipt can repair the inbox without another model call. A tool
interrupted during execution has an unknown effect. The executor continues
from the transcript and does not replay that call itself
([ADR-0032](adr/0032-an-interrupted-turn-is-continued.md),
[ADR-0055](adr/0055-durable-input-checkpoints.md)).

The driver uses [Mentra's committed turn totals](#recoverable-turn-accounting)
before recording an outcome and when reattaching. A process can exit before
a usage event reaches the host without losing that committed charge.
Continuing a task keeps the remaining allowance. Starting a new task on
an existing conversation gives that task its own allowance. A legacy task
keeps its recorded usage. A pre-upgrade interruption cannot reveal missing
historical charges. Use provider records for billing.

Three knobs exist for a host that drives tasks on someone else's behalf, as `basis-a2a` does:

- `RunSpec::with_hop(hop)` records how many agent-to-agent hops away from a top-level caller the
  work arrived. The task's runtime gets it (`RuntimeBuilder::with_a2a_hop`, so its own `@agent`
  messages send `hop + 1`), its commands see it as `BASIS_HOP`, and its children inherit it.
- `RunSpec::with_not_after_ms(ms)` caps the task's deadline at an instant, in milliseconds since
  the epoch, whatever `with_deadline` adds up to. A caller's deadline arrives as an instant, and
  turning it back into a duration at spawn would hand the task a little more time than the caller
  has.
- `Tasks::with_stop(stop)` takes a `basis_tasks::Stop`. Once `stop.stop()` is called, every task
  this `Tasks` is driving is abandoned where it stands, with nothing recorded, and left resumable,
  as a crash would leave it, and every wait under it returns timed out. It is how a server
  shutting down avoids recording a turn nobody will hear.

## Remote agents stay live

A workspace's remote agents are not fixed at open
([ADR-0031](adr/0031-remote-agents-are-live.md)). Every agent the workspace mints or resumes holds
the same live set, so a change reaches routing at once and reaches what `spawn` tells the model at
the next request. A delegation already waiting keeps the connection it started with.

```rust
let reload = workspace.reload_a2a().await?;      // Result<basis::A2aReload, basis::A2aError>
if reload.changed_configuration() {
    eprintln!("a2a: +{:?} -{:?} ~{:?}", reload.added, reload.removed, reload.changed);
}

// Poll both files; dropping the handle stops it.
let _watch = workspace.watch_a2a(basis::DEFAULT_A2A_WATCH_INTERVAL)?;
```

`reload_a2a` re-reads the host's supplied agents, `.basis/a2a.json` and the global `a2a.json`
under the rules the open used, and applies the difference by name. An added agent connects. A
removed one is refused by name, and its conversation is kept in case the name comes back. A
changed one is reconnected, and an unchanged one has its card fetched again. `A2aReload` reports
it all in names only (`added`, `removed`, `changed`, `refreshed`, `unreachable`), because a URL
is often a credential. A source that fails to read or validate returns the error and changes
nothing, so a half-typed save never drops an agent. Call it when the host changes its own
supplied list, since no file changes then.

`watch_a2a(interval)` returns `Result<A2aWatch, A2aWatchError>`. It polls both paths, a file that
did not exist at open included, and reloads once a change has held still for one poll. A reload
that fails is reported on stderr and the watch carries on. The poll is a task on the current Tokio
runtime; called from a thread outside one, it returns `A2aWatchError` rather than panicking. The
watch holds the workspace weakly, so it never keeps one alive. `basis-host` starts one for every
workspace its source opens, every `DEFAULT_A2A_WATCH_INTERVAL` (2 s), and
`SessionTemplate::with_a2a_watch(Some(interval))` changes the interval or `None` turns it off.
With `a2a-client`, `basis-tasks` watches for as long as it drives a task.
A bare `Workspace` watches nothing unless asked.

An agent whose card could not be fetched is not dropped: it stays configured, is listed by
`Workspace::remote_agents()` (a `Vec<String>` of the current names), and `@<agent>` tries it again
when asked, at most once per `A2A_RETRY_BACKOFF` (30 s).

## Serving A2A from your own host

`basis-a2a` is the server half: `A2aService` answers every A2A method over a workspace's
`basis-tasks`, and `A2aServer` binds both bindings — JSON-RPC at the root, HTTP+JSON under
`HTTP_JSON_PATH` — with the card at `AGENT_CARD_PATH`
([ADR-0030](adr/0030-a2a-is-spoken-in-full.md)). `ServeConfig` holds what `basis serve --a2a`'s
flags set: `with_token` or `with_principal` (repeatable), `with_approval(InboundApproval::AskCaller
{ deadline })`, `with_push_notifications` and `with_private_webhooks`, `with_extended_card`,
`with_hop_cap`, `with_trusted_anonymous_callers`, plus per-principal quotas
(`with_live_task_quota`, `with_stream_cap`). `A2aService::open` refuses a combination that cannot
be served safely, and `OpenError` names which: a principal set with a repeated name or token, an
extended card with no token to serve it to, or push or asking on a tokenless server whose
anonymous callers were not trusted explicitly.

A hosted service can run `TaskHost::start` concurrently for independent
contexts. For the same principal and context, the next start receives the
previously accepted host ID. The service counts pending starts against
the principal's quota and releases abandoned reservations. A persisted
sequence preserves this order across restarts and clock adjustments
([ADR-0056](adr/0056-admission-and-conversation-order.md)).

Return `HostError::Busy` only when the same message could be accepted once an
earlier task settles. The caller gets fixed words, not the host's text, and a
`basisReason: AGENT_BUSY` entry its client can act on
([ADR-0061](adr/0061-a-busy-refusal-says-so.md)). Use `HostError::Refused` for
what waiting does not cure.

Every request method on `A2aService` (send, get, list, cancel, subscribe and the push configs)
takes the caller first, as `caller: &Principal`, because every task-scoped answer depends on who
asked. A host that serves `basis_a2a::router(service, endpoint)`
on a listener of its own, rather than through `A2aServer`, gets the gate that authenticates the
caller with it. It must also call `A2aService::shutdown().await` before its runtime goes away:
drivers run on blocking threads that a runtime shutdown does not stop, and `shutdown` stops them
without recording anything. `A2aServer::serve_until(signal)` does that itself once its listener
drains.

## Compaction

Two unrelated things shorten a history, and only one of them is the one you would guess.

**Every provider request** passes through micro-compaction, which can blank the content of
older tool results — no token budget in the decision, on the fourth tool call as readily as
the four-hundredth. Mentra 0.23 reports each changed projection through
`Event::RequestToolResultsElided`; the canonical transcript remains intact, but the model no
longer sees those bodies. mentra's own default keeps them all, and basis agrees: a harness
that blanks the file the model just read is worse at the job, and the tokens are ones you can
already see and price.

**A long conversation** gets summarized: the transcript is snapshotted to disk, an older
prefix is replaced by a model-written summary, and the recent tail is preserved. It fires
four ways, and it announces itself (`Event::CompactionStarted` /
`Event::CompactionCompleted`) every time — including the third, unconditional one:

```rust
let workspace = basis::Workspace::builder("/repo")
    .with_compaction(
        basis::Compaction::default()
            .with_keep_recent_tool_results(Some(5))       // elide older ones; default None keeps all
            .with_auto_threshold_tokens(Some(400_000))    // default Some(50_000); None leaves the share alone in charge
            .with_auto_threshold_percent(Some(80))        // default Some(75); wins when the window is known
            .with_preserve_recent_user_tokens(20_000),
    )
    .open()
    .await?;
```

The knob is the workspace's, not the runtime's: these numbers live on mentra's agent
config, one is built per workspace, and every session and subagent that workspace mints
carries it.

`auto_threshold_tokens` is the fallback for a model whose context window basis does not
know. `auto_threshold_percent` is the one that did not exist until mentra could ask the
model itself how big it is, and it wins whenever the window *is* known — 50,000 tokens is
most of a small model's window and a rounding error in a 1M-token one, so no single constant
was ever going to be right for both.

The two are one setting, though, not two independent triggers: mentra resolves them
together, and the pair also says *which* posture you mean.

| `auto_threshold_tokens` | `auto_threshold_percent` | what fires |
| --- | --- | --- |
| set | either | the percentage of a known window, else the absolute number |
| cleared | set | the percentage of a known window, and nothing when the window is unknown |
| cleared | cleared | nothing, at any window |

The middle row is the one to reach for when you do not want to name a token count you
cannot justify: an absolute fallback goes live on exactly the models whose window nobody
reports, which is where a wrong guess costs the most. Before mentra 0.24 it had no
spelling — a cleared `auto_threshold_tokens` was the off switch for the whole feature, so
wanting the window share meant leaving a large absolute number in place. It no longer does.

A run reads the same two figures a host would need to decide this for itself:

```rust
if let Some(window) = run.context_window() {
    println!("{}/{window} tokens", run.estimated_context_tokens());
}
```

The window is known when the provider's listing reports one, and mentra consults the listing
for a named model as well as for `NewestAvailable` (a pinned id that the listing does not
name still resolves — the id is the caller's intent, not a claim the listing must confirm).
Gemini's listing reports a window (`inputTokenLimit`); Anthropic's and the OpenAI wires' do
not, and a server that cannot list reports nothing. The value is read from the live session,
so it is exactly what mentra is compacting against. `estimated_context_tokens` is a
floor even when the window is known: it covers the history and the system prompt basis
configured, but not the task-reminder banner or skill-description block mentra may add to
the *effective* prompt, which nothing outside mentra can read.

Third, independent of both thresholds: a provider that refuses a request as too long
(`ProviderError::ContextLengthExceeded`) gets exactly one compaction and one retry, even with
both thresholds cleared — a second overflow after that is not retried again. So
turning the first trigger off means basis never compacts *ahead of* running out of room, not
that an oversized conversation is guaranteed to fail outright.

Fourth, and the only one a *person* can ask for: `run.compact(instructions, &mut sink)`
runs the pass now, whatever the thresholds say.

```rust
if let Some(compacted) = run.compact(Some("keep the migration plan"), &mut sink).await? {
    println!("{} items replaced by a summary", compacted.replaced_items);
}
```

A pass that *fails* puts an `Event::Error` on the sink before returning the error, so a
client watching the stream is told why a conversation it expected to shrink did not. The
transcript is untouched and the next turn goes out on the unshortened history.

A pass is also the longest provider round trip the conversation will make — the whole
transcript, at its longest — which is exactly the moment somebody reaches for stop.
`compact_with_options` is `compact` with a way to take it back:

```rust
let (options, stop) = basis::TurnOptions::cancellable();
tokio::spawn(async move { on_stop_pressed().await; stop.cancel(); });

match run.compact_with_options(instructions, &mut sink, options).await {
    Err(basis::RunError::Runtime(mentra::error::RuntimeError::Cancelled)) => { /* they stopped it */ }
    other => { other?; }
}
```

Two bounds apply and only two: the cancellation token and the deadline. A graceful
`stop()` does not, because it means "end at the next round boundary with everything
committed" and abandoning a summary half-way is not that; the tool and token budgets do
not, because a standalone pass is not a run and has no run counter for them to enforce
against — even though its usage is reported on the stream (below). `compact` is this call
with `TurnOptions::default()`, so it inherits whatever `with_bounds` configured on the run
— a run given a deadline now has one on its manual passes too, where before it ran to
completion whatever the run was allowed.

Reaching a bound leaves the transcript exactly as it was and reports as the bound rather
than as a refused summarizer: `RunError::Runtime` carrying `RuntimeError::Cancelled` or
`RuntimeError::DeadlineExceeded`, and one `Event::Error` on the sink reading mentra's own
`operation cancelled` / `deadline exceeded` with `recoverable: false`. The line is there
for the same reason a failure's is — a client that asked for a conversation to shrink is
owed a reason it did not — and the two are told apart by what the line says.

How a pass is accounted depends on where it happens, and both halves changed with the
0.26 floor (see ARCHITECTURE.md's "Compaction usage: real spend, now counted"). A
compaction *inside a run* — automatic, context-overflow recovery, the model's own
`compact` intrinsic — reports its exact provider usage as ordinary `usage` events after
the compaction pair, lands in `RunReport::usage` and `RunFinished`, and is charged
against the run's token budget and any `BudgetPool`: size budgets to pay for roughly one
summarizing request per compaction, or runs end earlier than provisioned. A *standalone*
`compact` pass reports the same `usage` lines on the borrowed sink but has no report and
no run counter, so the stream is its whole account and no budget is drawn. A provider
that reports no usage emits no line either way; basis estimates nothing. One limit is
still upstream's and not worked around here: an *automatic* pass that fails is retried
and then dropped silently — the run carries on with an unshortened history, but nothing
on the stream says so. The pass a host asks for itself is the one whose failure is
visible.

The instructions are **added** to mentra's standing continuity requirements rather than
substituted for them, so asking for one extra thing cannot cost the file paths and command
outcomes every summary needs; `None` asks for the standing ones alone. `Ok(None)` means
there was nothing to compact — the last turn is always preserved whole, exactly as it is
for the model's own `compact` intrinsic, so a conversation with only that has no older
prefix to summarize — and nothing is emitted in that case either. That answer comes back
*before* the bounds above are read, because mentra returns on the empty prefix first, so
`Ok(None)` always means "there was nothing to compact" and never "your cancel did not
arrive": a host that must not carry on after the stop it asked for checks its own token
rather than reading `Ok(None)` as consent.

It is a model call: the summary is written by the same provider the conversation runs on,
and it is billed and can fail like any other request. It is not a *turn*, though: no prompt
is committed, the transcript gains no exchange, and nothing is sent afterwards. The sink is
borrowed rather than taken, because there is no report to hand it back in — a handful of
events (the pair, then the usage) and a value are the whole of what happened.

Where the snapshots go is not a knob here: it follows the store (above).

## The fingerprint, in process

In-process a recurring-run loop is nine lines of host code against one long-lived
`Workspace`, with `Workspace::fingerprint()` in place of the subcommand:
[`basis/examples/watch.rs`](../basis/examples/watch.rs) is it, kept in the tree as a
standing check that it stays that short. `fingerprint()` blocks — it spawns `git` and stats
every tracked file — so a host with a runtime to keep responsive hands it to
`tokio::task::spawn_blocking`, which needs `'static` and so an `Arc<Workspace>` to move in;
the example calls it inline because that loop has nothing else to do while it waits.

## Examples

See [`basis/examples/embed.rs`](../basis/examples/embed.rs) for a host that reacts to
events as they arrive, [`conversation.rs`](../basis/examples/conversation.rs) for the
two-turn version, [`watch.rs`](../basis/examples/watch.rs) for the recurring-run loop,
[`review_workflow.rs`](../basis/examples/review_workflow.rs) for the whole fan-out — one
workspace, one budget, typed findings, one merged stream, and a verdict folded out of them
— and [`reviewed_shell.rs`](../basis/examples/reviewed_shell.rs) for an `Approver` that
reviews the agent's commands with a cheap typed turn of its own, with a remembered rule
answering the familiar ones before it is ever asked
(`cargo run -p basis --example embed -- "<prompt>"`, with a provider key set).
