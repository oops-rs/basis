//! ADR-0042, driven: a delegation started in the background returns its
//! handle at once, its answer reaches the model on its own or through a
//! wait, the turn does not end while one is still running, and the width
//! holds.
//!
//! One provider answers parent and children alike. Children run at the same
//! time, so the order requests arrive in is not scripted: each request is
//! answered by what it carries — the task a child was handed, or the tool
//! result the parent just read — and the provider keeps a log of what it saw.

use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};

use basis::{
    AllowAll, CollectingSink, ContextConfig, Event, MemoryConfig, ModelInfo, ModelSelector,
    Runtime, TurnOptions, Workspace, WorkspaceBuilder, async_trait,
    event::{TaskKind, TaskStatus},
    provider_core::ToolResultContent,
    runtime::{
        ContentBlock, ProviderCapabilities, ProviderDescriptor, ProviderError, ProviderEventStream,
        Request, Response, Role, provider_event_stream_from_response,
    },
    skills::SkillsConfig,
    templates::TemplatesConfig,
    tools::{
        RuntimeToolDescriptor, SPAWN, ToolContext, ToolDefinition, ToolExecutor, ToolResult,
        ToolSideEffectLevel,
    },
};
use serde_json::{Value, json};

const PROVIDER: &str = "background-provider";
const MODEL: &str = "background-model";

/// What one request carried, as the router reads it.
#[derive(Debug, Clone)]
struct Seen {
    /// The text of the last user message, for a child's first request and for
    /// the parent's prompt.
    last_text: String,
    /// Results paired with the latest assistant call, for the parent's
    /// round after a `spawn` call.
    tool_results: Vec<(String, String)>,
    /// Every user-side text in the request, for the parent's round after
    /// results arrived on their own.
    all_text: String,
}

impl Seen {
    /// Mentra keeps each call adjacent to its result. Delegation records
    /// can follow the pair. Never answer an older round's call again.
    fn latest_results(request: &Request<'_>) -> Vec<(String, String)> {
        let Some(at) = request
            .messages
            .iter()
            .rposition(|m| m.role == Role::Assistant)
        else {
            return Vec::new();
        };
        let calls: Vec<_> = request.messages[at]
            .content
            .iter()
            .filter_map(|block| match block {
                ContentBlock::ToolUse { id, .. } => Some(id),
                _ => None,
            })
            .collect();
        let results: Vec<_> = request
            .messages
            .get(at + 1)
            .into_iter()
            .flat_map(|message| &message.content)
            .filter_map(|block| match block {
                ContentBlock::ToolResult {
                    tool_use_id,
                    content: ToolResultContent::Text(text),
                    ..
                } => Some((tool_use_id.clone(), text.clone())),
                _ => None,
            })
            .collect();
        assert_eq!(
            calls,
            results.iter().map(|(id, _)| id).collect::<Vec<_>>(),
            "the next message must answer the latest assistant's calls"
        );
        results
    }

    fn result_of(&self, call: &str) -> Option<&str> {
        self.tool_results
            .iter()
            .find(|(id, _)| id == call)
            .map(|(_, text)| text.as_str())
    }
}

/// One scripted assistant turn.
#[derive(Debug, Clone)]
struct Turn(Vec<ContentBlock>);

impl Turn {
    fn calling(id: &str, input: Value) -> Self {
        Self(vec![ContentBlock::ToolUse {
            id: id.to_string(),
            name: SPAWN.to_string(),
            input,
        }])
    }

    fn calling_tool(id: &str, tool: &str) -> Self {
        Self(vec![ContentBlock::ToolUse {
            id: id.to_string(),
            name: tool.to_string(),
            input: json!({}),
        }])
    }

    fn saying(text: &str) -> Self {
        Self(vec![ContentBlock::text(text)])
    }
}

tokio::task_local! {
    /// What a host's tools read to know where they are — the shape iBot's
    /// turn context has — set around the parent's turn.
    static WHERE: String;
}

/// A host tool that answers with the task-local it runs under, or `unset`.
struct WhereAmI;

impl ToolDefinition for WhereAmI {
    fn descriptor(&self) -> RuntimeToolDescriptor {
        RuntimeToolDescriptor::builder("where_am_i")
            .description("says where this tool is running")
            .input_schema(json!({ "type": "object", "properties": {} }))
            .side_effect_level(ToolSideEffectLevel::None)
            .build()
    }
}

#[async_trait]
impl ToolExecutor for WhereAmI {
    async fn execute_mut(&self, _ctx: ToolContext<'_>, _input: Value) -> ToolResult {
        Ok(WHERE
            .try_with(Clone::clone)
            .unwrap_or_else(|_| "unset".to_string()))
    }
}

type Route = Arc<dyn Fn(&Seen) -> (Turn, Duration) + Send + Sync>;

#[derive(Clone)]
struct Router {
    route: Route,
    seen: Arc<Mutex<Vec<Seen>>>,
}

impl Router {
    fn new(route: impl Fn(&Seen) -> (Turn, Duration) + Send + Sync + 'static) -> Self {
        Self {
            route: Arc::new(route),
            seen: Arc::new(Mutex::new(Vec::new())),
        }
    }

    fn seen(&self) -> Vec<Seen> {
        self.seen.lock().unwrap().clone()
    }
}

fn now(turn: Turn) -> (Turn, Duration) {
    (turn, Duration::ZERO)
}

#[async_trait]
impl basis::Provider for Router {
    fn descriptor(&self) -> ProviderDescriptor {
        ProviderDescriptor::new(PROVIDER)
    }

    fn capabilities(&self) -> ProviderCapabilities {
        ProviderCapabilities {
            supports_streaming: true,
            supports_tool_calls: true,
            ..Default::default()
        }
    }

    async fn list_models(&self) -> Result<Vec<ModelInfo>, ProviderError> {
        Ok(vec![model()])
    }

    async fn stream(&self, request: Request<'_>) -> Result<ProviderEventStream, ProviderError> {
        let last = request.messages.last();
        let seen = Seen {
            last_text: last.map(|message| message.text()).unwrap_or_default(),
            tool_results: Seen::latest_results(&request),
            all_text: request
                .messages
                .iter()
                .filter(|message| message.role == Role::User)
                .map(|message| message.text())
                .collect::<Vec<_>>()
                .join("\n"),
        };
        self.seen.lock().unwrap().push(seen.clone());
        let (turn, delay) = (self.route)(&seen);
        if !delay.is_zero() {
            tokio::time::sleep(delay).await;
        }
        Ok(provider_event_stream_from_response(Response {
            id: "scripted".to_string(),
            model: MODEL.to_string(),
            role: Role::Assistant,
            content: turn.0,
            stop_reason: None,
            usage: None,
        }))
    }
}

fn model() -> ModelInfo {
    ModelInfo::new(MODEL, PROVIDER).with_context_window(64_000)
}

fn runtime(router: &Router, width: Option<usize>) -> Arc<Runtime> {
    runtime_scoped(router, width, false)
}

/// The same runtime, with a host tool that reads a task-local and, when
/// `scoped`, the host's task scope that carries it into background children.
fn runtime_scoped(router: &Router, width: Option<usize>, scoped: bool) -> Arc<Runtime> {
    let builder = Runtime::builder()
        .with_provider_instance(router.clone())
        .with_ephemeral_history()
        .with_tool(WhereAmI);
    let builder = if scoped {
        builder.with_task_scope(|future| {
            // Snapshotted on the spawning task, where the parent's turn set it.
            let here = WHERE.try_with(Clone::clone).ok();
            Box::pin(async move {
                match here {
                    Some(here) => WHERE.scope(here, future).await,
                    None => future.await,
                }
            })
        })
    } else {
        builder
    };
    let builder = match width {
        Some(width) => builder.with_delegation_width(width),
        None => builder,
    };
    Arc::new(builder.build().expect("builds"))
}

/// Discovery pinned, so the developer's own configuration never reaches a
/// test.
fn pinned(workspace: &Path, runtime: Arc<Runtime>) -> WorkspaceBuilder {
    let builder = Workspace::builder(workspace)
        .with_runtime(runtime)
        .with_model(ModelSelector::Id(MODEL.to_string()))
        .with_resolved_model(model())
        .with_context(ContextConfig {
            file_name: "AGENTS.md".to_string(),
            global_dir: None,
            walk_parents: false,
        })
        .with_skills(SkillsConfig {
            workspace_subdir: None,
            shared_workspace_dir: false,
            global_dir: None,
            shared_home_dir: false,
        })
        .with_templates(TemplatesConfig {
            workspace_subdir: PathBuf::from(".basis/templates"),
            global_dir: None,
        })
        .with_memory(MemoryConfig::disabled());
    #[cfg(feature = "a2a")]
    let builder = builder.with_a2a(basis::A2aConfig {
        global_dir: None,
        ..basis::A2aConfig::default()
    });
    builder
}

/// Every `spawn` result the parent's stream carried, in order.
fn results(events: &[Event]) -> Vec<(bool, String)> {
    events
        .iter()
        .filter_map(|event| match event {
            Event::ToolCompleted {
                tool_name,
                is_error,
                summary,
                ..
            } if tool_name == SPAWN => Some((*is_error, summary.clone())),
            _ => None,
        })
        .collect()
}

/// The subagent statuses the parent's stream announced, in order.
fn subagent_statuses(events: &[Event]) -> Vec<TaskStatus> {
    events
        .iter()
        .filter_map(|event| match event {
            Event::TaskUpdated {
                kind: TaskKind::Subagent,
                status,
                ..
            } => Some(*status),
            _ => None,
        })
        .collect()
}

/// The handle a background start handed back, read off its result.
fn handle_in(result: &str) -> String {
    result
        .split('`')
        .nth(1)
        .map(str::to_string)
        .expect("the result opens with the handle in backticks")
}

async fn drive(workspace: &Workspace) -> (Vec<Event>, String) {
    let mut run = workspace.prepare("go").expect("mints");
    let report = tokio::time::timeout(
        Duration::from_secs(20),
        run.execute_with_approver_and_options(
            CollectingSink::new(),
            AllowAll,
            TurnOptions::default(),
        ),
    )
    .await
    .expect("the run must not hang")
    .expect("the run completes");
    let answer = run.last_assistant_text().unwrap_or_default();
    (report.sink.into_events(), answer)
}

#[tokio::test]
async fn answers_arrive_on_their_own_and_the_turn_waits_for_them() {
    let router = Router::new(|seen| {
        if seen.last_text == "go" {
            return now(Turn::calling(
                "call-1",
                json!({ "input": "find the TODOs", "background": true }),
            ));
        }
        if seen.result_of("call-1").is_some() {
            return now(Turn::calling(
                "call-2",
                json!({ "input": "count the tests", "background": true }),
            ));
        }
        if seen.result_of("call-2").is_some() {
            return now(Turn::saying("done, I think"));
        }
        if seen.last_text == "find the TODOs" {
            return (Turn::saying("no TODOs"), Duration::from_millis(50));
        }
        if seen.last_text == "count the tests" {
            return (Turn::saying("12 tests"), Duration::from_millis(100));
        }
        if seen.all_text.contains("<delegation-result") {
            return now(Turn::saying("final"));
        }
        panic!("an unexpected request: {seen:?}");
    });
    let dir = tempfile::tempdir().unwrap();
    let workspace = pinned(dir.path(), runtime(&router, None))
        .open()
        .await
        .expect("opens");

    let (events, answer) = drive(&workspace).await;

    let results = results(&events);
    assert_eq!(results.len(), 2, "{results:?}");
    for (failed, text) in &results {
        assert!(!failed, "{text}");
        assert!(
            text.starts_with("Subagent `") && text.contains("in the background"),
            "{text}"
        );
    }
    assert_eq!(
        answer, "final",
        "the model read the answers and spoke once more"
    );

    let seen = router.seen();
    let last = seen.last().expect("requests");
    assert!(
        last.all_text.contains("no TODOs") && last.all_text.contains("12 tests"),
        "both answers reached the model before its answer was final: {}",
        last.all_text
    );
    assert!(
        !seen[..seen.len() - 1]
            .iter()
            .any(|seen| seen.all_text.contains("no TODOs")),
        "and not before the model had ended its turn: the children were still running"
    );
    let statuses = subagent_statuses(&events);
    assert_eq!(
        statuses
            .iter()
            .filter(|status| **status == TaskStatus::Finished)
            .count(),
        2,
        "both children were announced finished on the parent's stream: {statuses:?}"
    );
}

#[tokio::test]
async fn a_wait_collects_the_answer_and_nothing_is_delivered_twice() {
    let router = Router::new(|seen| {
        if seen.last_text == "go" {
            return now(Turn::calling(
                "call-1",
                json!({ "input": "find the TODOs", "background": true }),
            ));
        }
        if let Some(started) = seen.result_of("call-1") {
            let handle = handle_in(started);
            return now(Turn::calling("call-2", json!({ "wait": [handle] })));
        }
        if seen.result_of("call-2").is_some() {
            return now(Turn::saying("done"));
        }
        if seen.last_text == "find the TODOs" {
            return (Turn::saying("no TODOs"), Duration::from_millis(50));
        }
        panic!("an unexpected request: {seen:?}");
    });
    let dir = tempfile::tempdir().unwrap();
    let workspace = pinned(dir.path(), runtime(&router, None))
        .open()
        .await
        .expect("opens");

    let (events, answer) = drive(&workspace).await;

    let results = results(&events);
    assert_eq!(results.len(), 2, "{results:?}");
    let (failed, collected) = &results[1];
    assert!(!failed, "{collected}");
    assert!(
        collected.starts_with("subagent `") && collected.ends_with("finished:\n\nno TODOs"),
        "{collected}"
    );
    assert_eq!(answer, "done", "no extra round: the wait delivered it");
    let seen = router.seen();
    let last = seen.last().expect("requests");
    assert_eq!(
        last.all_text.matches("<delegation-result").count(),
        1,
        "the wait recorded the result once, and nothing delivered it again: {}",
        last.all_text
    );
    assert_eq!(
        seen.len(),
        4,
        "the parent's three rounds and the child's one, nothing more"
    );
}

#[tokio::test]
async fn at_alone_collects_a_teammate_working_in_the_background() {
    let router = Router::new(|seen| {
        if seen.last_text == "go" {
            return now(Turn::calling(
                "call-1",
                json!({ "input": "@reviewer look at the diff", "background": true }),
            ));
        }
        if seen.result_of("call-1").is_some() {
            return now(Turn::calling("call-2", json!({ "input": "@reviewer" })));
        }
        if seen.result_of("call-2").is_some() {
            return now(Turn::saying("done"));
        }
        if seen.last_text == "look at the diff" {
            return (Turn::saying("the diff is fine"), Duration::from_millis(50));
        }
        panic!("an unexpected request: {seen:?}");
    });
    let dir = tempfile::tempdir().unwrap();
    let workspace = pinned(dir.path(), runtime(&router, None))
        .open()
        .await
        .expect("opens");

    let (events, answer) = drive(&workspace).await;

    let results = results(&events);
    assert_eq!(results.len(), 2, "{results:?}");
    assert!(
        results[0].1.starts_with("Made teammate `reviewer` (id `"),
        "{}",
        results[0].1
    );
    assert!(
        results[1].1.starts_with("teammate `reviewer` (id `")
            && results[1].1.ends_with("finished:\n\nthe diff is fine"),
        "{}",
        results[1].1
    );
    assert_eq!(answer, "done");
}

#[tokio::test]
async fn the_width_refuses_one_too_many_before_the_approver() {
    let router = Router::new(|seen| {
        if seen.last_text == "go" {
            return now(Turn::calling(
                "call-1",
                json!({ "input": "find the TODOs", "background": true }),
            ));
        }
        if seen.result_of("call-1").is_some() {
            return now(Turn::calling(
                "call-2",
                json!({ "input": "count the tests", "background": true }),
            ));
        }
        if seen.result_of("call-2").is_some() {
            return now(Turn::saying("done, I think"));
        }
        if seen.last_text == "find the TODOs" {
            return (Turn::saying("no TODOs"), Duration::from_millis(50));
        }
        if seen.all_text.contains("<delegation-result") {
            return now(Turn::saying("final"));
        }
        panic!("an unexpected request: {seen:?}");
    });
    let dir = tempfile::tempdir().unwrap();
    let workspace = pinned(dir.path(), runtime(&router, Some(1)))
        .open()
        .await
        .expect("opens");

    let (events, answer) = drive(&workspace).await;

    let results = results(&events);
    assert_eq!(results.len(), 2, "{results:?}");
    let (failed, refusal) = &results[1];
    assert!(failed, "{refusal}");
    assert!(
        refusal.contains("1 delegations are already running in the background")
            && refusal.contains("no more than 1 at once"),
        "{refusal}"
    );
    assert_eq!(answer, "final");
}

#[tokio::test]
async fn any_returns_the_first_to_finish_and_the_turn_still_waits_for_the_rest() {
    // The quick one's handle, kept from the round that read it: a tool
    // result is not user text, so it is not in a later request's `all_text`.
    let quick = Arc::new(Mutex::new(None::<String>));
    let remembered = Arc::clone(&quick);
    let router = Router::new(move |seen| {
        if seen.last_text == "go" {
            return now(Turn::calling(
                "call-1",
                json!({ "input": "the quick one", "background": true }),
            ));
        }
        if let Some(started) = seen.result_of("call-1") {
            *remembered.lock().unwrap() = Some(handle_in(started));
            return now(Turn::calling(
                "call-2",
                json!({ "input": "the slow one", "background": true }),
            ));
        }
        if let Some(started) = seen.result_of("call-2") {
            let slow = handle_in(started);
            let quick = remembered.lock().unwrap().clone().expect("read earlier");
            return now(Turn::calling(
                "call-3",
                json!({ "wait": [quick, slow], "any": true }),
            ));
        }
        if seen.result_of("call-3").is_some() {
            return now(Turn::saying("done, I think"));
        }
        if seen.last_text == "the quick one" {
            return (Turn::saying("quick done"), Duration::from_millis(20));
        }
        if seen.last_text == "the slow one" {
            return (Turn::saying("slow done"), Duration::from_millis(400));
        }
        if seen.all_text.contains("<delegation-result") {
            return now(Turn::saying("final"));
        }
        panic!("an unexpected request: {seen:?}");
    });
    let dir = tempfile::tempdir().unwrap();
    let workspace = pinned(dir.path(), runtime(&router, None))
        .open()
        .await
        .expect("opens");

    let (events, answer) = drive(&workspace).await;

    let results = results(&events);
    assert_eq!(results.len(), 3, "{results:?}");
    let (failed, collected) = &results[2];
    assert!(!failed, "{collected}");
    assert!(
        collected.contains("finished:\n\nquick done") && !collected.contains("slow done"),
        "{collected}"
    );
    assert!(collected.contains("Still running: "), "{collected}");
    assert_eq!(
        answer, "final",
        "the slow one was joined before the turn ended"
    );
    let last = router.seen().pop().expect("requests");
    assert!(
        last.all_text.contains("slow done"),
        "and its answer reached the model: {}",
        last.all_text
    );
}

/// The host's tools read where they are from a tokio task-local set around
/// the parent's turn. A background child runs on a task of its own, where
/// the local is unset — unless the host's task scope carried it over.
#[tokio::test]
async fn a_host_task_scope_carries_the_parents_locals_into_a_background_child() {
    let route = |seen: &Seen| {
        if seen.last_text == "go" {
            return now(Turn::calling(
                "call-1",
                json!({ "input": "ask where you are", "background": true }),
            ));
        }
        if let Some(started) = seen.result_of("call-1") {
            let handle = handle_in(started);
            return now(Turn::calling("call-2", json!({ "wait": [handle] })));
        }
        if seen.result_of("call-2").is_some() {
            return now(Turn::saying("done"));
        }
        if seen.last_text == "ask where you are" {
            // Delayed like the other children, so the parent's wait is what
            // collects the answer rather than the next round boundary.
            return (
                Turn::calling_tool("probe", "where_am_i"),
                Duration::from_millis(50),
            );
        }
        if let Some(answer) = seen.result_of("probe") {
            return now(Turn::saying(&format!("I am in {answer}")));
        }
        panic!("an unexpected request: {seen:?}");
    };

    for (scoped, expected) in [
        (true, "I am in the parent's turn"),
        (false, "I am in unset"),
    ] {
        let router = Router::new(route);
        let dir = tempfile::tempdir().unwrap();
        let workspace = pinned(dir.path(), runtime_scoped(&router, None, scoped))
            .open()
            .await
            .expect("opens");

        let (events, _) = WHERE
            .scope("the parent's turn".to_string(), drive(&workspace))
            .await;

        let results = results(&events);
        assert_eq!(results.len(), 2, "{results:?}");
        let (failed, collected) = &results[1];
        assert!(!failed, "{collected}");
        assert!(
            collected.ends_with(&format!("finished:\n\n{expected}")),
            "scoped={scoped}: {collected}"
        );
    }
}

/// A remote agent that answers every message after `delay`, keeping what it
/// was handed: the words, and the conversation each continued.
struct Remote {
    delay: Duration,
    handed: Mutex<Vec<(String, Option<String>)>>,
}

impl Remote {
    fn new(delay: Duration) -> Arc<Self> {
        Arc::new(Self {
            delay,
            handed: Mutex::new(Vec::new()),
        })
    }

    fn handed(&self) -> Vec<(String, Option<String>)> {
        self.handed.lock().unwrap().clone()
    }
}

#[async_trait]
impl basis::Peer for Remote {
    async fn exchange(
        &self,
        request: basis::Request,
        _bounds: &basis::ExchangeBounds<'_>,
    ) -> Result<basis::Outcome, basis::PeerError> {
        let basis::Request::Send(message) = request else {
            panic!("nothing here waits on a task: {request:?}");
        };
        let n = {
            let mut handed = self.handed.lock().unwrap();
            handed.push((message.text.clone(), message.context_id.clone()));
            handed.len()
        };
        tokio::time::sleep(self.delay).await;
        Ok(basis::Outcome::Finished {
            task_id: format!("task-{n}"),
            context_id: Some(
                message
                    .context_id
                    .clone()
                    .unwrap_or_else(|| format!("context-{n}")),
            ),
            text: format!("the answer to {}", message.text),
            files: Vec::new(),
        })
    }

    fn max_output_bytes(&self) -> usize {
        64 * 1024
    }
}

/// A host's resolver that knows one remote agent, `nous`.
struct OneAgent(Arc<Remote>);

#[async_trait]
impl basis::AgentResolver for OneAgent {
    async fn resolve(&self, name: &str) -> Result<basis::Resolved, basis::Unresolved> {
        if name != "nous" {
            return Err(basis::Unresolved::Unknown);
        }
        Ok(basis::Resolved::new(
            Arc::clone(&self.0) as Arc<dyn basis::Peer>,
            "nous",
            "test://nous",
        ))
    }

    fn route(&self, name: &str) -> basis::Route {
        if name == "nous" {
            basis::Route::Known
        } else {
            basis::Route::Unknown
        }
    }
}

#[tokio::test]
async fn a_busy_remote_agent_is_asked_in_side_conversations_that_run_at_once() {
    let router = Router::new(|seen| {
        if seen.last_text == "go" {
            return now(Turn::calling(
                "call-1",
                json!({ "input": "@nous about ludo", "background": true }),
            ));
        }
        if seen.result_of("call-1").is_some() {
            return now(Turn::calling(
                "call-2",
                json!({ "input": "@nous about lama", "background": true }),
            ));
        }
        if seen.result_of("call-2").is_some() {
            return now(Turn::calling(
                "call-3",
                json!({ "input": "@nous about yoki", "background": true }),
            ));
        }
        if seen.result_of("call-3").is_some() {
            return now(Turn::calling(
                "call-4",
                json!({ "input": "@nous#2 and its tests?", "background": true }),
            ));
        }
        if seen.result_of("call-4").is_some() {
            return now(Turn::calling(
                "call-5",
                json!({ "wait": ["nous", "nous#2", "nous#3"] }),
            ));
        }
        if seen.result_of("call-5").is_some() {
            return now(Turn::calling(
                "call-6",
                json!({ "input": "@nous#2 and its tests?" }),
            ));
        }
        if seen.result_of("call-6").is_some() {
            return now(Turn::calling(
                "call-7",
                json!({ "input": "@nous and its docs?" }),
            ));
        }
        if seen.result_of("call-7").is_some() {
            return now(Turn::saying("done"));
        }
        panic!("an unexpected request: {seen:?}");
    });
    let remote = Remote::new(Duration::from_millis(200));
    let dir = tempfile::tempdir().unwrap();
    let workspace = pinned(dir.path(), runtime(&router, None))
        .with_agent_resolver(Arc::new(OneAgent(Arc::clone(&remote))))
        .open()
        .await
        .expect("opens");

    let (events, answer) = drive(&workspace).await;

    let results = results(&events);
    assert_eq!(results.len(), 7, "{results:?}");
    let (failed, started) = &results[0];
    assert!(!failed, "{started}");
    assert!(
        started.starts_with("Remote agent `nous` is working on it"),
        "the first ask is the main conversation: {started}"
    );
    for (index, handle) in [(1, "nous#2"), (2, "nous#3")] {
        let (failed, started) = &results[index];
        assert!(!failed, "{started}");
        assert!(
            started.starts_with(&format!(
                "`nous` is still working on a task you started in the background, so this went \
                 to a side conversation with it: its handle is `{handle}`, not `nous`."
            )),
            "a side conversation's start leads with its handle: {started}"
        );
    }
    let (failed, refusal) = &results[3];
    assert!(failed, "{refusal}");
    assert!(
        refusal.contains("`nous#2` is still working on the last task you handed it")
            && refusal.contains("`@nous#2`"),
        "a side conversation takes one task at a time too: {refusal}"
    );
    assert!(!results[4].0, "{}", results[4].1);
    let collected = router
        .seen()
        .iter()
        .find_map(|seen| seen.result_of("call-5").map(str::to_string))
        .expect("the model read the wait's result");
    for (handle, topic) in [("nous", "ludo"), ("nous#2", "lama"), ("nous#3", "yoki")] {
        assert!(
            collected.contains(&format!(
                "remote agent `{handle}` (id `{handle}`) finished:\n\nRemote agent `{handle}` \
                 replied:\n\nthe answer to about {topic}"
            )),
            "every answer is collected under its own handle: {collected}"
        );
    }
    assert!(!results[5].0, "{}", results[5].1);
    assert!(!results[6].0, "{}", results[6].1);
    assert_eq!(answer, "done");

    let handed = remote.handed();
    assert_eq!(handed.len(), 5, "{handed:?}");
    let mut first = handed[..3].to_vec();
    first.sort();
    assert_eq!(
        first,
        [
            ("about lama".to_string(), None),
            ("about ludo".to_string(), None),
            ("about yoki".to_string(), None),
        ],
        "the three questions went out at once, each in a conversation of its own"
    );
    let context_of = |topic: &str| {
        let n = handed
            .iter()
            .position(|(text, _)| text == topic)
            .expect("handed")
            + 1;
        Some(format!("context-{n}"))
    };
    assert_eq!(
        handed[3],
        ("and its tests?".to_string(), context_of("about lama")),
        "a follow-up to `nous#2` continues the side conversation it names"
    );
    assert_eq!(
        handed[4],
        ("and its docs?".to_string(), context_of("about ludo")),
        "and a follow-up to `nous` continues the main one"
    );
}

#[tokio::test]
async fn a_side_conversation_never_opened_is_refused() {
    let router = Router::new(|seen| {
        if seen.last_text == "go" {
            return now(Turn::calling("call-1", json!({ "input": "@nous#2 hello" })));
        }
        if seen.result_of("call-1").is_some() {
            return now(Turn::saying("done"));
        }
        panic!("an unexpected request: {seen:?}");
    });
    let remote = Remote::new(Duration::ZERO);
    let dir = tempfile::tempdir().unwrap();
    let workspace = pinned(dir.path(), runtime(&router, None))
        .with_agent_resolver(Arc::new(OneAgent(Arc::clone(&remote))))
        .open()
        .await
        .expect("opens");

    let (events, _) = drive(&workspace).await;

    let results = results(&events);
    let (failed, refusal) = &results[0];
    assert!(failed, "{refusal}");
    assert!(
        refusal.contains("there is no side conversation `nous#2` with `nous`"),
        "{refusal}"
    );
    assert!(remote.handed().is_empty(), "nothing was sent");
}
