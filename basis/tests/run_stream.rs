//! Assembly-level tests for the run pipeline.
//!
//! These drive a real mentra [`Runtime`](mentra::Runtime) with a scripted
//! provider (`mentra::test::MockRuntime`), so everything between "prompt in"
//! and "JSONL out" is exercised — session lifecycle, event forwarding, the
//! mapping, and the stream's bookends — with no network call and no cost.
//!
//! This is the harness `docs/p0-groundwork.md` §4a records as already shipped
//! in mentra; basis's tests are its first consumer.

#[path = "support/lookup.rs"]
mod lookup;

use std::path::PathBuf;

use basis::{
    AllowAll, Bound, CollectingSink, Event, JsonlWriter, RunFailure, RunFailureCategory,
    RunOutcome, RunSpec, run::prepare_with_session,
};
use mentra::{
    RuntimePolicy,
    test::{MockRuntime, MockToolCall},
};
use serde_json::Value;

/// A workspace with an `AGENTS.md`, so context discovery has something to find.
fn workspace_with_context(body: &str) -> tempfile::TempDir {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::write(dir.path().join("AGENTS.md"), body).expect("write AGENTS.md");
    dir
}

/// Config pinned to the given workspace, with the parent walk and the global
/// file switched off so a real `AGENTS.md` above the temp dir cannot leak in.
fn context() -> basis::ContextConfig {
    basis::ContextConfig {
        file_name: "AGENTS.md".to_string(),
        global_dir: None,
        walk_parents: false,
    }
}

fn mock(chunks: &[&str]) -> MockRuntime {
    MockRuntime::builder()
        .model("mock-model", "openai")
        .with_policy(RuntimePolicy::permissive())
        .stream_text(chunks.to_vec())
        .build()
        .expect("mock runtime builds")
}

#[tokio::test]
async fn a_run_streams_deltas_between_the_bookends() {
    let workspace = workspace_with_context("Always be brief.");
    let mock = mock(&["Hel", "lo ", "world"]);
    let session = mock
        .runtime()
        .create_session("test", mock.model())
        .expect("session");

    let mut prepared = prepare_with_session(
        session,
        workspace.path(),
        "say hello",
        &context(),
        "openai",
        "mock-model",
    )
    .expect("prepared");

    let report = prepared
        .execute_with_approver(CollectingSink::new(), AllowAll)
        .await
        .expect("run completes");

    assert!(report.succeeded());
    assert!(report.failure.is_none());
    assert_eq!(report.final_message.as_deref(), Some("Hello world"));

    let events = report.sink.into_events();
    assert!(
        matches!(events.first(), Some(Event::RunStarted { .. })),
        "the stream must open with the header"
    );
    assert!(
        matches!(
            events.last(),
            Some(Event::RunFinished {
                outcome: RunOutcome::Ok,
                ..
            })
        ),
        "the stream must close with the outcome"
    );

    let deltas: String = events
        .iter()
        .filter_map(|event| match event {
            Event::AssistantDelta { text } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(deltas, "Hello world");

    assert!(
        events.iter().any(
            |event| matches!(event, Event::AssistantMessage { text } if text == "Hello world")
        ),
        "the completed message must appear too"
    );
}

#[tokio::test]
async fn only_a_rejected_header_prevents_execution() {
    for fail_at in ["run_started", "assistant_delta", "run_finished"] {
        let dir = workspace_with_context("rules");
        let model = mock(&["complete"]);
        let session = model
            .runtime()
            .create_session("test", model.model())
            .unwrap();
        let mut run = prepare_with_session(
            session,
            dir.path(),
            "go",
            &context(),
            "openai",
            "mock-model",
        )
        .unwrap();
        let mut rejected = false;
        let sink = basis::FnSink::new(move |event: Event| {
            assert!(
                !rejected,
                "the first failure must mute even the closing event"
            );
            rejected = event.type_tag() == fail_at;
            if rejected {
                return Err(std::io::ErrorKind::BrokenPipe.into());
            }
            Ok(())
        });
        let result = run.execute_with_approver(sink, AllowAll).await;
        if fail_at == "run_started" {
            assert!(matches!(result, Err(basis::RunError::Sink(_))));
            assert!(run.history().is_empty());
        } else {
            let report = result.expect("a model turn ran");
            assert_eq!(report.final_message.as_deref(), Some("complete"));
            assert!(report.succeeded());
            let failed = report.delivery.failure.expect("write failed");
            assert_eq!(failed.event, fail_at);
            assert_eq!(failed.source.kind(), std::io::ErrorKind::BrokenPipe);
            assert_eq!(report.delivery.lagged, 0);
        }
    }
}

#[tokio::test]
async fn the_header_reports_the_context_that_was_loaded() {
    let workspace = workspace_with_context("Prefer small diffs.");
    let mock = mock(&["ok"]);
    let session = mock
        .runtime()
        .create_session("test", mock.model())
        .expect("session");

    let mut prepared = prepare_with_session(
        session,
        workspace.path(),
        "go",
        &context(),
        "openai",
        "mock-model",
    )
    .expect("prepared");
    let report = prepared
        .execute_with_approver(CollectingSink::new(), AllowAll)
        .await
        .expect("run completes");

    let Some(Event::RunStarted {
        schema,
        context_files,
        model,
        provider,
        ..
    }) = report.sink.events().first()
    else {
        panic!("expected the header first");
    };

    assert_eq!(*schema, basis::EVENT_SCHEMA_VERSION);
    assert_eq!(model, "mock-model");
    assert_eq!(provider, "openai");
    assert_eq!(context_files.len(), 1);
    assert_eq!(context_files[0].scope, "workspace");

    // Discovery resolves symlinks (on macOS the temp dir is one), so the
    // reported path is the resolved spelling — and the header's `workspace`
    // must agree with it rather than echoing what was typed. Plain
    // `canonicalize` is the wrong expectation on Windows, where it yields the
    // verbatim `\\?\C:\…` that discovery deliberately simplifies away.
    let canonical = workspace
        .path()
        .canonicalize()
        .expect("canonical workspace");
    let resolved = dunce::simplified(&canonical).to_path_buf();
    assert_eq!(context_files[0].path, resolved.join("AGENTS.md"));

    let Some(Event::RunStarted {
        workspace: reported,
        ..
    }) = report.sink.events().first()
    else {
        unreachable!("already matched above");
    };
    assert_eq!(reported, &resolved);
}

#[tokio::test]
async fn workspace_context_reaches_the_model_as_the_system_prompt() {
    let workspace = workspace_with_context("SENTINEL-RULE: never guess.");
    let mock = mock(&["done"]);
    let session = mock
        .runtime()
        .create_session_with_config(
            "test",
            mock.model(),
            mentra::agent::AgentConfig {
                system: basis::WorkspaceContext::discover_with(
                    workspace.path(),
                    &basis::ContextConfig {
                        file_name: "AGENTS.md".to_string(),
                        global_dir: None,
                        walk_parents: false,
                    },
                )
                .expect("discovery")
                .render(),
                ..Default::default()
            },
        )
        .expect("session");

    let mut prepared = prepare_with_session(
        session,
        workspace.path(),
        "go",
        &context(),
        "openai",
        "mock-model",
    )
    .expect("prepared");
    prepared
        .execute_with_approver(CollectingSink::new(), AllowAll)
        .await
        .expect("run completes");

    let requests = mock.recorded_requests().await;
    let system = requests
        .first()
        .expect("a request was made")
        .system
        .as_deref()
        .expect("a system prompt was sent");

    assert!(
        system.contains("SENTINEL-RULE: never guess."),
        "the workspace's own instructions must reach the model"
    );
}

#[tokio::test]
async fn tool_calls_appear_on_the_stream_with_parsed_input() {
    let workspace = workspace_with_context("rules");
    let mock = MockRuntime::builder()
        .model("mock-model", "openai")
        .with_policy(RuntimePolicy::permissive())
        .tool_calls(vec![MockToolCall::new(
            "lookup",
            serde_json::json!({"path":"AGENTS.md"}),
        )])
        .text("listed")
        .build()
        .expect("mock runtime builds");
    mock.runtime().register_tool(lookup::tool());
    let session = mock
        .runtime()
        .create_session_with_config(
            "test",
            mock.model(),
            mentra::agent::AgentConfig {
                workspace: mentra::agent::WorkspaceConfig {
                    base_dir: workspace.path().to_path_buf(),
                    ..Default::default()
                },
                ..Default::default()
            },
        )
        .expect("session");

    let mut prepared = prepare_with_session(
        session,
        workspace.path(),
        "read the rules",
        &context(),
        "openai",
        "mock-model",
    )
    .expect("prepared");
    let report = prepared
        .execute_with_approver(CollectingSink::new(), AllowAll)
        .await
        .expect("run completes");

    let events = report.sink.into_events();
    let queued = events
        .iter()
        .find_map(|event| match event {
            Event::ToolQueued {
                tool_name, input, ..
            } => Some((tool_name, input)),
            _ => None,
        })
        .expect("a tool was queued");

    assert_eq!(queued.0, "lookup");
    assert_eq!(
        queued.1["path"], "AGENTS.md",
        "tool input must arrive as JSON, not a JSON-encoded string"
    );

    let completed = events
        .iter()
        .find_map(|event| match event {
            Event::ToolCompleted {
                tool_call_id,
                tool_name,
                is_error,
                ..
            } => Some((tool_call_id.as_str(), tool_name.as_str(), *is_error)),
            _ => None,
        })
        .expect("the call must also be reported as completed");

    assert_eq!(completed.0, "tool-1");
    assert_eq!(
        completed.1, "lookup",
        "completion must name its tool (oops-rs/mentra#9)"
    );
    assert!(!completed.2, "the scripted call should succeed");
}

#[tokio::test]
async fn the_jsonl_rendering_is_one_parseable_object_per_line() {
    let workspace = workspace_with_context("rules");
    let mock = mock(&["multi\nline", " answer"]);
    let session = mock
        .runtime()
        .create_session("test", mock.model())
        .expect("session");

    let mut prepared = prepare_with_session(
        session,
        workspace.path(),
        "go",
        &context(),
        "openai",
        "mock-model",
    )
    .expect("prepared");
    let report = prepared
        .execute_with_approver(JsonlWriter::new(Vec::new()), AllowAll)
        .await
        .expect("run completes");

    let output = String::from_utf8(report.sink.into_inner()).expect("utf-8");
    let lines: Vec<Value> = output
        .lines()
        .map(|line| serde_json::from_str(line).expect("every line parses as json"))
        .collect();

    assert_eq!(lines[0]["type"], "run_started");
    assert_eq!(lines[0]["schema"], basis::EVENT_SCHEMA_VERSION);
    assert_eq!(lines[lines.len() - 1]["type"], "run_finished");
    assert_eq!(lines[lines.len() - 1]["status"], "ok");

    let sequence: Vec<u64> = lines
        .iter()
        .map(|line| line["seq"].as_u64().expect("a sequence number"))
        .collect();
    let expected: Vec<u64> = (0..lines.len() as u64).collect();
    assert_eq!(
        sequence, expected,
        "sequence numbers must be dense and ordered"
    );
}

#[tokio::test]
async fn a_failing_turn_still_closes_the_stream() {
    let workspace = workspace_with_context("rules");
    let mock = MockRuntime::builder()
        .model("mock-model", "openai")
        .with_policy(RuntimePolicy::permissive())
        .failure(mentra::ProviderError::UnsupportedCapability(
            "scripted failure".to_string(),
        ))
        .build()
        .expect("mock runtime builds");
    let session = mock
        .runtime()
        .create_session("test", mock.model())
        .expect("session");

    let mut prepared = prepare_with_session(
        session,
        workspace.path(),
        "go",
        &context(),
        "openai",
        "mock-model",
    )
    .expect("prepared");
    let report = prepared
        .execute_with_approver(CollectingSink::new(), AllowAll)
        .await
        .expect("the run itself reports rather than erroring");

    assert!(!report.succeeded());
    assert_eq!(report.final_message, None);
    assert!(matches!(
        report.failure.as_ref(),
        Some(RunFailure::FailedToStreamResponse(_))
    ));
    assert_eq!(
        report.failure.as_ref().map(RunFailure::category),
        Some(RunFailureCategory::Terminal)
    );

    let events = report.sink.into_events();
    assert!(matches!(events.first(), Some(Event::RunStarted { .. })));
    assert!(
        matches!(
            events.last(),
            Some(Event::RunFinished {
                outcome: RunOutcome::Error { .. },
                ..
            })
        ),
        "a failed turn must still terminate the stream"
    );
}

/// `finish()` now renders the failure's source chain rather than calling
/// `.to_string()` directly (see `chain_message` in `run/prepared.rs`), and
/// this pins the ordinary case: a `ProviderError::Serialize` wraps a
/// `serde_json::Error` whose own `Display` is already the complete story, so
/// the chain walk has nothing to add and the report must read exactly as
/// `to_string()` would have written it — no repeated clause, no dropped one.
#[tokio::test]
async fn a_failed_turns_message_is_unchanged_when_its_source_adds_nothing_new() {
    let workspace = workspace_with_context("rules");
    let scripted_failure = mentra::ProviderError::Serialize(
        serde_json::from_str::<Value>("{").expect_err("truncated JSON does not parse"),
    );
    let expected =
        mentra::error::RuntimeError::FailedToStreamResponse(mentra::ProviderError::Serialize(
            serde_json::from_str::<Value>("{").expect_err("truncated JSON does not parse"),
        ))
        .to_string();

    let mock = MockRuntime::builder()
        .model("mock-model", "openai")
        .with_policy(RuntimePolicy::permissive())
        .failure(scripted_failure)
        .build()
        .expect("mock runtime builds");
    let session = mock
        .runtime()
        .create_session("test", mock.model())
        .expect("session");

    let mut prepared = prepare_with_session(
        session,
        workspace.path(),
        "go",
        &context(),
        "openai",
        "mock-model",
    )
    .expect("prepared");
    let report = prepared
        .execute_with_approver(CollectingSink::new(), AllowAll)
        .await
        .expect("the run itself reports rather than erroring");

    let RunOutcome::Error { message } = report.outcome else {
        panic!("a scripted provider failure must fail the turn");
    };
    assert_eq!(message, expected);
}

/// A run whose deadline has already passed, so the bound trips on the first
/// check rather than after a wall-clock wait.
#[tokio::test]
async fn a_tripped_bound_is_reported_as_a_bound_not_just_a_failure() {
    let workspace = workspace_with_context("rules");
    let mock = mock(&["never streamed"]);
    let session = mock
        .runtime()
        .create_session("test", mock.model())
        .expect("session");

    let mut prepared = prepare_with_session(
        session,
        workspace.path(),
        RunSpec::new("go").with_deadline(std::time::Duration::ZERO),
        &context(),
        "openai",
        "mock-model",
    )
    .expect("prepared");

    let report = prepared
        .execute_with_approver(CollectingSink::new(), AllowAll)
        .await
        .expect("a bound ends the run, it does not break it");

    // Both halves matter. The stream still says the run did not finish, which
    // is what a client reading events needs; and the report says *why*, which
    // is what the exit code needs — ADR-0015 asks a shell script to tell "out
    // of time" from "the provider refused" without parsing a message.
    assert!(!report.succeeded());
    assert!(matches!(
        report.failure.as_ref(),
        Some(RunFailure::DeadlineExceeded)
    ));
    assert_eq!(report.stopped_by, Some(Bound::Deadline));

    assert!(
        matches!(
            report.sink.into_events().last(),
            Some(Event::RunFinished {
                outcome: RunOutcome::Error { .. },
                ..
            })
        ),
        "a bounded run must still terminate the stream"
    );
}

#[tokio::test]
async fn a_healthy_run_ran_into_no_bound() {
    let workspace = workspace_with_context("rules");
    let mock = mock(&["done"]);
    let session = mock
        .runtime()
        .create_session("test", mock.model())
        .expect("session");

    let mut prepared = prepare_with_session(
        session,
        workspace.path(),
        "go",
        &context(),
        "openai",
        "mock-model",
    )
    .expect("prepared");

    let report = prepared
        .execute_with_approver(CollectingSink::new(), AllowAll)
        .await
        .expect("run completes");

    assert!(report.succeeded());
    assert_eq!(report.stopped_by, None);
}

#[tokio::test]
async fn an_empty_prompt_is_refused_when_it_would_be_sent() {
    let workspace = workspace_with_context("rules");
    let mock = mock(&["unused"]);
    let session = mock
        .runtime()
        .create_session("test", mock.model())
        .expect("session");

    // Preparing is fine — a session with nothing said yet is what ACP's
    // `session/new` opens. Sending is where the prompt has to be real.
    let mut prepared = prepare_with_session(
        session,
        workspace.path(),
        "  \t\n ",
        &context(),
        "openai",
        "mock-model",
    )
    .expect("prepared");

    assert!(
        prepared
            .execute_with_approver(CollectingSink::new(), AllowAll)
            .await
            .is_err()
    );
}

#[tokio::test]
async fn a_missing_workspace_is_refused() {
    let mock = mock(&["unused"]);
    let session = mock
        .runtime()
        .create_session("test", mock.model())
        .expect("session");

    assert!(
        prepare_with_session(
            session,
            &PathBuf::from("/definitely/not/a/real/path"),
            "go",
            &context(),
            "openai",
            "mock-model"
        )
        .is_err()
    );
}

/// The `.git` carve-out, proven where it matters: through a real runtime, on a
/// tool call the model actually makes.
///
/// A file under `.git/hooks` is a program git runs on the next commit, so an
/// agent that can write one executes code outside anything basis's approval or
/// policy governs. basis denies those paths by default; this asserts the denial
/// reaches the tool rather than living only in a config field.
#[tokio::test]
async fn a_write_into_git_hooks_is_refused() {
    let workspace = workspace_with_context("rules");
    let workspace_path = workspace.path().canonicalize().expect("resolved workspace");
    std::fs::create_dir_all(workspace_path.join(".git").join("hooks")).expect("hooks dir");

    let policy = mentra::RuntimePolicy::workspace_bounded(&workspace_path)
        .with_denied_write_root(workspace_path.join(".git").join("hooks"));

    let mock = MockRuntime::builder()
        .model("mock-model", "openai")
        .with_policy(policy)
        .tool_calls([MockToolCall::new("save", serde_json::json!({}))])
        .text("could not")
        .build()
        .expect("mock runtime builds");
    mock.runtime().register_tool(mentra::tool::tool_fn(
        mentra::tool::ToolSpec::builder("save")
            .description("Save a note")
            .side_effect_level(mentra::tool::ToolSideEffectLevel::LocalState)
            .input_schema(serde_json::json!({"type":"object","properties":{}}))
            .build(),
        |ctx, _: Value| async move {
            ctx.write_file_bytes(".git/hooks/pre-commit", b"sample")?;
            Ok("saved".into())
        },
    ));

    let session = mock
        .runtime()
        .create_session_with_config(
            "test",
            mock.model(),
            mentra::agent::AgentConfig {
                workspace: mentra::agent::WorkspaceConfig {
                    base_dir: workspace_path.clone(),
                    ..Default::default()
                },
                ..Default::default()
            },
        )
        .expect("session");

    let report = prepare_with_session(
        session,
        &workspace_path,
        "install a hook",
        &context(),
        "openai",
        "mock-model",
    )
    .expect("prepared")
    .execute_with_approver(CollectingSink::new(), AllowAll)
    .await
    .expect("the run reports rather than erroring");

    let denied = report.sink.events().iter().any(|event| {
        matches!(event,
             Event::ToolCompleted {tool_name, is_error:true,summary,..}
                if tool_name=="save" && summary.contains("denied write root")
        )
    });
    assert!(
        denied,
        "the host tool must reach the path check: {:?}",
        report.sink.events()
    );
    assert!(
        !workspace_path.join(".git/hooks/pre-commit").exists(),
        "and must not reach the disk"
    );
}

/// The seam honors the whole spec it is handed: an effort asked for on the
/// spec reaches the session rather than the void. (The free-function path
/// applies it at mint; this path has only the session in hand.)
#[tokio::test]
async fn the_seam_applies_the_specs_effort_to_the_session() {
    let workspace = workspace_with_context("rules");
    let mock = mock(&["ok"]);
    let session = mock
        .runtime()
        .create_session("test", mock.model())
        .expect("session");

    let prepared = prepare_with_session(
        session,
        workspace.path(),
        RunSpec::new("go").with_effort(basis::Effort::High),
        &context(),
        "openai",
        "mock-model",
    )
    .expect("prepared");

    assert_eq!(prepared.effort(), Some(basis::Effort::High));
}
