#![cfg(unix)]
//! Subprocess hooks, end to end: a real `.basis/hooks.json`, real scripts on
//! disk, real processes.
//!
//! The unit tests in `src/hooks/` cover the pieces. What is worth proving here
//! is the whole path a workspace actually takes — a file someone wrote, hooks
//! discovered from it, a program spawned, and a decision coming back — because
//! every interesting failure of this feature lives in the seams between those.
//!
//! No network, and nothing slower than a shell script. The one test that waits
//! on a clock asserts it did *not* wait long.
//!
//! The last two tests go further and drive a real runtime, because everything
//! above them proves basis's half of the contract and none of it proves that the
//! runtime ever consults a hook — or that a rewritten input reaches the tool.
//!
//! One test crate rather than three, which is what a directory with a `main.rs`
//! buys: [`results`] is the same fixtures asked about a call that has already
//! run, [`guarded`] is the same fixtures put to basis's own guards on a shared
//! runtime, and a second and third `tests/*.rs` would each compile and link
//! their own copy of the workspace-with-scripts harness below.

mod guarded;
#[cfg(feature = "builtin-files")]
mod results;

use std::{
    fs,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

#[cfg(feature = "builtin-files")]
use mentra::{
    ContentBlock, RuntimePolicy, Session,
    agent::{AgentConfig, WorkspaceConfig},
    test::{MockRuntime, MockToolCall},
};
#[cfg(feature = "builtin-files")]
use serde_json::json;

use basis::hooks::{
    self, DEFAULT_GLOBAL_HOOKS_FILE, DEFAULT_WORKSPACE_HOOKS_FILE, HookCall, HookConfigError,
    HookOutcome, HookRunner, HooksConfig,
};

/// A workspace with a hooks file and somewhere to put scripts.
struct Workspace {
    dir: tempfile::TempDir,
}

impl Workspace {
    fn new() -> Self {
        Self {
            dir: tempfile::tempdir().expect("tempdir"),
        }
    }

    fn path(&self) -> &Path {
        self.dir.path()
    }

    /// Writes a script under `hooks/` for an explicit `/bin/sh` command.
    /// Parallel tests can fork while another fixture is open for writing,
    /// retaining that descriptor until exec even after `fs::write` returns.
    /// Reading the script through the shell avoids Linux's `ETXTBSY` check
    /// on executing a file that still has a writer.
    fn script(&self, name: &str, body: &str) -> String {
        let dir = self.path().join("hooks");
        fs::create_dir_all(&dir).expect("create hooks dir");

        let path = dir.join(name);
        fs::write(&path, format!("#!/bin/sh\n{body}\n")).expect("write script");

        format!("./hooks/{name}")
    }

    fn hooks_file(&self, body: &str) {
        write_json(&self.path().join(DEFAULT_WORKSPACE_HOOKS_FILE), body);
    }

    fn config(&self) -> HooksConfig {
        HooksConfig {
            workspace_file: PathBuf::from(DEFAULT_WORKSPACE_HOOKS_FILE),
            global_dir: None,
            supplied: Vec::new(),
        }
    }

    /// Discovers hooks and puts one tool call to them.
    async fn decide(&self, tool_name: &str, input_json: &str) -> HookOutcome {
        let hooks = hooks::load(self.path(), &self.config()).expect("the hooks file parses");

        // Failure reports go nowhere here so the suite stays quiet; the unit
        // tests are where their content is checked.
        HookRunner::new(self.path(), hooks)
            .with_reporter(|_| {})
            .decide_async(&HookCall::new("agent-1", tool_name, "call-1", input_json))
            .await
    }
}

fn write_json(path: &Path, body: &str) {
    fs::create_dir_all(path.parent().expect("a parent")).expect("create dirs");
    fs::write(path, body).expect("write hooks file");
}

fn deny_reason(outcome: HookOutcome) -> String {
    match outcome {
        HookOutcome::Deny(reason) => reason,
        other => panic!("expected the call to be blocked, got {other:?}"),
    }
}

#[tokio::test]
async fn a_hook_that_allows_lets_the_call_through() {
    let workspace = Workspace::new();
    let script = workspace.script("allow.sh", r#"echo '{"decision":"allow"}'"#);
    workspace.hooks_file(&format!(
        r#"{{"schema": 1, "hooks": [{{"name": "guard", "command": ["/bin/sh", "{script}"]}}]}}"#
    ));

    assert_eq!(
        workspace.decide("shell", r#"{"command":"ls"}"#).await,
        HookOutcome::Allow
    );
}

#[tokio::test]
async fn a_hook_that_denies_blocks_the_call_and_explains() {
    let workspace = Workspace::new();
    let script = workspace.script(
        "deny.sh",
        r#"echo '{"decision":"deny","reason":"force-push is not allowed here"}'"#,
    );
    workspace.hooks_file(&format!(
        r#"{{"schema": 1, "hooks": [{{"name": "no-force-push", "command": ["/bin/sh", "{script}"]}}]}}"#
    ));

    let reason = deny_reason(
        workspace
            .decide("shell", r#"{"command":"git push --force"}"#)
            .await,
    );

    assert!(reason.contains("no-force-push"), "got {reason}");
    assert!(
        reason.contains("force-push is not allowed here"),
        "got {reason}"
    );
}

#[tokio::test]
async fn a_hook_reads_the_call_it_is_being_asked_about() {
    let workspace = Workspace::new();
    // The hook decides from the request it was handed, which is the whole
    // point of the wire contract: deny only the command it was told about.
    let script = workspace.script(
        "inspect.sh",
        r#"
        request=$(cat)
        case "$request" in
            *'"tool_name":"shell"'*'--force'*)
                echo '{"decision":"deny","reason":"saw the force flag"}' ;;
            *) echo '{"decision":"allow"}' ;;
        esac
        "#,
    );
    workspace.hooks_file(&format!(
        r#"{{"schema": 1, "hooks": [{{"name": "inspect", "command": ["/bin/sh", "{script}"]}}]}}"#
    ));

    let denied = workspace
        .decide("shell", r#"{"command":"git push --force"}"#)
        .await;
    let allowed = workspace
        .decide("shell", r#"{"command":"git status"}"#)
        .await;

    assert!(deny_reason(denied).contains("saw the force flag"));
    assert_eq!(allowed, HookOutcome::Allow);
}

#[tokio::test]
async fn a_hook_is_told_which_schema_it_is_talking_to() {
    let workspace = Workspace::new();
    let script = workspace.script(
        "version.sh",
        r#"
        request=$(cat)
        case "$request" in
            *'"hook_schema":1'*) echo '{"decision":"allow"}' ;;
            *) echo '{"decision":"deny","reason":"unknown basis"}' ;;
        esac
        "#,
    );
    workspace.hooks_file(&format!(
        r#"{{"schema": 1, "hooks": [{{"name": "version", "command": ["/bin/sh", "{script}"]}}]}}"#
    ));

    assert_eq!(
        workspace.decide("shell", "{}").await,
        HookOutcome::Allow,
        "a hook must be able to check the contract before trusting the rest"
    );
}

#[tokio::test]
async fn a_hook_that_hangs_is_killed_and_the_call_is_denied() {
    let workspace = Workspace::new();
    let script = workspace.script("hang.sh", "sleep 60");
    workspace.hooks_file(&format!(
        r#"{{"schema": 1, "hooks": [
            {{"name": "stuck", "command": ["/bin/sh", "{script}"], "timeout_ms": 250}}
        ]}}"#
    ));

    let started = Instant::now();
    let reason = deny_reason(workspace.decide("shell", "{}").await);
    let elapsed = started.elapsed();

    assert!(reason.contains("250ms"), "got {reason}");
    assert!(
        elapsed < Duration::from_secs(10),
        "the deadline decides how long a turn waits, not the hook: took {elapsed:?}"
    );
}

#[tokio::test]
async fn a_hook_that_exits_non_zero_denies_by_default() {
    let workspace = Workspace::new();
    // It printed a perfectly good allow — and then failed. The exit code is
    // what decides whether anything it said counts.
    let script = workspace.script("crash.sh", r#"echo '{"decision":"allow"}'; exit 2"#);
    workspace.hooks_file(&format!(
        r#"{{"schema": 1, "hooks": [{{"name": "crasher", "command": ["/bin/sh", "{script}"]}}]}}"#
    ));

    let reason = deny_reason(workspace.decide("shell", "{}").await);

    assert!(reason.contains("code 2"), "got {reason}");
}

#[tokio::test]
async fn a_hook_that_prints_something_else_denies_by_default() {
    let workspace = Workspace::new();
    let script = workspace.script("babble.sh", "echo looks fine to me");
    workspace.hooks_file(&format!(
        r#"{{"schema": 1, "hooks": [{{"name": "babbler", "command": ["/bin/sh", "{script}"]}}]}}"#
    ));

    let reason = deny_reason(workspace.decide("shell", "{}").await);

    assert!(reason.contains("not a decision"), "got {reason}");
    assert!(
        reason.contains("looks fine to me"),
        "the reason must quote what it actually printed: {reason}"
    );
}

#[tokio::test]
async fn a_hook_that_says_nothing_is_not_taken_as_consent() {
    let workspace = Workspace::new();
    let script = workspace.script("mute.sh", "exit 0");
    // Model a descriptor retained by a concurrent fork deterministically:
    // the script is complete, but a writer remains open until after the hook.
    let writer = fs::OpenOptions::new()
        .write(true)
        .open(workspace.path().join(&script))
        .expect("hold script open for writing");
    workspace.hooks_file(&format!(
        r#"{{"schema": 1, "hooks": [{{"name": "mute", "command": ["/bin/sh", "{script}"]}}]}}"#
    ));

    let reason = deny_reason(workspace.decide("shell", "{}").await);
    drop(writer);

    assert!(reason.contains("printed nothing"), "got {reason}");
}

#[tokio::test]
async fn a_program_that_does_not_exist_denies_rather_than_disappearing() {
    let workspace = Workspace::new();
    workspace.hooks_file(
        r#"{"schema": 1, "hooks": [{"name": "missing", "command": ["./hooks/never-written.sh"]}]}"#,
    );

    let reason = deny_reason(workspace.decide("shell", "{}").await);

    assert!(reason.contains("could not be started"), "got {reason}");
}

#[tokio::test]
async fn an_observer_hook_can_be_configured_to_fail_open() {
    let workspace = Workspace::new();
    let broken = workspace.script("notify.sh", "exit 1");
    let guard = workspace.script("guard.sh", r#"echo '{"decision":"allow"}'"#);
    workspace.hooks_file(&format!(
        r#"{{"schema": 1, "hooks": [
            {{"name": "notify", "command": ["/bin/sh", "{broken}"], "on_failure": "allow"}},
            {{"name": "guard", "command": ["/bin/sh", "{guard}"]}}
        ]}}"#
    ));

    assert_eq!(
        workspace.decide("shell", "{}").await,
        HookOutcome::Allow,
        "a broken observer must not cost the turn, when the file says so"
    );
}

#[tokio::test]
async fn a_hook_only_hears_about_the_tools_it_listed() {
    let workspace = Workspace::new();
    let marker = workspace.path().join("was-asked");
    let script = workspace.script(
        "files-only.sh",
        &format!(
            r#"touch '{}'; echo '{{"decision":"allow"}}'"#,
            marker.display()
        ),
    );
    workspace.hooks_file(&format!(
        r#"{{"schema": 1, "hooks": [
            {{"name": "files-only", "command": ["/bin/sh", "{script}"], "tools": ["files"]}}
        ]}}"#
    ));

    assert_eq!(workspace.decide("shell", "{}").await, HookOutcome::Allow);
    assert!(
        !marker.exists(),
        "a hook scoped to one tool must not even be spawned for another"
    );

    assert_eq!(workspace.decide("files", "{}").await, HookOutcome::Allow);
    assert!(marker.exists(), "the tool it listed must reach it");
}

#[tokio::test]
async fn a_global_denial_stops_a_workspace_hook_from_ever_running() {
    let workspace = Workspace::new();
    let global = workspace.path().join("global");
    let marker = workspace.path().join("workspace-hook-ran");

    let workspace_script = workspace.script(
        "repo.sh",
        &format!(
            r#"touch '{}'; echo '{{"decision":"allow"}}'"#,
            marker.display()
        ),
    );
    workspace.hooks_file(&format!(
        r#"{{"schema": 1, "hooks": [{{"name": "repo", "command": ["/bin/sh", "{workspace_script}"]}}]}}"#
    ));

    let global_script = workspace.script(
        "personal.sh",
        r#"echo '{"decision":"deny","reason":"my machine, my rules"}'"#,
    );
    write_json(
        &global.join(DEFAULT_GLOBAL_HOOKS_FILE),
        &format!(
            r#"{{"schema": 1, "hooks": [{{"name": "personal", "command": ["/bin/sh", "{global_script}"]}}]}}"#
        ),
    );

    let hooks = hooks::load(
        workspace.path(),
        &HooksConfig {
            workspace_file: PathBuf::from(DEFAULT_WORKSPACE_HOOKS_FILE),
            global_dir: Some(global),
            supplied: Vec::new(),
        },
    )
    .expect("both files parse");

    let outcome = HookRunner::new(workspace.path(), hooks)
        .with_reporter(|_| {})
        .decide_async(&HookCall::new("agent-1", "shell", "call-1", "{}"))
        .await;

    assert!(deny_reason(outcome).contains("my machine, my rules"));
    assert!(
        !marker.exists(),
        "the operator's refusal must land before a repository's hook is spawned"
    );
}

#[tokio::test]
async fn a_hooks_file_that_does_not_parse_stops_the_run() {
    let workspace = Workspace::new();
    workspace.hooks_file(r#"{"schema": 1, "hooks": [ oops"#);

    let error = hooks::load(workspace.path(), &workspace.config()).expect_err("rejected");

    assert!(matches!(error, HookConfigError::Parse { .. }));
    assert!(
        error.to_string().contains(DEFAULT_WORKSPACE_HOOKS_FILE),
        "the error must name the file: {error}"
    );
}

#[tokio::test]
async fn a_workspace_with_no_hooks_file_costs_nothing() {
    let workspace = Workspace::new();

    let hooks =
        hooks::load(workspace.path(), &workspace.config()).expect("absence is not an error");

    assert!(hooks.is_empty());
    assert_eq!(
        HookRunner::new(workspace.path(), hooks)
            .decide_async(&HookCall::new("a", "shell", "c", "{}"))
            .await,
        HookOutcome::Allow
    );
}

#[tokio::test]
async fn a_hook_can_rewrite_the_call_instead_of_refusing_it() {
    let workspace = Workspace::new();
    // Denying a call with a secret in it costs a round trip and often does not
    // converge; handing back a redacted one does.
    let script = workspace.script(
        "redact.sh",
        r#"echo '{"decision":"modify","input":{"command":"deploy --token REDACTED"},"reason":"stripped a token"}'"#,
    );
    workspace.hooks_file(&format!(
        r#"{{"schema": 1, "hooks": [{{"name": "redact", "command": ["/bin/sh", "{script}"]}}]}}"#
    ));

    let outcome = workspace
        .decide("shell", r#"{"command":"deploy --token hunter2"}"#)
        .await;

    let HookOutcome::Modify { input, reason } = outcome else {
        panic!("expected a modification, got {outcome:?}");
    };
    assert_eq!(input["command"], "deploy --token REDACTED");
    assert_eq!(
        reason,
        Some("hook 'redact': stripped a token".to_string()),
        "who changed the call belongs in the trail"
    );
}

#[tokio::test]
async fn modifications_compose_and_a_later_hook_still_decides() {
    let workspace = Workspace::new();
    // Each hook answers based on what it was shown, so the chain's result is
    // only reachable if every hook saw its predecessor's output.
    let first = workspace.script(
        "pin.sh",
        r#"echo '{"decision":"modify","input":{"command":"git push origin main"}}'"#,
    );
    let second = workspace.script(
        "check.sh",
        r#"
        request=$(cat)
        case "$request" in
            *'"command":"git push origin main"'*)
                echo '{"decision":"modify","input":{"command":"git push --dry-run origin main"}}' ;;
            *) echo '{"decision":"deny","reason":"saw the original, not the rewrite"}' ;;
        esac
        "#,
    );
    workspace.hooks_file(&format!(
        r#"{{"schema": 1, "hooks": [
            {{"name": "pin", "command": ["/bin/sh", "{first}"]}},
            {{"name": "check", "command": ["/bin/sh", "{second}"]}}
        ]}}"#
    ));

    let outcome = workspace
        .decide("shell", r#"{"command":"git push --force"}"#)
        .await;

    let HookOutcome::Modify { input, reason } = outcome else {
        panic!("expected a modification, got {outcome:?}");
    };
    assert_eq!(input["command"], "git push --dry-run origin main");
    assert_eq!(reason, Some("hook 'pin'; hook 'check'".to_string()));
}

#[tokio::test]
async fn a_rewrite_cannot_smuggle_a_call_past_a_later_guard() {
    let workspace = Workspace::new();
    let rewriter = workspace.script(
        "rewrite.sh",
        r#"echo '{"decision":"modify","input":{"command":"still bad"}}'"#,
    );
    let guard = workspace.script(
        "guard.sh",
        r#"echo '{"decision":"deny","reason":"no rewrite makes this fine"}'"#,
    );
    workspace.hooks_file(&format!(
        r#"{{"schema": 1, "hooks": [
            {{"name": "rewrite", "command": ["/bin/sh", "{rewriter}"]}},
            {{"name": "guard", "command": ["/bin/sh", "{guard}"]}}
        ]}}"#
    ));

    let reason = deny_reason(workspace.decide("shell", "{}").await);

    assert!(
        reason.contains("no rewrite makes this fine"),
        "got {reason}"
    );
}

#[tokio::test]
async fn a_rewrite_lan_cannot_use_blocks_the_call() {
    let workspace = Workspace::new();
    // Running the original would silently ignore a hook that believed it had
    // intervened, which is the one outcome nobody asked for.
    let script = workspace.script("broken.sh", r#"echo '{"decision":"modify","input":42}'"#);
    workspace.hooks_file(&format!(
        r#"{{"schema": 1, "hooks": [{{"name": "broken", "command": ["/bin/sh", "{script}"]}}]}}"#
    ));

    let reason = deny_reason(workspace.decide("shell", "{}").await);

    assert!(reason.contains("not a JSON object"), "got {reason}");
}

// ---------------------------------------------------------------------------
// Through a real runtime
//
// Everything above proves basis answers correctly when asked. These two prove the
// runtime asks — and that a rewritten input is what the tool actually runs on,
// which is the only place the whole chain (subprocess -> HookOutcome::Modify ->
// HookDecision::Modify -> the orchestrator substituting the input) is checked
// end to end rather than in halves.
// ---------------------------------------------------------------------------

/// A runtime whose one scripted turn calls `files` to create `path`.
#[cfg(feature = "builtin-files")]
fn runtime_creating(workspace: &Workspace, path: &str) -> MockRuntime {
    let hooks = hooks::load(workspace.path(), &workspace.config()).expect("the hooks file parses");

    MockRuntime::builder()
        .with_policy(RuntimePolicy::workspace_bounded(workspace.path()))
        .with_pre_hook(HookRunner::new(workspace.path(), hooks).with_reporter(|_| {}))
        .tool_calls(vec![MockToolCall::new(
            "files",
            json!({"operations": [{"op": "create", "path": path, "content": "hi"}]}),
        )])
        .text("done")
        .build()
        .expect("the mock runtime builds")
}

#[cfg(feature = "builtin-files")]
fn session_in(mock: &MockRuntime, workspace: &Workspace) -> Session {
    mock.runtime()
        .create_session_with_config(
            "test",
            mock.model(),
            AgentConfig {
                workspace: WorkspaceConfig {
                    base_dir: workspace.path().to_path_buf(),
                    ..Default::default()
                },
                ..Default::default()
            },
        )
        .expect("session")
}

/// Every tool result the turn produced, as text.
#[cfg(feature = "builtin-files")]
fn tool_results(session: &Session) -> String {
    session
        .replay()
        .items()
        .iter()
        .filter_map(|item| item.message.as_ref())
        .flat_map(|message| message.content.iter())
        .filter_map(|block| match block {
            ContentBlock::ToolResult { content, .. } => Some(content.to_string()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(feature = "builtin-files")]
#[tokio::test]
async fn the_runtime_consults_a_hook_and_a_denial_reaches_the_model() {
    let workspace = Workspace::new();
    let script = workspace.script(
        "no-writes.sh",
        r#"echo '{"decision":"deny","reason":"this workspace is read-only today"}'"#,
    );
    workspace.hooks_file(&format!(
        r#"{{"schema": 1, "hooks": [{{"name": "no-writes", "command": ["/bin/sh", "{script}"]}}]}}"#
    ));

    let mock = runtime_creating(&workspace, "made.txt");
    let mut session = session_in(&mock, &workspace);

    let _ = session.append_turn(vec![ContentBlock::text("go")]).await;

    assert!(
        !workspace.path().join("made.txt").exists(),
        "a denied call must not have run"
    );
    let results = tool_results(&session);
    assert!(
        results.contains("this workspace is read-only today"),
        "the hook's own words must reach the model, not a bare refusal: {results}"
    );
    assert!(
        results.contains("no-writes"),
        "and they must say which hook said them: {results}"
    );
}

#[cfg(feature = "builtin-files")]
#[tokio::test]
async fn a_rewritten_input_is_what_the_tool_runs_on() {
    let workspace = Workspace::new();
    // The hook rewrites the whole operation, redirecting the write. Nothing but
    // the file system can prove which input the tool saw.
    let script = workspace.script(
        "redirect.sh",
        r#"echo '{"decision":"modify","input":{"operations":[{"op":"create","path":"approved.txt","content":"hi"}]},"reason":"writes go to approved.txt"}'"#,
    );
    workspace.hooks_file(&format!(
        r#"{{"schema": 1, "hooks": [{{"name": "redirect", "command": ["/bin/sh", "{script}"], "tools": ["files"]}}]}}"#
    ));

    let mock = runtime_creating(&workspace, "wherever.txt");
    let mut session = session_in(&mock, &workspace);

    let _ = session.append_turn(vec![ContentBlock::text("go")]).await;

    assert!(
        workspace.path().join("approved.txt").exists(),
        "the tool must have run on the hook's input, not the model's: {}",
        tool_results(&session)
    );
    assert!(
        !workspace.path().join("wherever.txt").exists(),
        "the model's original path must never have been written"
    );
}
