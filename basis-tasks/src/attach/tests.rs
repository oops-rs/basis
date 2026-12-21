//! The attach executor's semantic pins, driven without a model: recorded
//! completions, the settle pass's ordering and containment, cancel and
//! deadline boundaries, and the runtime recipe.

use super::*;
use crate::approve::Approve;
use crate::state::{MessageState, RunOptions};
use serde_json::{Value, json};

fn handle(index: u8) -> String {
    format!("0123456789abcdef/{index:032x}")
}

fn record(
    data: &DataDir,
    task: &str,
    parent: Option<&str>,
    detached: bool,
    pending: Option<Terminal>,
) -> AgentPaths {
    let paths = data.agent_dir(task).unwrap();
    std::fs::create_dir_all(paths.dir()).unwrap();
    let mut meta = TaskMeta::new(
        task.to_string(),
        parent.map(str::to_string),
        detached,
        "/repo".to_string(),
        "do not run".to_string(),
        RunOptions {
            provider: Some("not-a-provider".to_string()),
            approve: Approve::Never,
            ..RunOptions::default()
        },
        None,
    );
    meta.pending_terminal = pending;
    save_meta(&paths, &meta).unwrap();
    paths
}

fn data() -> (tempfile::TempDir, DataDir) {
    let dir = tempfile::tempdir().unwrap();
    let data = DataDir::from_path(dir.path()).unwrap();
    (dir, data)
}

async fn drive_attached(data: &DataDir, task: &str) -> Value {
    let paths = data.agent_dir(task).unwrap();
    let guard = try_attach(&paths).unwrap().expect("lock is free");
    drive(data, task, guard, &DriveContext::default())
        .await
        .expect("drives without error")
        .expect("nothing else claims this conversation, so this attempt settles")
}

#[tokio::test]
async fn restoring_the_position_distinguishes_a_rollback_from_a_committed_answer() {
    let (dir, data) = data();
    let task = handle(1);
    let paths = record(&data, &task, None, true, None);
    let id = inbox::enqueue(&paths, &task, "same".into()).unwrap();
    let mock = mentra::test::MockRuntime::builder()
        .model("mock-model", "openai")
        .text("earlier")
        .text("latest")
        .build()
        .unwrap();
    let session = mock.runtime().create_session("test", mock.model()).unwrap();
    let mut run = basis::run::prepare_with_session(
        session,
        dir.path(),
        "same",
        &basis::ContextConfig::none(),
        "openai",
        "mock-model",
    )
    .unwrap();
    run.execute_with_approver(basis::NullSink, AllowAll)
        .await
        .unwrap();
    let input = TaskInput::Message(id.clone());
    let mut meta = load_meta(&paths).unwrap();
    resume::begin(&paths, &mut meta, &run, &input, false).unwrap();
    // Crash after persisting the intention, both before and after claiming.
    for _ in 0..2 {
        let mut loaded = load_meta(&paths).unwrap();
        assert!(
            matches!(resume::recover(&paths, &mut loaded, &run).unwrap(), Step::Submit(got) if got == input)
        );
        assert_eq!(inbox::claim(&paths, &id).unwrap(), "same");
    }
    run.send_with_options("same", basis::NullSink, AllowAll, TurnOptions::default())
        .await
        .unwrap();
    // Mentra committed the message but the driver's receipt was never written.
    let mut loaded = load_meta(&paths).unwrap();
    assert!(
        matches!(resume::recover(&paths, &mut loaded, &run).unwrap(), Step::Answered(answer) if answer.result == "latest")
    );
    assert_eq!(
        inbox::load(&paths).unwrap()[0]
            .reply
            .as_ref()
            .unwrap()
            .result,
        "latest"
    );
}

#[tokio::test]
async fn repeated_reads_and_continuations_replace_the_same_turn_total() {
    let (dir, data) = data();
    let task = handle(1);
    let paths = record(&data, &task, None, true, None);
    let mock = mentra::test::MockRuntime::builder()
        .model("mock-model", "openai")
        .tool_calls(vec![
            mentra::test::MockToolCall::new("check_background", json!({})),
            mentra::test::MockToolCall::new("check_background", json!({})),
        ])
        .text("done")
        .build()
        .unwrap();
    let session = mock
        .runtime()
        .create_session("meter", mock.model())
        .unwrap();
    let mut run = basis::run::prepare_with_session(
        session,
        dir.path(),
        "count",
        &basis::ContextConfig::none(),
        "openai",
        "mock-model",
    )
    .unwrap();
    let mut meta = load_meta(&paths).unwrap();
    meta.tool_calls = 5;
    resume::begin(&paths, &mut meta, &run, &TaskInput::Prompt, false).unwrap();
    let report = run
        .execute_with_approver(basis::NullSink, AllowAll)
        .await
        .unwrap();
    assert_eq!(report.tool_calls, 2);
    assert_eq!(load_meta(&paths).unwrap().tool_calls, 5);
    for _ in 0..2 {
        meter::finish(&mut meta, &run).unwrap();
        assert_eq!(meta.tool_calls, 7);
        resume::begin(&paths, &mut meta, &run, &TaskInput::Prompt, true).unwrap();
        meta = load_meta(&paths).unwrap();
    }

    // A new task on an old conversation has not made a call. It must
    // neither inherit the preceding reservations nor count them twice.
    meta.tool_calls = 0;
    resume::begin(&paths, &mut meta, &run, &TaskInput::Prompt, false).unwrap();
    meter::finish(&mut meta, &run).unwrap();
    assert_eq!(meta.tool_calls, 0);
}

#[tokio::test]
async fn a_receipt_saved_before_inbox_publication_settles_without_a_provider() {
    let (_dir, data) = data();
    let task = handle(1);
    let paths = record(&data, &task, None, true, None);
    let id = inbox::enqueue(&paths, &task, "question".into()).unwrap();
    inbox::claim(&paths, &id).unwrap();
    let mut meta = load_meta(&paths).unwrap();
    meta.usage.input_tokens = 7;
    meta.usage.output_tokens = 3;
    let reply = MessageReply {
        result: "committed".into(),
        result_truncated: true,
        stopped_by: Some(Bound::TokenBudget),
    };
    meta.turn = Some(TurnCheckpoint::Answered {
        input: TaskInput::Message(id),
        reply: reply.clone(),
    });
    save_meta(&paths, &meta).unwrap();
    assert_eq!(
        inbox::load(&paths).unwrap()[0].state,
        MessageState::InFlight
    );
    let terminal = drive_attached(&data, &task).await;
    assert_eq!(terminal["result"], "committed");
    assert_eq!(terminal["result_truncated"], true);
    assert_eq!(terminal["stopped_by"], "token_budget");
    assert_eq!(terminal["usage"]["input_tokens"], 7);
    assert_eq!(inbox::load(&paths).unwrap()[0].reply, Some(reply));
    assert!(inbox::enqueue(&paths, &task, "too late".into()).is_err());
}

#[tokio::test]
async fn a_recorded_completion_resumes_to_the_same_terminal() {
    let (_dir, data) = data();
    let task = handle(1);
    // The kill window: the worker finished (pending recorded) but died
    // before the terminal write. The next attach skips the model.
    let paths = record(
        &data,
        &task,
        None,
        true,
        Some(Terminal::Succeeded {
            result: "done".to_string(),
        }),
    );

    let payload = drive_attached(&data, &task).await;
    assert_eq!(payload, json!({"state": "succeeded", "result": "done"}));
    assert_eq!(read_terminal(&paths).unwrap().unwrap(), payload);
    // Repeatable: another attach observes, never reruns.
    assert_eq!(drive_attached(&data, &task).await, payload);
}

#[tokio::test]
async fn successful_parent_finalizes_only_after_attached_child() {
    let (_dir, data) = data();
    let (parent, child) = (handle(1), handle(2));
    let parent_paths = record(
        &data,
        &parent,
        None,
        true,
        Some(Terminal::Succeeded {
            result: "parent".to_string(),
        }),
    );
    let child_paths = record(
        &data,
        &child,
        Some(&parent),
        false,
        Some(Terminal::Succeeded {
            result: "child".to_string(),
        }),
    );

    let payload = drive_attached(&data, &parent).await;
    assert_eq!(payload["result"], "parent");
    assert_eq!(
        read_terminal(&child_paths).unwrap().unwrap()["result"],
        "child",
        "the settle pass drives the child before the parent's terminal"
    );
    assert!(read_terminal(&parent_paths).unwrap().is_some());
    assert!(
        !cancel_requested(&child_paths),
        "a successful parent does not cancel its children"
    );
}

#[tokio::test]
async fn failed_parent_cancels_children_but_not_detached_work() {
    let (_dir, data) = data();
    let (parent, child, independent) = (handle(1), handle(2), handle(3));
    record(
        &data,
        &parent,
        None,
        true,
        Some(Terminal::Failed {
            error: "boom".to_string(),
        }),
    );
    let child_paths = record(&data, &child, Some(&parent), false, None);
    let independent_paths = record(&data, &independent, Some(&parent), true, None);

    let payload = drive_attached(&data, &parent).await;
    assert_eq!(payload, json!({"state": "failed", "error": "boom"}));
    assert_eq!(
        read_terminal(&child_paths).unwrap().unwrap(),
        json!({"state": "cancelled"}),
        "a failing parent cancels and settles its attached child"
    );
    assert!(
        read_terminal(&independent_paths).unwrap().is_none()
            && !cancel_requested(&independent_paths),
        "detached work does not hold or inherit parent scope"
    );
}

#[tokio::test]
async fn cancel_before_any_turn_settles_without_a_model() {
    let (_dir, data) = data();
    let task = handle(1);
    // The bogus provider guarantees this test fails loudly if the
    // executor ever reaches runtime construction.
    let paths = record(&data, &task, None, true, None);
    request_cancel(&paths, None).unwrap();

    let payload = drive_attached(&data, &task).await;
    assert_eq!(payload, json!({"state": "cancelled"}));
}

#[tokio::test]
async fn a_deadline_bounds_an_agent_nobody_attached_to_in_time() {
    let (_dir, data) = data();
    let task = handle(1);
    let paths = record(&data, &task, None, true, None);
    let mut meta = load_meta(&paths).unwrap();
    meta.deadline_at_ms = Some(now_ms().saturating_sub(1));
    save_meta(&paths, &meta).unwrap();

    let payload = drive_attached(&data, &task).await;
    assert_eq!(payload["state"], "failed");
    assert_eq!(payload["stopped_by"], "deadline");
}

#[tokio::test]
async fn a_late_cancel_replaces_a_pending_completion() {
    let (_dir, data) = data();
    let task = handle(1);
    let paths = record(
        &data,
        &task,
        None,
        true,
        Some(Terminal::Succeeded {
            result: "done".to_string(),
        }),
    );
    request_cancel(&paths, None).unwrap();

    let payload = drive_attached(&data, &task).await;
    assert_eq!(payload, json!({"state": "cancelled"}));
}

#[tokio::test]
async fn a_duration_too_large_to_be_a_deadline_waits_rather_than_panics() {
    let (_dir, data) = data();
    let task = handle(1);
    record(
        &data,
        &task,
        None,
        true,
        Some(Terminal::Succeeded {
            result: "done".to_string(),
        }),
    );
    // `Instant::now() + Duration::MAX` panics; the deadline has to saturate
    // instead, and a task that already has a terminal record must still
    // return it immediately — proof the saturated deadline never blocks a
    // wait that had no need to.
    let outcome = wait_for_terminal(&data, &task, Duration::MAX, &DriveContext::default())
        .await
        .expect("does not panic");
    assert_eq!(
        outcome,
        WaitOutcome::Terminal(TerminalRecord::from_raw(
            json!({"state": "succeeded", "result": "done"})
        ))
    );
}

#[tokio::test]
async fn terminal_failure_resolves_unanswered_messages() {
    let (_dir, data) = data();
    let task = handle(1);
    let paths = record(&data, &task, None, true, None);
    let first = inbox::enqueue(&paths, &task, "first".to_string()).unwrap();
    let second = inbox::enqueue(&paths, &task, "second".to_string()).unwrap();
    inbox::claim(&paths, &first).unwrap();
    // The worker fails after accepting the messages.
    let mut meta = load_meta(&paths).unwrap();
    meta.pending_terminal = Some(Terminal::Failed {
        error: "provider failed".to_string(),
    });
    save_meta(&paths, &meta).unwrap();

    drive_attached(&data, &task).await;
    let messages = inbox::load(&paths).unwrap();
    let terminal = read_terminal(&paths).unwrap().unwrap();
    for id in [first, second] {
        let payload = inbox::message_payload_for_dispatch(&task, &messages, &id, Some(&terminal))
            .unwrap()
            .expect("terminal resolves the message");
        assert_eq!(payload["state"], "failed");
        assert_eq!(payload["message"], id);
    }
}

/// T1: the settle pass's two writes are ordered so a crash between them
/// leaves a *resumable* task, never a settled one with a message it can no
/// longer re-sweep. Reconstructed directly as the crash window itself —
/// `finish_unanswered_durably` returns before the terminal write it is
/// supposed to precede — rather than by actually killing a process.
#[tokio::test]
async fn a_crash_between_the_settle_pass_writes_recovers_on_the_next_attach() {
    let (_dir, data) = data();
    let task = handle(1);
    let paths = record(&data, &task, None, true, None);
    let stranded = inbox::enqueue(&paths, &task, "are you there".to_string()).unwrap();

    // What run_model has already done by the time settle is ever reached:
    // pending_terminal recorded, durably, before either of settle's writes.
    let mut meta = load_meta(&paths).unwrap();
    meta.pending_terminal = Some(Terminal::Succeeded {
        result: "done".to_string(),
    });
    save_meta(&paths, &meta).unwrap();

    // The crash window: only the inbox write lands. Dropping the guard
    // without writing the terminal is the "process died right here" this
    // test stands in for.
    drop(inbox::finish_unanswered_durably(&paths).unwrap());
    assert!(
        read_terminal(&paths).unwrap().is_none(),
        "no terminal record crossed the crash — the task is still resumable"
    );
    let swept = inbox::load(&paths).unwrap();
    assert_eq!(
        swept
            .iter()
            .find(|message| message.id == stranded)
            .unwrap()
            .state,
        MessageState::Delivered,
        "the inbox write landed before the crash"
    );

    // The next attach recovers without a model turn: pending_terminal
    // survived, so run_model is skipped and settle simply finishes what it
    // started — re-sweeping (idempotent) and completing the terminal write.
    let payload = drive_attached(&data, &task).await;
    assert_eq!(payload, json!({"state": "succeeded", "result": "done"}));

    // And the message the crash stranded resolves — terminal-tagged, since
    // it was never individually replied to.
    let terminal = read_terminal(&paths).unwrap().unwrap();
    let messages = inbox::load(&paths).unwrap();
    let resolved =
        inbox::message_payload_for_dispatch(&task, &messages, &stranded, Some(&terminal))
            .unwrap()
            .expect("no longer stranded");
    assert_eq!(resolved["state"], "succeeded");
    assert_eq!(resolved["message"], stranded);
}

/// T2(b): a conversation already claimed — another lock holder standing in
/// for a sibling task already inside `Workspace::resume` on the same agent
/// id — is observed, not raced: `drive` backs off with `None` rather than
/// attempting the same resume, settles nothing, and releases the task's own
/// attach lock so a later attempt can retry once the conversation frees up.
#[tokio::test]
async fn a_claimed_conversation_is_observed_not_raced() {
    let (_dir, data) = data();
    let task = handle(1);
    let paths = record(&data, &task, None, true, None);
    let mut meta = load_meta(&paths).unwrap();
    meta.continues = Some("conversation-1".to_string());
    save_meta(&paths, &meta).unwrap();

    let (key, _) = valid_task_handle(&task).unwrap();
    let held = try_conversation(&data, key, "conversation-1")
        .unwrap()
        .expect("nobody else holds it yet");

    let guard = try_attach(&paths).unwrap().expect("lock is free");
    let outcome = drive(&data, &task, guard, &DriveContext::default())
        .await
        .expect("backing off is not an error");
    assert!(
        outcome.is_none(),
        "a claimed conversation is observed, not driven"
    );
    assert!(
        read_terminal(&paths).unwrap().is_none(),
        "nothing settled while the conversation was claimed elsewhere"
    );
    assert!(
        try_attach(&paths).unwrap().is_some(),
        "backing off releases this task's own attach lock for a later attempt"
    );

    drop(held);
    drive_attached(&data, &task).await;
    assert!(
        read_terminal(&paths).unwrap().is_some(),
        "once the conversation frees up, the next attempt makes progress"
    );
}

#[test]
fn attached_deadlines_can_only_narrow_the_parent() {
    assert_eq!(earlier_deadline(Some(20), Some(10)), Some(10));
    assert_eq!(earlier_deadline(None, Some(10)), Some(10));
    assert_eq!(earlier_deadline(Some(20), None), Some(20));
    assert_eq!(earlier_deadline(None, None), None);
}

/// Asserted through `Debug` because the recipe's fields are private and
/// its values are redacted; the names and the store directory are what a
/// regression would drop.
#[test]
fn a_task_runs_on_the_workspace_store_and_knows_which_task_it_is() {
    let (_dir, data) = data();
    let (parent, child) = (handle(1), handle(2));
    record(&data, &parent, None, true, None);
    let child_paths = record(&data, &child, Some(&parent), false, None);
    let mut meta = load_meta(&child_paths).unwrap();
    meta.options.provider = None;
    save_meta(&child_paths, &meta).unwrap();

    let printed = format!("{:?}", task_runtime(&data, &child, &meta).unwrap());
    let store = data.store_dir("0123456789abcdef");
    assert!(
        printed.contains(&format!("Directory({store:?})")),
        "{printed}"
    );
    assert!(printed.contains("BASIS_TASK_ID"), "{printed}");
    assert!(printed.contains("BASIS_DATA_DIR"), "{printed}");
    assert!(printed.contains("BASIS_PARENT_TASK_ID"), "{printed}");

    meta.parent = None;
    let root = format!("{:?}", task_runtime(&data, &child, &meta).unwrap());
    assert!(
        !root.contains("BASIS_PARENT_TASK_ID"),
        "a root task has no parent to name"
    );
}

#[test]
fn an_unknown_provider_fails_the_task_rather_than_going_unread() {
    let (_dir, data) = data();
    let task = handle(1);
    let paths = record(&data, &task, None, true, None);
    let meta = load_meta(&paths).unwrap();
    let runtime = task_runtime(&data, &task, &meta).expect("base runtime");
    assert!(run_parts(&meta, runtime, &paths).is_err());
}

// ---------------------------------------------------------------------------
// The refusal a durable rule used to outrank
// ---------------------------------------------------------------------------

/// A scripted turn that writes a file: one consequential call, which is all
/// [`gated`] has anything to say about.
#[cfg(feature = "builtin-files")]
fn writing_mock(workspace: &std::path::Path) -> mentra::test::MockRuntime {
    mentra::test::MockRuntime::builder()
        .model("mock-model", "openai")
        // Not permissive, and carrying the authorizer a basis-built runtime
        // would: the `Prompt` this surfaces is exactly what a remembered rule
        // gets to answer.
        .with_policy(mentra::RuntimePolicy::workspace_bounded(workspace))
        .with_tool_authorizer(basis::ApprovalGate::new())
        .tool_calls(vec![mentra::test::MockToolCall::new(
            "files",
            json!({
                "operations": [{ "op": "create", "path": "made.txt", "content": "hi" }]
            }),
        )])
        .text("done")
        .build()
        .expect("mock runtime builds")
}

/// Prepares the scripted run against `workspace`, seeds the durable allow no
/// attach can clear, applies `mode` the way [`drive`] does, and runs it.
/// Reports whether the write happened, and how many permission requests the
/// run raised — the second is what tells the two tests below apart from a
/// dead seed, since a live rule and a refusing gate both leave the write
/// undone.
///
/// The rule is **Global**-scope and written before the first turn, so it is the
/// standing override a recorded mode has to survive: basis clears session scope
/// at resume and nothing clears this, and it resolves the runtime gate's
/// `Prompt` with no permission request ever raised.
#[cfg(feature = "builtin-files")]
async fn wrote_a_file_under(mode: Approve, workspace: &std::path::Path) -> (bool, usize) {
    let mock = writing_mock(workspace);
    let session = mock
        .runtime()
        .create_session_with_config(
            "test",
            mock.model(),
            mentra::agent::AgentConfig {
                workspace: mentra::agent::WorkspaceConfig {
                    base_dir: workspace.to_path_buf(),
                    ..Default::default()
                },
                ..Default::default()
            },
        )
        .expect("session");

    let run = basis::run::prepare_with_session(
        session,
        workspace,
        "make a file",
        &basis::ContextConfig {
            file_name: "AGENTS.md".to_string(),
            global_dir: None,
            walk_parents: false,
        },
        "openai",
        "mock-model",
    )
    .expect("prepared");

    run.session()
        .permission_handle()
        .remember_rule(mentra::session::RememberedRule {
            key: mentra::session::RuleKey {
                tool_name: "files".to_string(),
                // Every call to the tool, which is what a host seeding a
                // standing allow writes.
                pattern: None,
            },
            allow: true,
            scope: mentra::session::PermissionRuleScope::Global,
            reason: None,
        })
        .expect("the rule is remembered");

    let mut run = gated(run, mode);
    let approver = approver(mode, &DriveContext::default()).expect("no host is needed to refuse");
    let report = time::timeout(
        Duration::from_secs(10),
        run.execute_with_approver(basis::CollectingSink::new(), approver),
    )
    .await
    .expect("a refusal never waits on anyone, so this must not hang")
    .expect("the run completes");

    let asked = report
        .sink
        .events()
        .iter()
        .filter(|event| matches!(event, basis::Event::PermissionRequested { .. }))
        .count();

    (workspace.join("made.txt").exists(), asked)
}

#[cfg(feature = "builtin-files")]
#[tokio::test]
async fn a_durable_rule_cannot_allow_what_never_refuses() {
    // The bypass this pairing exists to close. A Global-scope allow seeded
    // before the task's first turn resolves the runtime gate's `Prompt` ahead
    // of `DenyAll`, so until the gate went on, a task recorded to refuse could
    // be talked out of it by a rule no attach of that task wrote.
    //
    // Read with its mirror below: this one alone would pass just as happily
    // against a dead rule, since `never` refuses at the approver too. The
    // mirror's `asked == 0` assertion is what actually tells a live seed from
    // an inert one — a refusal here proves nothing about whether the rule was
    // ever consulted.
    let workspace = tempfile::tempdir().expect("tempdir");
    let (written, _asked) = wrote_a_file_under(Approve::Never, workspace.path()).await;

    assert!(
        !written,
        "a durable allow must not outlive the recorded mode that refuses it"
    );
}

#[cfg(feature = "builtin-files")]
#[tokio::test]
async fn a_durable_rule_still_answers_where_the_task_would_have_allowed() {
    // The other half, and the one that actually discriminates the pair:
    // `always` installs no authorizer of its own, so the runtime's gate still
    // surfaces the call and the remembered rule still resolves it with nobody
    // asked. A dead seed would still let the write through here (nothing
    // refuses `always`), but it would cost a permission request the live rule
    // never raises — so `asked == 0` is what would catch the seed above going
    // inert, not the write itself.
    let workspace = tempfile::tempdir().expect("tempdir");
    let (written, asked) = wrote_a_file_under(Approve::Always, workspace.path()).await;

    assert!(
        written,
        "a seeded rule must still answer for a mode that permits the call"
    );
    assert_eq!(
        asked, 0,
        "and it must answer without asking, or the seed was never really live"
    );
}

mod accounting;
