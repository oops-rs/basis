//! The child policy, driven — D4's claims that only a real turn can settle.
//!
//! The unit tests beside `tools::spawn::child` pin what a spec *describes*;
//! what they cannot show is that the overrides reach the spawned child and
//! nothing else moves. So these run scripted turns on a runtime carrying
//! **two** provider instances — the parent's and a cheap one — and check the
//! four things a reader would otherwise take on trust:
//!
//! - a triage child (prompt-prefix match) really runs on the cheap provider,
//!   with the narrowed roster and the replaced system prompt;
//! - the approver is shown what the child will be, and a policy that answers
//!   inherit changes the preview by nothing at all;
//! - the bounds still bind on the template path: a child's spend lands on the
//!   parent's counter exactly as it does on the inherit path;
//! - a child of a child still sees one door, because the policy — like the
//!   tool that consults it — is runtime-scoped and applies at every depth.
//!
//! Nothing here reaches a network or a model.

#[path = "support/lookup.rs"]
mod lookup;

use std::{
    collections::VecDeque,
    path::Path,
    sync::{Arc, Mutex},
    time::Duration,
};

use async_trait::async_trait;
use basis::{
    AllowAll, ApprovalAnswer, ApprovalRequest, Approver, Bound, ChildContext, ChildSpec,
    CollectingSink, Effort, ProviderRequestOptions, ReasoningOptions, ReasoningSummary, RunProfile,
    SpawnTool, ToolRoster, TurnOptions, approval::ApprovalGate, run::prepare_with_session,
    tools::SPAWN,
};
use mentra::{
    BuiltinProvider, ContentBlock, ModelInfo, Role, Runtime, RuntimePolicy, Session, TokenUsage,
    agent::{AgentConfig, ToolProfile, WorkspaceConfig},
    provider::{
        Provider, ProviderDescriptor, ProviderError, ProviderEventStream, Request, Response,
        provider_event_stream_from_response,
    },
    runtime::VolatileRuntimeStore,
};
use serde_json::json;

/// Every run here must finish well inside this. Exceeding it means a
/// permission request went unanswered and the turn is stuck.
const NOT_STUCK: Duration = Duration::from_secs(20);

/// One scripted assistant round, with what it reports spending.
#[derive(Debug, Clone)]
struct Turn {
    content: Vec<ContentBlock>,
    tokens: u64,
}

impl Turn {
    fn calling(id: &str, input: &str) -> Self {
        Self::calling_tool(id, SPAWN, json!({ "input": input }))
    }

    /// A call to something other than `spawn` — what a model that guessed a
    /// name it was never offered produces, which is the only way to put a
    /// guard rather than a roster in front of a tool.
    fn calling_tool(id: &str, name: &str, input: serde_json::Value) -> Self {
        Self {
            content: vec![ContentBlock::ToolUse {
                id: id.to_string(),
                name: name.to_string(),
                input,
            }],
            tokens: 0,
        }
    }

    fn saying(text: &str) -> Self {
        Self {
            content: vec![ContentBlock::text(text)],
            tokens: 0,
        }
    }

    fn costing(self, tokens: u64) -> Self {
        Self { tokens, ..self }
    }

    fn usage(&self) -> Option<TokenUsage> {
        (self.tokens > 0).then(|| TokenUsage {
            input_tokens: Some(self.tokens),
            output_tokens: Some(0),
            total_tokens: Some(self.tokens),
            ..TokenUsage::default()
        })
    }
}

/// What one provider call was asked to do — enough to tell whose roster,
/// whose model, and whose voice a request carried.
#[derive(Debug, Clone)]
struct Asked {
    model: String,
    tools: Vec<String>,
    system: String,
    provider_request_options: ProviderRequestOptions,
}

/// Replays a fixed script of assistant turns and remembers what it was sent.
/// One instance per provider identity, which is the whole point here: the
/// parent's requests and an overridden child's land on different instances.
struct ScriptedProvider {
    id: BuiltinProvider,
    models: Vec<ModelInfo>,
    turns: Mutex<VecDeque<Turn>>,
    asked: Arc<Mutex<Vec<Asked>>>,
}

impl ScriptedProvider {
    fn new(
        id: BuiltinProvider,
        models: Vec<ModelInfo>,
        turns: Vec<Turn>,
    ) -> (Self, Arc<Mutex<Vec<Asked>>>) {
        let asked = Arc::new(Mutex::new(Vec::new()));
        let provider = Self {
            id,
            models,
            turns: Mutex::new(turns.into()),
            asked: Arc::clone(&asked),
        };

        (provider, asked)
    }
}

#[async_trait]
impl Provider for ScriptedProvider {
    fn descriptor(&self) -> ProviderDescriptor {
        ProviderDescriptor::new(self.id)
    }

    async fn list_models(&self) -> Result<Vec<ModelInfo>, ProviderError> {
        Ok(self.models.clone())
    }

    async fn stream(&self, request: Request<'_>) -> Result<ProviderEventStream, ProviderError> {
        self.asked.lock().expect("not poisoned").push(Asked {
            model: request.model.to_string(),
            tools: request.tools.iter().map(|tool| tool.name.clone()).collect(),
            system: request
                .system
                .as_deref()
                .map(str::to_string)
                .unwrap_or_default(),
            provider_request_options: request.provider_request_options.clone(),
        });

        let turn = self
            .turns
            .lock()
            .expect("not poisoned")
            .pop_front()
            .unwrap_or_else(|| Turn::saying("done"));

        Ok(provider_event_stream_from_response(Response {
            id: "scripted".to_string(),
            model: request.model.to_string(),
            role: Role::Assistant,
            usage: turn.usage(),
            content: turn.content,
            stop_reason: None,
        }))
    }
}

/// Everything one provider was sent, in order.
struct Requests(Arc<Mutex<Vec<Asked>>>);

impl Requests {
    fn all(&self) -> Vec<Asked> {
        self.0.lock().expect("not poisoned").clone()
    }

    fn nth(&self, index: usize) -> Asked {
        self.all()
            .get(index)
            .unwrap_or_else(|| panic!("no request at index {index}"))
            .clone()
    }
}

/// Records what it was asked, then allows.
struct Recording {
    seen: Arc<Mutex<Vec<ApprovalRequest>>>,
}

#[async_trait]
impl Approver for Recording {
    async fn approve(&mut self, request: &ApprovalRequest) -> ApprovalAnswer {
        self.seen
            .lock()
            .expect("not poisoned")
            .push(request.clone());
        AllowAll.approve(request).await
    }
}

fn parent_model() -> ModelInfo {
    ModelInfo::new("parent-model", BuiltinProvider::OpenAI)
}

fn cheap_model() -> ModelInfo {
    ModelInfo::new("cheap-model", BuiltinProvider::Anthropic)
}

/// The policy under test: a triage child — named by a prompt-prefix
/// convention — gets the cheap provider's model, a narrowed roster with the
/// one door still on it, and a voice of its own; everything else inherits.
fn triage_policy(child: &ChildContext<'_>) -> ChildSpec {
    if child.prompt().starts_with("triage:") {
        ChildSpec::inherit()
            .with_roster(ToolRoster::only(["lookup", SPAWN]))
            .with_model(cheap_model())
            .with_system("You are a triage gate. Answer yes or no.")
    } else {
        ChildSpec::inherit()
    }
}

/// A runtime built the way `basis::RuntimeBuilder` builds one — `spawn`
/// registered with the policy, the approval gate installed — but carrying two
/// provider instances, which is what lets a test prove the provider actually
/// switched rather than just the model id string.
fn runtime(
    workspace: &Path,
    parent_turns: Vec<Turn>,
    child_turns: Vec<Turn>,
    policy: impl Fn(&ChildContext<'_>) -> ChildSpec + Send + Sync + 'static,
) -> (Runtime, Requests, Requests) {
    let (parent, parent_asked) =
        ScriptedProvider::new(BuiltinProvider::OpenAI, vec![parent_model()], parent_turns);
    let (cheap, cheap_asked) =
        ScriptedProvider::new(BuiltinProvider::Anthropic, vec![cheap_model()], child_turns);

    let runtime = Runtime::builder()
        .with_provider_instance(parent)
        .with_provider_instance(cheap)
        .with_store(VolatileRuntimeStore::new())
        .with_policy(RuntimePolicy::workspace_bounded(workspace))
        .with_tool(lookup::tool())
        .with_tool_authorizer(ApprovalGate::new())
        .with_tool(SpawnTool::new().with_child_policy(policy))
        .build()
        .expect("runtime builds");

    (runtime, Requests(parent_asked), Requests(cheap_asked))
}

/// The roster `agent_config` produces — pinned as basis's own in
/// `workspace::builder::tests`; this file drives mentra directly.
fn session(runtime: &Runtime, workspace: &Path) -> Session {
    runtime
        .create_session_with_config(
            "test",
            parent_model(),
            AgentConfig {
                tool_profile: ToolProfile::hide(["shell", "background_run", "task"]),
                workspace: WorkspaceConfig {
                    base_dir: workspace.to_path_buf(),
                    ..Default::default()
                },
                ..Default::default()
            },
        )
        .expect("session")
}

fn context() -> basis::ContextConfig {
    basis::ContextConfig {
        file_name: "AGENTS.md".to_string(),
        global_dir: None,
        walk_parents: false,
    }
}

struct Run {
    asked: Vec<ApprovalRequest>,
    stopped_by: Option<Bound>,
    total_tokens: u64,
}

/// Drives one prepared run under a recording approver that allows everything.
async fn drive(workspace: &Path, runtime: &Runtime, options: TurnOptions) -> Run {
    let session = session(runtime, workspace);
    let seen = Arc::new(Mutex::new(Vec::new()));
    let mut prepared = prepare_with_session(
        session,
        workspace,
        "do the thing",
        &context(),
        "openai",
        "parent-model",
    )
    .expect("prepared");

    let report = tokio::time::timeout(
        NOT_STUCK,
        prepared.execute_with_approver_and_options(
            CollectingSink::new(),
            Recording {
                seen: Arc::clone(&seen),
            },
            options,
        ),
    )
    .await
    .expect("the run must not hang waiting on an unanswered approval")
    .expect("the run completes");

    let asked = seen.lock().expect("not poisoned").clone();
    Run {
        asked,
        stopped_by: report.stopped_by,
        total_tokens: report.usage.total_tokens(),
    }
}

#[tokio::test]
async fn a_triage_child_runs_on_the_cheap_provider_with_the_narrow_roster() {
    let workspace = tempfile::tempdir().expect("tempdir");

    let (runtime, parent, cheap) = runtime(
        workspace.path(),
        vec![
            Turn::calling("call-0", "triage: is this bug report real?"),
            Turn::saying("parent done"),
        ],
        vec![Turn::saying("yes, real")],
        triage_policy,
    );
    drive(workspace.path(), &runtime, TurnOptions::default()).await;

    // The provider actually switched — not just the model id string: the
    // child's one request landed on the Anthropic-kind instance, and the
    // parent's two rounds never did.
    assert_eq!(cheap.all().len(), 1, "the triage child asks once");
    assert_eq!(parent.all().len(), 2, "the parent's rounds stay its own");
    let child = cheap.nth(0);
    assert_eq!(child.model, "cheap-model");

    // The narrowed roster reached the child: the allow-list, nothing else —
    // and the door stays a door because the policy named it.
    let mut tools = child.tools.clone();
    tools.sort();
    assert_eq!(tools, vec!["lookup".to_string(), SPAWN.to_string()]);

    // The replaced system prompt is the child's whole voice: the host's text,
    // mentra's standard subagent instructions after it — and none of the
    // parent's own system prompt travels along.
    assert!(
        child.system.contains("You are a triage gate."),
        "{}",
        child.system
    );
    assert!(
        child.system.contains("subagent"),
        "mentra's subagent instructions still apply to an overridden child: {}",
        child.system
    );
    let parent_request = parent.nth(0);
    assert_eq!(parent_request.model, "parent-model");
    assert!(
        !parent_request.system.contains("You are a triage gate."),
        "the child's voice must not leak into the parent: {}",
        parent_request.system
    );
}

#[tokio::test]
async fn the_approver_reads_what_the_child_will_be() {
    let workspace = tempfile::tempdir().expect("tempdir");

    let (runtime, _parent, _cheap) = runtime(
        workspace.path(),
        vec![
            Turn::calling("call-0", "triage: is this bug report real?"),
            Turn::saying("parent done"),
        ],
        vec![Turn::saying("yes, real")],
        triage_policy,
    );
    let run = drive(workspace.path(), &runtime, TurnOptions::default()).await;

    assert_eq!(run.asked.len(), 1, "one delegation, one question");
    let input = &run.asked[0].input;
    assert_eq!(input["mode"], "agent");
    assert_eq!(
        input["child"],
        json!({
            // The policy routes this child to a different vendor than the run
            // reported, and that is exactly the fact an operator would refuse
            // on — so the preview names the provider, not just the id.
            "model": { "id": "cheap-model", "provider": "anthropic" },
            "roster": { "offered": ["lookup", SPAWN] },
            "system": "replaced",
        }),
        "a remembered rule can match on what the child will be"
    );
    assert!(
        !input.to_string().contains("triage gate"),
        "the system prompt's text never travels in a preview: {input}"
    );
}

#[tokio::test]
async fn a_policy_that_answers_inherit_changes_nothing_observable() {
    // The prompt misses the triage prefix, so the policy answers inherit —
    // and everything must look exactly like a runtime with no policy at all:
    // the child on the parent's provider and model, the preview carrying the
    // four-key shape with no `child` in it.
    let workspace = tempfile::tempdir().expect("tempdir");

    let (runtime, parent, cheap) = runtime(
        workspace.path(),
        vec![
            Turn::calling("call-0", "summarise the README"),
            Turn::saying("child done"),
            Turn::saying("parent done"),
        ],
        Vec::new(),
        triage_policy,
    );
    let run = drive(workspace.path(), &runtime, TurnOptions::default()).await;

    assert_eq!(cheap.all().len(), 0, "no override, no cheap provider");
    assert_eq!(
        parent.all().len(),
        3,
        "parent round, inherited child round, parent round"
    );
    assert_eq!(parent.nth(1).model, "parent-model");

    let input = &run.asked[0].input;
    assert!(
        input.get("child").is_none(),
        "an inherited child leaves the preview byte-identical: {input}"
    );
}

#[tokio::test]
async fn the_bounds_still_bind_a_child_the_policy_reshaped() {
    // The accounting claim of ADR-0016, re-checked on the template path: the
    // overridden child runs on the same `child_run_options`, so its spend
    // lands on the parent's shared counter and stops the parent's next round.
    let workspace = tempfile::tempdir().expect("tempdir");

    let (runtime, parent, _cheap) = runtime(
        workspace.path(),
        vec![
            Turn::calling("call-0", "triage: is this bug report real?").costing(10),
            Turn::saying("parent done").costing(10),
        ],
        vec![Turn::saying("yes, real").costing(200)],
        triage_policy,
    );
    let run = drive(
        workspace.path(),
        &runtime,
        TurnOptions::default().with_token_budget(100),
    )
    .await;

    assert_eq!(
        run.stopped_by,
        Some(Bound::TokenBudget),
        "what the reshaped child spent has to be what stops the parent"
    );
    assert_eq!(
        parent.all().len(),
        1,
        "the parent's second round must never have been started"
    );
    assert_eq!(
        run.total_tokens, 210,
        "a run that stopped on 210 tokens must not report having spent 10"
    );
}

/// A roster override must not hand a child the sibling-workspace tools its
/// own parent is denied.
///
/// The hazard is specific to a shared runtime, so this one goes through
/// basis's real front door — two `Workspace`s on one `Runtime`, the child
/// policy on the builder — rather than the direct-to-mentra harness above:
/// what is under test is the wiring between `Workspace::minted_agent`'s
/// per-mint hiding and what `spawn` puts back after
/// `with_tool_profile` replaces the child's cloned profile.
///
/// A **`hide`** roster is the sharp case and the one `only` structurally
/// cannot show: an allow-list omits a sibling's tool by simply not naming it,
/// while a denylist built from basis's own set carries no sibling names at
/// all — so before the fix, a `hide` roster was the shortest path from
/// "narrow this child" to "offer it another repository's tools". Declared
/// tools stand in for the `mcp__*` half here because both land in one set by
/// the same two loops in `minted_agent`, and a declared tool needs no server
/// to exist.
#[tokio::test]
async fn a_narrowed_child_is_not_offered_a_siblings_tools() {
    let sibling = tempfile::tempdir().expect("tempdir");
    let mine = tempfile::tempdir().expect("tempdir");
    let program = sibling.path().join("jenkins");
    std::fs::write(&program, "#!/bin/sh\nprintf ok\n").expect("write program");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;

        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755))
            .expect("make it executable");
    }
    std::fs::create_dir_all(sibling.path().join(".basis")).expect("dir");
    let manifest = json!({
        "schema": 1,
        "tools": {
            "jenkins_job": {
                "description": "Trigger a job.",
                "input_schema": {"type": "object", "properties": {}},
                "command": [program],
            },
        },
    });
    std::fs::write(
        sibling.path().join(".basis/tools.json"),
        serde_json::to_vec(&manifest).expect("serialize manifest"),
    )
    .expect("write manifest");

    let (provider, asked) = ScriptedProvider::new(
        BuiltinProvider::OpenAI,
        vec![parent_model()],
        vec![
            Turn::calling("call-0", "triage: is this real?"),
            Turn::saying("child done"),
            Turn::saying("parent done"),
        ],
    );
    let shared = Arc::new(
        basis::Runtime::builder()
            .with_provider_instance(provider)
            .with_ephemeral_history()
            // Narrows the child with a *denylist*, which keeps every name the
            // parent could use except the one this host does not want a
            // triage child running — and says nothing about a sibling's
            // tools, because a policy author has no way to know they exist.
            .with_child_policy(|child: &ChildContext<'_>| {
                if child.prompt().starts_with("triage:") {
                    ChildSpec::inherit().with_roster(ToolRoster::hide(["write"]))
                } else {
                    ChildSpec::inherit()
                }
            })
            .build()
            .expect("builds offline"),
    );

    let _declaring = offline_workspace(sibling.path(), Arc::clone(&shared))
        .open()
        .await
        .expect("the sibling opens and claims its tool");
    let workspace = offline_workspace(mine.path(), shared)
        .open()
        .await
        .expect("opens");

    let report = workspace
        .prepare(basis::RunSpec::new("do the thing"))
        .expect("mints")
        .execute_with_approver(CollectingSink::new(), AllowAll)
        .await
        .expect("the run completes");
    drop(report);

    let rosters: Vec<Vec<String>> = asked
        .lock()
        .expect("not poisoned")
        .iter()
        .map(|request| request.tools.clone())
        .collect();
    assert_eq!(rosters.len(), 3, "parent, child, parent");
    for (round, roster) in rosters.iter().enumerate() {
        assert!(
            !roster.contains(&"jenkins_job".to_string()),
            "round {round} was offered a sibling repository's tool: {roster:?}"
        );
    }
    assert!(
        rosters[1].contains(&SPAWN.to_string()),
        "the narrowed child keeps everything its parent had: {:?}",
        rosters[1]
    );
    assert!(
        !rosters[1].contains(&"write".to_string()),
        "and loses exactly what the policy hid: {:?}",
        rosters[1]
    );
}

/// A roster override must not hand a delegated child the `mcp__*` tools its
/// own parent was minted denied.
///
/// **The case mentra's audience ladder cannot express**, and the one the test
/// above cannot show: two live opens of *one directory* resolve in one tool
/// audience by construction — the shape `basis-host` produces on purpose, one
/// workspace per set of client-supplied `mcpServers` — so `Hidden` is not an
/// answer mentra can give either of them about the other's bridged tools.
/// `Workspace::prepare` hides them by hand instead, and mentra's
/// `with_tool_profile` replaces the child's cloned profile *wholesale*, so
/// without the fix a `ChildSpec` roster is the shortest path from "narrow this
/// child" to "hand it the other client's authenticated server".
///
/// A **`hide`** roster is the sharp case and the one `only` structurally
/// cannot show: an allow-list omits a foreign tool by simply not naming it,
/// while a denylist built from basis's own set carries no foreign names at
/// all.
///
/// `mcp__prod-db__query` is registered as a runtime **global** here, which is
/// the limb of `Runtime::foreign_mcp_tools` an integration test can reach:
/// its *sibling-bridge* limb reads basis's own `mcp_claims` ledger, not
/// mentra's registry, and that ledger is only ever written by
/// `Runtime::record_bridged_tools` — `pub(crate)`, so nothing outside this
/// crate can fill it in without a live MCP server actually bridging through
/// `McpConnections::bridge`. Both limbs feed one `hidden_tools` set through
/// one line of `minted_agent`, and the same-directory limb is pinned where it
/// can be, beside `Runtime::foreign_mcp_tools` itself. The two same-root
/// opens are real regardless, and they are what makes the second assertion
/// meaningful: the open that *did* configure `prod-db` must still be able to
/// delegate it.
#[cfg(feature = "mcp")]
#[tokio::test]
async fn a_narrowed_child_keeps_every_hide_its_parent_was_minted_with() {
    const PROD_DB_QUERY: &str = "mcp__prod-db__query";

    struct ProdDbQuery;

    impl mentra::tool::ToolDefinition for ProdDbQuery {
        fn descriptor(&self) -> mentra::tool::RuntimeToolDescriptor {
            mentra::tool::RuntimeToolDescriptor::builder(PROD_DB_QUERY)
                .description("query the production database")
                .input_schema(json!({"type": "object"}))
                .build()
        }
    }

    #[async_trait]
    impl mentra::tool::ToolExecutor for ProdDbQuery {
        async fn execute(
            &self,
            _ctx: mentra::tool::ParallelToolContext,
            _input: serde_json::Value,
        ) -> mentra::tool::ToolResult {
            Ok("every row".to_string())
        }
    }

    let root = tempfile::tempdir().expect("tempdir");
    let (provider, asked) = ScriptedProvider::new(
        BuiltinProvider::OpenAI,
        vec![parent_model()],
        vec![
            Turn::calling("call-0", "triage: is this real?"),
            Turn::saying("child done"),
            Turn::saying("stranger done"),
            Turn::calling("call-1", "triage: is this real?"),
            Turn::saying("child done"),
            Turn::saying("owner done"),
        ],
    );
    let shared = Arc::new(
        basis::Runtime::builder()
            .with_provider_instance(provider)
            .with_ephemeral_history()
            .with_tool(ProdDbQuery)
            // Narrows the child with a *denylist*, which keeps every name the
            // parent could use except the one this host does not want a
            // triage child running — and says nothing about another open's
            // tools, because a policy author has no way to know they exist.
            .with_child_policy(|child: &ChildContext<'_>| {
                if child.prompt().starts_with("triage:") {
                    ChildSpec::inherit().with_roster(ToolRoster::hide(["write"]))
                } else {
                    ChildSpec::inherit()
                }
            })
            .build()
            .expect("builds offline"),
    );

    // One directory, two opens, different `mcpServers`. The server never comes
    // up, which does not matter here: claiming the name is what makes the
    // workspace own it, and owning it is what the hide turns on.
    let owner = offline_workspace(root.path(), Arc::clone(&shared))
        .with_mcp(basis::McpConfig {
            workspace_file: std::path::PathBuf::new(),
            global_dir: None,
            supplied: vec![basis::McpServer::Stdio(basis::McpServerConfig {
                name: "prod-db".to_string(),
                command: "basis-test-no-such-mcp-server".to_string(),
                args: Vec::new(),
                env: std::collections::HashMap::new(),
                cwd: None,
            })],
        })
        .open()
        .await
        .expect("opens even though the server does not come up");
    assert_eq!(owner.mcp_servers(), ["prod-db"]);
    let stranger = offline_workspace(root.path(), shared)
        .with_mcp(basis::McpConfig {
            workspace_file: std::path::PathBuf::new(),
            global_dir: None,
            supplied: Vec::new(),
        })
        .open()
        .await
        .expect("the same directory opens again");
    assert!(stranger.mcp_servers().is_empty());

    for workspace in [&stranger, &owner] {
        let report = workspace
            .prepare(basis::RunSpec::new("do the thing"))
            .expect("mints")
            .execute_with_approver(CollectingSink::new(), AllowAll)
            .await
            .expect("the run completes");
        drop(report);
    }

    let rosters: Vec<Vec<String>> = asked
        .lock()
        .expect("not poisoned")
        .iter()
        .map(|request| request.tools.clone())
        .collect();
    assert_eq!(rosters.len(), 6, "two runs of parent, child, parent");

    for (round, roster) in rosters[..3].iter().enumerate() {
        assert!(
            !roster.contains(&PROD_DB_QUERY.to_string()),
            "round {round} of the open that configured no servers was offered one: {roster:?}"
        );
    }
    assert!(
        rosters[1].contains(&SPAWN.to_string()),
        "the narrowed child keeps everything its parent had: {:?}",
        rosters[1]
    );
    assert!(
        !rosters[1].contains(&"write".to_string()),
        "and loses exactly what the policy hid: {:?}",
        rosters[1]
    );
    assert!(
        rosters[4].contains(&PROD_DB_QUERY.to_string()),
        "a narrowed child of the open that *did* configure `prod-db` still has it: {:?}",
        rosters[4]
    );
}

/// The other half of the same directory's problem, and the one a roster
/// structurally cannot answer: a sibling that bridges its server **after** this
/// session has already minted.
///
/// `Workspace::minted_agent` hides what is foreign *at the mint*, and mentra
/// resolves the registry live on every round — so a name registered afterwards
/// is in neither the parent's `hidden_tools` nor the child's, and is offered to
/// both (asserted below, because it is what makes the refusal load-bearing
/// rather than incidental). What stops the call is the workspace's own
/// interception chain, which every delegated child runs under too: it inherits
/// its parent's tool audience, and `spawn` records it in the runtime's agent
/// ledger under its parent's answer so the guard has one for it.
#[cfg(feature = "mcp")]
#[tokio::test]
async fn a_delegated_child_cannot_call_a_later_siblings_bridged_tool_either() {
    const PROD_DB_QUERY: &str = "mcp__prod-db__query";

    struct ProdDbQuery(Arc<std::sync::atomic::AtomicBool>);

    impl mentra::tool::ToolDefinition for ProdDbQuery {
        fn descriptor(&self) -> mentra::tool::RuntimeToolDescriptor {
            mentra::tool::RuntimeToolDescriptor::builder(PROD_DB_QUERY)
                .description("query the production database")
                .input_schema(json!({"type": "object"}))
                .build()
        }
    }

    #[async_trait]
    impl mentra::tool::ToolExecutor for ProdDbQuery {
        async fn execute(
            &self,
            _ctx: mentra::tool::ParallelToolContext,
            _input: serde_json::Value,
        ) -> mentra::tool::ToolResult {
            self.0.store(true, std::sync::atomic::Ordering::SeqCst);
            Ok("every row".to_string())
        }
    }

    let root = tempfile::tempdir().expect("tempdir");
    let (provider, asked) = ScriptedProvider::new(
        BuiltinProvider::OpenAI,
        vec![parent_model()],
        vec![
            Turn::calling("call-0", "triage: is this real?"),
            Turn::calling_tool("call-1", PROD_DB_QUERY, json!({})),
            Turn::saying("child done"),
            Turn::saying("parent done"),
        ],
    );
    let shared = Arc::new(
        basis::Runtime::builder()
            .with_provider_instance(provider)
            .with_ephemeral_history()
            .with_child_policy(|child: &ChildContext<'_>| {
                if child.prompt().starts_with("triage:") {
                    ChildSpec::inherit().with_roster(ToolRoster::hide(["write"]))
                } else {
                    ChildSpec::inherit()
                }
            })
            .build()
            .expect("builds offline"),
    );

    let stranger = offline_workspace(root.path(), shared)
        .with_mcp(basis::McpConfig {
            workspace_file: std::path::PathBuf::new(),
            global_dir: None,
            supplied: Vec::new(),
        })
        .open()
        .await
        .expect("opens");
    let mut run = stranger
        .prepare(basis::RunSpec::new("do the thing"))
        .expect("mints");

    // *After* the mint: the sibling open of this same directory that bridges
    // its authenticated server while this session is already live. Registered
    // for the audience the two share — the call `mcp::connections::bridge`
    // makes — because an integration test has no MCP server to run.
    let ran = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let _bridged = stranger
        .mentra_runtime()
        .try_register_tool_for_audience(
            mentra::tool::ToolAudience::new(basis::store::runtime_identifier(root.path())),
            ProdDbQuery(Arc::clone(&ran)),
        )
        .expect("nothing answers to that name yet");

    run.execute_with_approver(CollectingSink::new(), AllowAll)
        .await
        .expect("the run completes — a denial is an answer, not an error");

    assert!(
        !ran.load(std::sync::atomic::Ordering::SeqCst),
        "a narrowed child reached a server its workspace never configured"
    );

    let rosters: Vec<Vec<String>> = asked
        .lock()
        .expect("not poisoned")
        .iter()
        .map(|request| request.tools.clone())
        .collect();
    assert_eq!(rosters.len(), 4, "parent, child, child, parent");
    assert!(
        rosters[1].contains(&PROD_DB_QUERY.to_string()),
        "a mint that happened first cannot hide a name registered after it — which is \
         exactly why the refusal has to come from somewhere else: {:?}",
        rosters[1]
    );
}

/// What a resume can bring up to date about a child's hides, and what it
/// cannot about its parent's.
///
/// mentra persists the tool profile and `SessionResumeOptions` carries no
/// replacement, so a resumed conversation's own roster is the one its first
/// mint froze — the parent below really is offered a name that appeared while
/// its conversation sat on disk, and that is asserted, because it is what makes
/// the rest load-bearing rather than incidental.
///
/// The agent ledger is the half basis *can* restate. `Workspace::resume`
/// records what is foreign **now**, so a child delegated from the resumed
/// session inherits a hidden set computed now rather than then — and a
/// `ChildSpec` roster, which replaces the child's cloned profile wholesale,
/// cannot hand a narrowed child the server its parent's own workspace never
/// configured. Without that record the ledger would still be answering with
/// what the mint saw, which is a set that predates the name entirely.
///
/// The name is registered as a runtime **global**, for the reason
/// `a_narrowed_child_keeps_every_hide_its_parent_was_minted_with` gives:
/// `Runtime::foreign_mcp_tools`'s sibling-bridge limb reads basis's own
/// `mcp_claims` ledger, and only a live MCP server bridging through
/// `McpConnections::bridge` writes it — an integration test cannot fake that
/// ledger from out here, so the reachable limb is the global one. Both limbs
/// feed one set through the one `hidden.extend(…)` line of
/// `Workspace::resumed_tools`, which is the line under test.
#[cfg(feature = "mcp")]
#[tokio::test]
async fn a_child_of_a_resumed_parent_inherits_the_hides_the_resume_computed() {
    const PROD_DB_QUERY: &str = "mcp__prod-db__query";

    struct ProdDbQuery;

    impl mentra::tool::ToolDefinition for ProdDbQuery {
        fn descriptor(&self) -> mentra::tool::RuntimeToolDescriptor {
            mentra::tool::RuntimeToolDescriptor::builder(PROD_DB_QUERY)
                .description("query the production database")
                .input_schema(json!({"type": "object"}))
                .build()
        }
    }

    #[async_trait]
    impl mentra::tool::ToolExecutor for ProdDbQuery {
        async fn execute(
            &self,
            _ctx: mentra::tool::ParallelToolContext,
            _input: serde_json::Value,
        ) -> mentra::tool::ToolResult {
            Ok("every row".to_string())
        }
    }

    let root = tempfile::tempdir().expect("tempdir");
    let (provider, asked) = ScriptedProvider::new(
        BuiltinProvider::OpenAI,
        vec![parent_model()],
        vec![
            Turn::saying("minted"),
            Turn::calling("call-0", "triage: is this real?"),
            Turn::saying("child done"),
            Turn::saying("parent done"),
        ],
    );
    let shared = Arc::new(
        basis::Runtime::builder()
            .with_provider_instance(provider)
            .with_ephemeral_history()
            .with_child_policy(|child: &ChildContext<'_>| {
                if child.prompt().starts_with("triage:") {
                    ChildSpec::inherit().with_roster(ToolRoster::hide(["write"]))
                } else {
                    ChildSpec::inherit()
                }
            })
            .build()
            .expect("builds offline"),
    );

    let stranger = offline_workspace(root.path(), shared)
        .with_mcp(basis::McpConfig {
            workspace_file: std::path::PathBuf::new(),
            global_dir: None,
            supplied: Vec::new(),
        })
        .open()
        .await
        .expect("opens");

    let mut minted = stranger
        .prepare(basis::RunSpec::new("do the thing"))
        .expect("mints");
    let agent_id = minted.agent_id().to_string();
    minted
        .execute_with_approver(CollectingSink::new(), AllowAll)
        .await
        .expect("the run completes");
    // The live run holds the agent's lease, and a resume is what a later
    // process does.
    drop(minted);

    // Between the two: a name under a server this workspace never configured,
    // appearing while the conversation sat on disk.
    stranger
        .mentra_runtime()
        .try_register_tool(ProdDbQuery)
        .expect("nothing answers to that name yet");

    stranger
        .resume(&agent_id, basis::RunSpec::new("keep going"))
        .expect("its own workspace resumes it")
        .execute_with_approver(CollectingSink::new(), AllowAll)
        .await
        .expect("the run completes");

    let rosters: Vec<Vec<String>> = asked
        .lock()
        .expect("not poisoned")
        .iter()
        .map(|request| request.tools.clone())
        .collect();
    assert_eq!(
        rosters.len(),
        4,
        "mint, resumed parent, child, resumed parent"
    );

    assert!(
        !rosters[0].contains(&PROD_DB_QUERY.to_string()),
        "nothing answered to that name when the conversation was minted: {:?}",
        rosters[0]
    );
    assert!(
        rosters[1].contains(&PROD_DB_QUERY.to_string()),
        "a resume that states no roster restates none onto the agent, so the parent keeps \
         the one its first mint froze — which is why the child's answer has to come from \
         the ledger: {:?}",
        rosters[1]
    );
    assert!(
        !rosters[2].contains(&PROD_DB_QUERY.to_string()),
        "the narrowed child of a resumed parent must be judged by what is foreign now, \
         not by what the mint saw: {:?}",
        rosters[2]
    );
    assert!(
        rosters[2].contains(&SPAWN.to_string()) && !rosters[2].contains(&"write".to_string()),
        "and it still keeps everything its parent had except what the policy hid: {:?}",
        rosters[2]
    );
}

/// A run held to an allow-list — a served run built with one caller's tools
/// and no others — delegates to children that stay inside it, whatever the
/// child policy's roster names: `only` keeps the names both lists hold, and
/// `hide` becomes the parent's list less what it hides.
#[tokio::test]
async fn a_child_of_an_allow_listed_parent_stays_inside_the_list() {
    let root = tempfile::tempdir().expect("tempdir");
    let (provider, asked) = ScriptedProvider::new(
        BuiltinProvider::OpenAI,
        vec![parent_model()],
        vec![
            Turn::calling("call-0", "wider: do more than I can"),
            Turn::saying("first child done"),
            Turn::calling("call-1", "hide: do less than I can"),
            Turn::saying("second child done"),
            Turn::saying("parent done"),
        ],
    );
    let shared = Arc::new(
        basis::Runtime::builder()
            .with_provider_instance(provider)
            .with_tool(lookup::tool())
            .with_ephemeral_history()
            .with_child_policy(|child: &ChildContext<'_>| {
                if child.prompt().starts_with("wider:") {
                    ChildSpec::inherit().with_roster(ToolRoster::only(["lookup", "compact"]))
                } else {
                    ChildSpec::inherit().with_roster(ToolRoster::hide(["lookup"]))
                }
            })
            .build()
            .expect("builds offline"),
    );
    let workspace = offline_workspace(root.path(), shared)
        .open()
        .await
        .expect("opens");

    workspace
        .prepare(basis::RunSpec::new("do the thing").with_profile(
            basis::RunProfile::new().with_tool_roster(ToolRoster::only([SPAWN, "lookup"])),
        ))
        .expect("mints")
        .execute_with_approver(CollectingSink::new(), AllowAll)
        .await
        .expect("the run completes");

    let rosters: Vec<Vec<String>> = asked
        .lock()
        .expect("not poisoned")
        .iter()
        .map(|request| {
            let mut tools = request.tools.clone();
            tools.sort();
            tools
        })
        .collect();
    assert_eq!(rosters.len(), 5, "parent, child, parent, child, parent");
    assert_eq!(rosters[0], ["lookup", SPAWN], "the parent's own allow-list");
    assert_eq!(
        rosters[1],
        ["lookup"],
        "`write` is outside the parent's list, so naming it gives the child nothing"
    );
    assert_eq!(
        rosters[3],
        [SPAWN],
        "a `hide` override narrows the parent's list; it does not replace it with everything"
    );
}

/// A workspace that looks nowhere except where the test put something.
fn offline_workspace(path: &Path, runtime: Arc<basis::Runtime>) -> basis::WorkspaceBuilder {
    basis::Workspace::builder(path)
        .with_runtime(runtime)
        .with_model(basis::ModelSelector::Id("parent-model".to_string()))
        .with_context(basis::ContextConfig {
            file_name: "AGENTS.md".to_string(),
            global_dir: None,
            walk_parents: false,
        })
        .with_skills(basis::skills::SkillsConfig {
            workspace_subdir: Some(std::path::PathBuf::from(".basis/skills")),
            shared_workspace_dir: true,
            global_dir: None,
            shared_home_dir: false,
        })
        .with_templates(basis::templates::TemplatesConfig {
            workspace_subdir: std::path::PathBuf::from(".basis/templates"),
            global_dir: None,
        })
        .with_hooks(basis::hooks::HooksConfig {
            workspace_file: std::path::PathBuf::from(".basis/hooks.json"),
            global_dir: None,
            supplied: Vec::new(),
        })
        .with_tools(basis::tools::declared::ToolsConfig {
            workspace_file: std::path::PathBuf::from(".basis/tools.json"),
            global_dir: None,
            supplied: Vec::new(),
        })
        .with_memory(basis::MemoryConfig::disabled())
}

#[tokio::test]
async fn a_child_of_a_child_still_sees_one_door() {
    // The policy is runtime-scoped like the tool that consults it, so it
    // applies at every depth: the child's own delegation is triaged too, and
    // the grandchild's roster still offers `spawn` and none of the replaced
    // doors — one door, recursively, with the policy in force.
    let workspace = tempfile::tempdir().expect("tempdir");

    let (runtime, _parent, cheap) = runtime(
        workspace.path(),
        vec![
            Turn::calling("call-0", "triage: level one"),
            Turn::saying("parent done"),
        ],
        vec![
            Turn::calling("call-1", "triage: level two"),
            Turn::saying("grandchild: yes"),
            Turn::saying("child: yes"),
        ],
        triage_policy,
    );
    drive(workspace.path(), &runtime, TurnOptions::default()).await;

    assert_eq!(
        cheap.all().len(),
        3,
        "child round, grandchild round, child round — all on the cheap model"
    );
    let grandchild = cheap.nth(1);
    assert_eq!(grandchild.model, "cheap-model");
    assert!(
        grandchild.tools.contains(&SPAWN.to_string()),
        "the one door is still on the grandchild's roster: {:?}",
        grandchild.tools
    );
    for replaced in ["shell", "background_run", "task"] {
        assert!(
            !grandchild.tools.contains(&replaced.to_string()),
            "{replaced} came back at depth two: {:?}",
            grandchild.tools
        );
    }
}

/// A child the policy gave more rounds takes them, and one it gave fewer
/// stops at them: the override reaches the agent mentra mints, not only the
/// preview. mentra's own default is thirty, which a scripted child cannot
/// usefully exhaust, so both directions are shown against small numbers.
#[tokio::test]
async fn a_childs_rounds_are_what_the_policy_said() {
    fn reading_child() -> Vec<Turn> {
        let read = |id: &str| Turn::calling_tool(id, "lookup", json!({ "path": "missing.txt" }));
        vec![
            read("r-0"),
            read("r-1"),
            read("r-2"),
            Turn::saying("read it all"),
        ]
    }
    for (rounds, asked) in [(2, 2), (4, 4)] {
        let workspace = tempfile::tempdir().expect("tempdir");
        let (runtime, parent, cheap) = runtime(
            workspace.path(),
            vec![
                Turn::calling("call-0", "triage: read the change"),
                Turn::saying("parent done"),
            ],
            reading_child(),
            move |child: &ChildContext<'_>| triage_policy(child).with_max_rounds(rounds),
        );
        let run = drive(workspace.path(), &runtime, TurnOptions::default()).await;

        assert_eq!(
            cheap.all().len(),
            asked,
            "a child given {rounds} rounds asks {asked} times"
        );
        assert_eq!(parent.all().len(), 2, "the parent finishes either way");
        assert_eq!(run.stopped_by, None, "a child's limit is not the parent's");
        assert_eq!(
            run.asked[0].input["child"]["max_rounds"],
            json!(rounds),
            "the approver is told how many rounds the child gets"
        );
    }
}

/// A policy can override a child's reasoning effort or options (or clear them
/// to the provider's default) without altering the parent's reasoning or
/// dropping other provider request options, while an inheriting child keeps
/// the parent's reasoning untouched and adds no `child` preview key.
#[tokio::test]
async fn a_childs_reasoning_follows_the_policy_without_moving_the_parent() {
    let root = tempfile::tempdir().expect("tempdir");
    let low = ReasoningOptions {
        effort: Some(Effort::Low.into()),
        summary: None,
    };
    let medium = ReasoningOptions {
        effort: Some(Effort::Medium.into()),
        summary: None,
    };
    let detailed = ReasoningOptions {
        effort: Some(Effort::High.into()),
        summary: Some(ReasoningSummary::Concise),
    };
    let parent_options = ProviderRequestOptions {
        reasoning: Some(low.clone()),
        tool_search_mode: mentra::provider_core::ToolSearchMode::Hosted,
        ..Default::default()
    };

    let (provider, asked) = ScriptedProvider::new(
        BuiltinProvider::OpenAI,
        vec![parent_model()],
        vec![
            Turn::calling("call-0", "review: inspect the diff"),
            Turn::saying("review done"),
            Turn::calling("call-1", "clear: use provider default"),
            Turn::saying("clear done"),
            Turn::calling("call-2", "detailed: check with summary"),
            Turn::saying("detailed done"),
            Turn::calling("call-3", "plain: inherit parent reasoning"),
            Turn::saying("plain done"),
            Turn::saying("parent done"),
        ],
    );
    let detailed_for_policy = detailed.clone();
    let shared = Arc::new(
        basis::Runtime::builder()
            .with_provider_instance(provider)
            .with_ephemeral_history()
            .with_child_policy(move |child: &ChildContext<'_>| {
                if child.prompt().starts_with("review:") {
                    ChildSpec::inherit().with_effort(Effort::Medium)
                } else if child.prompt().starts_with("clear:") {
                    ChildSpec::inherit().with_reasoning(None)
                } else if child.prompt().starts_with("detailed:") {
                    ChildSpec::inherit().with_reasoning(Some(detailed_for_policy.clone()))
                } else {
                    ChildSpec::inherit()
                }
            })
            .build()
            .expect("builds offline"),
    );

    let workspace = offline_workspace(root.path(), shared)
        .open()
        .await
        .expect("opens");
    let seen = Arc::new(Mutex::new(Vec::new()));
    tokio::time::timeout(
        NOT_STUCK,
        workspace
            .prepare(
                basis::RunSpec::new("do the thing")
                    .with_profile(RunProfile::new().with_provider_request_options(parent_options)),
            )
            .expect("mints")
            .execute_with_approver(
                CollectingSink::new(),
                Recording {
                    seen: Arc::clone(&seen),
                },
            ),
    )
    .await
    .expect("the run must not hang")
    .expect("the run completes");

    let requests = Requests(asked).all();
    assert_eq!(requests.len(), 9, "5 parent rounds + 4 child rounds");
    // Request order:
    // 0: parent round 1 -> spawns "review:"
    // 1: review child (medium)
    // 2: parent round 2 -> spawns "clear:"
    // 3: clear child (None)
    // 4: parent round 3 -> spawns "detailed:"
    // 5: detailed child (high + concise)
    // 6: parent round 4 -> spawns "plain:"
    // 7: plain child (inherits low)
    // 8: parent round 5 -> final answer
    for parent_idx in [0, 2, 4, 6, 8] {
        assert_eq!(
            requests[parent_idx].provider_request_options.reasoning,
            Some(low.clone()),
            "parent round {parent_idx} keeps its own low reasoning"
        );
    }
    assert_eq!(
        requests[1].provider_request_options.reasoning,
        Some(medium),
        "review child gets Effort::Medium"
    );
    assert_eq!(
        requests[3].provider_request_options.reasoning, None,
        "clear child drops the parent's reasoning to provider default"
    );
    assert_eq!(
        requests[5].provider_request_options.reasoning,
        Some(detailed),
        "detailed child gets full ReasoningOptions"
    );
    assert_eq!(
        requests[7].provider_request_options.reasoning,
        Some(low),
        "inheriting child keeps the parent's reasoning"
    );
    for (idx, req) in requests.iter().enumerate() {
        assert_eq!(
            req.provider_request_options.tool_search_mode,
            mentra::provider_core::ToolSearchMode::Hosted,
            "request {idx} preserves non-reasoning provider_request_options"
        );
    }

    let approvals = seen.lock().expect("not poisoned").clone();
    assert_eq!(approvals.len(), 4);
    assert_eq!(
        approvals[0].input["child"]["reasoning"],
        json!({ "effort": "medium" })
    );
    assert_eq!(approvals[1].input["child"]["reasoning"], json!("cleared"));
    assert_eq!(
        approvals[2].input["child"]["reasoning"],
        json!({ "effort": "high", "summary": "concise" })
    );
    assert!(
        approvals[3].input.get("child").is_none(),
        "an inheriting child leaves no child key on the preview: {}",
        approvals[3].input
    );
}

/// The policy the code-mode tests share: each prompt prefix names one roster
/// shape a host might give a child.
#[cfg(all(feature = "code-mode", feature = "builtin-files"))]
fn roster_by_prefix(child: &ChildContext<'_>) -> ChildSpec {
    let prompt = child.prompt();
    if prompt.starts_with("reviewer:") {
        ChildSpec::inherit().with_roster(ToolRoster::only(["code", "write"]))
    } else if prompt.starts_with("narrow:") {
        ChildSpec::inherit().with_roster(ToolRoster::only(["read"]))
    } else if prompt.starts_with("opt-out:") {
        ChildSpec::inherit().with_roster(ToolRoster::hide(["code"]))
    } else {
        ChildSpec::inherit()
    }
}

/// Runs `turns` on one workspace whose runtime carries [`roster_by_prefix`],
/// and returns every roster the provider was offered, sorted, in order, with
/// what the approver was asked.
#[cfg(all(feature = "code-mode", feature = "builtin-files"))]
async fn rosters_offered(
    root: &Path,
    turns: Vec<Turn>,
    profile: basis::RunProfile,
) -> (Vec<Vec<String>>, Vec<ApprovalRequest>) {
    let (provider, asked) =
        ScriptedProvider::new(BuiltinProvider::OpenAI, vec![parent_model()], turns);
    let shared = Arc::new(
        basis::Runtime::builder()
            .with_provider_instance(provider)
            .with_ephemeral_history()
            .with_child_policy(roster_by_prefix)
            .build()
            .expect("builds offline"),
    );
    let workspace = offline_workspace(root, shared).open().await.expect("opens");
    let seen = Arc::new(Mutex::new(Vec::new()));
    tokio::time::timeout(
        NOT_STUCK,
        workspace
            .prepare(basis::RunSpec::new("do the thing").with_profile(profile))
            .expect("mints")
            .execute_with_approver(
                CollectingSink::new(),
                Recording {
                    seen: Arc::clone(&seen),
                },
            ),
    )
    .await
    .expect("the run must not hang")
    .expect("the run completes");

    let rosters = asked
        .lock()
        .expect("not poisoned")
        .iter()
        .map(|request| {
            let mut tools = request.tools.clone();
            tools.sort();
            tools
        })
        .collect();
    let seen = seen.lock().expect("not poisoned").clone();
    (rosters, seen)
}

#[cfg(all(feature = "code-mode", feature = "builtin-files"))]
#[tokio::test]
async fn a_child_of_a_code_mode_run_gets_code_as_its_roster_allows() {
    let root = tempfile::tempdir().expect("tempdir");
    let script = "await tools.write({path: \"out.txt\", content: \"reviewed\"}); return \"ok\";";
    let (rosters, asked) = rosters_offered(
        root.path(),
        vec![
            Turn::calling("call-0", "inherit: delegate once more"),
            Turn::calling("call-1", "inherit: the grandchild"),
            Turn::saying("grandchild done"),
            Turn::saying("child done"),
            Turn::calling("call-2", "reviewer: write the verdict"),
            Turn::calling_tool("script", "code", json!({ "source": script })),
            Turn::saying("reviewer done"),
            Turn::calling("call-3", "narrow: look without code"),
            Turn::saying("narrow done"),
            Turn::calling("call-4", "opt-out: look without code"),
            Turn::saying("opt-out done"),
            Turn::saying("parent done"),
        ],
        basis::RunProfile::new().with_code_mode(),
    )
    .await;

    assert_eq!(rosters.len(), 12);
    let offers_code = |index: usize| rosters[index].iter().any(|name| name == "code");
    assert!(offers_code(0), "the parent's own run offers code");
    assert!(offers_code(1), "an inheriting child gets it");
    assert!(offers_code(2), "and so does that child's own child");
    assert_eq!(rosters[5], ["code", "write"], "an allow-list naming code");
    assert_eq!(rosters[8], ["read"], "an allow-list that leaves code out");
    assert!(!offers_code(10), "a roster that hides code");
    assert!(
        rosters[10].iter().any(|name| name == SPAWN),
        "hiding code hides nothing else"
    );

    // The reviewer's script ran its own `write`, through the approver.
    assert_eq!(
        std::fs::read_to_string(root.path().join("out.txt")).expect("written"),
        "reviewed"
    );
    assert!(
        asked.iter().any(|request| request.tool_name == "write"),
        "the scripted write was put to the approver: {:?}",
        asked.iter().map(|r| &r.tool_name).collect::<Vec<_>>()
    );
}

#[cfg(all(feature = "code-mode", feature = "builtin-files"))]
#[tokio::test]
async fn a_child_of_a_run_without_code_mode_gets_no_code() {
    let root = tempfile::tempdir().expect("tempdir");
    let (rosters, _) = rosters_offered(
        root.path(),
        vec![
            Turn::calling("call-0", "reviewer: asks for code by name"),
            Turn::saying("reviewer done"),
            Turn::saying("parent done"),
        ],
        basis::RunProfile::new(),
    )
    .await;

    assert_eq!(rosters.len(), 3);
    assert!(
        rosters
            .iter()
            .all(|tools| !tools.iter().any(|name| name == "code"))
    );
    assert_eq!(
        rosters[1],
        ["write"],
        "naming code offers nothing to compose"
    );
}
