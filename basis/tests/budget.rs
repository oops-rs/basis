//! One allowance, several runs: what a [`BudgetPool`] does against a real turn.
//!
//! The unit tests in `src/budget.rs` check the arithmetic. These check the two
//! claims that only a driven turn can settle:
//!
//! 1. **Spending reaches the pool as it happens.** The pool is not a tally basis
//!    reconciles afterwards — it is the counter mentra adds each round's usage
//!    to, so `pool.spent()` moves because a run ran, without anyone settling
//!    anything.
//! 2. **A spent pool refuses rather than sending.** The turn ends before the
//!    prompt goes out, the endpoint is never contacted, and the conversation is
//!    left as it was.
//!
//! An empty allowance at any scope must leave the prompt uncommitted.
//!
//! The endpoint is the one `tests/workspace.rs` uses, with a usage report added
//! to the stream — loopback, no name resolved, no packet off the machine.

use std::{
    io::{Read, Write},
    net::{TcpListener, TcpStream},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    thread,
};

use basis::{
    AllowAll, BudgetPool, CollectingSink, ContextConfig, MemoryConfig, RunError, RunOutcome,
    RunSpec, Runtime, TurnOptions, Workspace, WorkspaceBuilder, hooks::HooksConfig,
    skills::SkillsConfig, templates::TemplatesConfig,
};
use mentra::ModelSelector;

/// What every scripted response reports spending. Input plus output is what the
/// budget counts, so one round of this costs a pool 120 tokens.
const INPUT_TOKENS: u64 = 100;
const OUTPUT_TOKENS: u64 = 20;
const ROUND_COST: u64 = INPUT_TOKENS + OUTPUT_TOKENS;

/// A builder that looks nowhere except where the test put something, and that
/// contacts nothing while opening. `tests/workspace.rs` explains the choices;
/// the endpoint's base URL rides on the private runtime's recipe, because
/// ADR-0018 made it a runtime fact.
fn offline(workspace: &Path, endpoint: &ScriptedEndpoint) -> WorkspaceBuilder {
    Workspace::builder(workspace)
        .with_runtime_builder(
            Runtime::builder()
                .with_base_url(&endpoint.base_url)
                .with_api_key("test-key")
                .with_ephemeral_history(),
        )
        .with_model(ModelSelector::Id("test-model".to_string()))
        .with_context(ContextConfig {
            file_name: "AGENTS.md".to_string(),
            global_dir: None,
            walk_parents: false,
        })
        .with_skills(SkillsConfig {
            workspace_subdir: Some(PathBuf::from(".basis/skills")),
            shared_workspace_dir: true,
            global_dir: None,
            shared_home_dir: false,
        })
        .with_templates(TemplatesConfig {
            workspace_subdir: PathBuf::from(".basis/templates"),
            global_dir: None,
        })
        .with_hooks(HooksConfig {
            workspace_file: PathBuf::from(".basis/hooks.json"),
            global_dir: None,
            supplied: Vec::new(),
        })
        // A malformed file in the developer's own ~/.config/basis/memory must
        // never be able to fail this suite (G1); this test is not about
        // memory at all.
        .with_memory(MemoryConfig::disabled())
}

async fn workspace_on(endpoint: &ScriptedEndpoint) -> Workspace {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::write(dir.path().join("AGENTS.md"), "house rules").expect("write");

    offline(dir.path(), endpoint).open().await.expect("opens")
}

#[tokio::test]
async fn a_fan_out_draws_on_one_figure_rather_than_one_each() {
    let endpoint = ScriptedEndpoint::start();
    let workspace = workspace_on(&endpoint).await;
    let pool = BudgetPool::new(500_000);

    let mut first = workspace
        .prepare(pool.spec("review the tests"))
        .expect("mints");
    let mut second = workspace
        .prepare(pool.spec("review the docs"))
        .expect("mints");

    let (left, right) = tokio::join!(
        first.execute_with_approver(CollectingSink::default(), AllowAll),
        second.execute_with_approver(CollectingSink::default(), AllowAll),
    );
    let left = left.expect("the first run completes");
    let right = right.expect("the second run completes");

    assert!(matches!(left.outcome, RunOutcome::Ok));
    assert!(matches!(right.outcome, RunOutcome::Ok));

    // The claim: both runs reported into the same figure, without either
    // knowing about the other and without anyone settling a report afterwards.
    assert_eq!(
        pool.spent(),
        left.usage.total_tokens() + right.usage.total_tokens(),
        "one allowance, spent by two runs"
    );
    assert_eq!(pool.spent(), 2 * ROUND_COST);
    assert_eq!(pool.remaining(), 500_000 - 2 * ROUND_COST);
}

#[tokio::test]
async fn a_pooled_run_and_its_own_report_agree_on_what_it_spent() {
    // The pool counts rounds through mentra's handle; `RunUsage` counts them
    // through basis's event stream. Two paths, and they have to arrive at the
    // same number or one of them is lying about the bill.
    let endpoint = ScriptedEndpoint::start();
    let workspace = workspace_on(&endpoint).await;
    let pool = BudgetPool::new(10_000);

    let mut run = workspace.prepare(pool.spec("go")).expect("mints");
    let report = run
        .execute_with_approver(CollectingSink::default(), AllowAll)
        .await
        .expect("completes");

    assert_eq!(report.usage.total_tokens(), ROUND_COST);
    assert_eq!(pool.spent(), report.usage.total_tokens());
}

#[tokio::test]
async fn a_pool_that_runs_dry_ends_the_remaining_runs_minting() {
    // A limit one round cannot stay under: the first run spends it all, and
    // every run behind it in the fan-out is refused — the decision a caller
    // fanning out over a shared allowance has to be able to act on.
    let endpoint = ScriptedEndpoint::start();
    let workspace = workspace_on(&endpoint).await;
    let pool = BudgetPool::new(ROUND_COST);

    let mut first = workspace
        .prepare(pool.spec("the one that runs"))
        .expect("mints");
    first
        .execute_with_approver(CollectingSink::default(), AllowAll)
        .await
        .expect("completes");

    assert!(pool.is_exhausted());
    assert_eq!(pool.remaining(), 0);

    let mut second = workspace
        .prepare(pool.spec("the one that does not"))
        .expect("minting is still free — spending is what is refused");
    let refused = second
        .execute_with_approver(CollectingSink::default(), AllowAll)
        .await
        .expect_err("a spent pool refuses the turn");

    assert!(
        matches!(
            refused,
            RunError::BudgetExhausted { limit, spent }
                if limit == ROUND_COST && spent == ROUND_COST
        ),
        "the refusal names the figures rather than reading as a provider failure: {refused}"
    );
    assert_eq!(
        endpoint.served(),
        1,
        "the refused run never reaches the provider"
    );
    assert!(
        second.history().is_empty(),
        "and leaves nothing in the conversation"
    );
}

#[tokio::test]
async fn a_zero_token_budget_refuses_before_committing_a_prompt() {
    let endpoint = ScriptedEndpoint::start();
    let workspace = workspace_on(&endpoint).await;
    for (spec, options) in [
        (
            RunSpec::new("go").with_token_budget(0),
            TurnOptions::default(),
        ),
        (
            RunSpec::new("go"),
            TurnOptions::default().with_token_budget(0),
        ),
        (BudgetPool::new(0).spec("go"), TurnOptions::default()),
    ] {
        let mut run = workspace.prepare(spec).unwrap();
        let failure = run
            .execute_with_approver_and_options(CollectingSink::default(), AllowAll, options)
            .await
            .unwrap_err();
        assert_eq!(failure.stopped_by(), Some(basis::Bound::TokenBudget));
        assert!(run.history().is_empty());
        assert_eq!(endpoint.served(), 0);
    }
}

#[tokio::test]
async fn a_second_prompt_on_one_conversation_draws_on_the_same_pool() {
    // A pool bounds the run, not its first turn: a conversation that keeps
    // going keeps spending, and stops when the job's allowance is gone.
    let endpoint = ScriptedEndpoint::start();
    let workspace = workspace_on(&endpoint).await;
    let pool = BudgetPool::new(ROUND_COST + 1);

    let mut run = workspace
        .prepare(RunSpec::new("first").with_budget(pool.clone()))
        .expect("mints");
    run.execute_with_approver(CollectingSink::default(), AllowAll)
        .await
        .expect("the first turn completes");

    assert_eq!(pool.remaining(), 1, "one token short of another round");

    let taken = run
        .send_with_options(
            "second",
            CollectingSink::default(),
            basis::AllowAll,
            TurnOptions::default(),
        )
        .await;
    assert!(
        taken.is_ok(),
        "a pool with something left still takes the turn"
    );
    assert!(pool.is_exhausted());

    // The documented overshoot, in the smallest case there is. One token of
    // headroom bought a whole round, because usage is only known once that
    // round has streamed — so the pool lands at nearly twice its limit with a
    // single run in flight, and a fan-out can do this once per concurrent run.
    // `limit` is what a job may start spending at, never a ceiling on the bill.
    assert_eq!(pool.spent(), 2 * ROUND_COST);
    assert_eq!(pool.limit(), ROUND_COST + 1);

    let third = run
        .send_with_options(
            "third",
            CollectingSink::default(),
            basis::AllowAll,
            TurnOptions::default(),
        )
        .await
        .expect_err("and refuses once it has nothing");
    assert!(matches!(third, RunError::BudgetExhausted { .. }));
}

#[tokio::test]
async fn spending_recorded_by_hand_draws_the_same_pool_down() {
    // The escape hatch: work that spent against the same allowance without
    // drawing on the pool — including a subagent's, if a host managed to
    // observe it — is charged here, and bounds the runs that follow.
    let endpoint = ScriptedEndpoint::start();
    let workspace = workspace_on(&endpoint).await;
    let pool = BudgetPool::new(1_000);

    pool.record(basis::RunUsage {
        input_tokens: 1_000,
        ..basis::RunUsage::default()
    });

    let mut run = workspace.prepare(pool.spec("go")).expect("mints");
    let refused = run
        .execute_with_approver(CollectingSink::default(), AllowAll)
        .await
        .expect_err("the pool was spent before any run touched it");

    assert!(matches!(refused, RunError::BudgetExhausted { .. }));
    assert_eq!(endpoint.served(), 0);
}

/// An OpenAI-compatible endpoint on loopback that completes any turn, reporting
/// usage as a real provider does.
///
/// The usage is the point: without it no round reports anything, and a pool
/// bounded against silence would never fill.
struct ScriptedEndpoint {
    base_url: String,
    served: Arc<AtomicUsize>,
}

impl ScriptedEndpoint {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind test endpoint");
        let address = listener.local_addr().expect("read endpoint address");
        let served = Arc::new(AtomicUsize::new(0));

        let counted = Arc::clone(&served);
        thread::spawn(move || {
            while let Ok((stream, _)) = listener.accept() {
                // One thread per connection, so two runs in flight are answered
                // in parallel rather than in turn.
                let counted = Arc::clone(&counted);
                thread::spawn(move || answer(stream, &counted));
            }
        });

        Self {
            base_url: format!("http://{address}/"),
            served,
        }
    }

    /// How many requests reached the provider. Zero is the assertion a refused
    /// turn is checked with.
    fn served(&self) -> usize {
        self.served.load(Ordering::SeqCst)
    }
}

/// Reads one request and writes one completed response.
/// A pinned model is looked up in the provider's listing before the first
/// turn (mentra `bfe952b`), which is one `GET …/models` per run that is
/// neither a turn nor scripted. Answered with a listing that names the test
/// model, so the lookup succeeds the way a real provider's would, and never
/// counted or recorded as a turn.
fn model_listing(request: &str) -> Option<String> {
    let line = request.lines().next()?;
    let target = line.split_whitespace().nth(1)?;
    (line.starts_with("GET ") && target.ends_with("/models")).then(|| {
        let body = r#"{"object":"list","data":[{"id":"test-model","object":"model"}]}"#;
        format!(
            "HTTP/1.1 200 OK\r\nconnection: close\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{body}",
            body.len()
        )
    })
}

fn answer(mut stream: TcpStream, turns: &AtomicUsize) {
    let request = read_http_request(&mut stream);
    if let Some(listing) = model_listing(&request) {
        let _ = stream.write_all(listing.as_bytes());
        return;
    }
    let index = turns.fetch_add(1, Ordering::SeqCst) + 1;

    let body = sse_body(index);
    let response = format!(
        "HTTP/1.1 200 OK\r\nconnection: close\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(response.as_bytes());
}

/// The smallest `chat/completions` stream that is a finished assistant turn,
/// with usage on a final choiceless chunk — which is where this wire puts it,
/// in answer to the `stream_options.include_usage` mentra sends, and where
/// mentra reads it from.
fn sse_body(index: usize) -> String {
    [
        format!(
            r#"{{"id":"chatcmpl_{index}","model":"test-model","choices":[{{"index":0,"delta":{{"role":"assistant","content":"reply-{index}"}}}}]}}"#
        ),
        format!(
            r#"{{"id":"chatcmpl_{index}","choices":[{{"index":0,"delta":{{}},"finish_reason":"stop"}}]}}"#
        ),
        format!(
            r#"{{"id":"chatcmpl_{index}","choices":[],"usage":{{"prompt_tokens":{INPUT_TOKENS},"completion_tokens":{OUTPUT_TOKENS},"total_tokens":{ROUND_COST}}}}}"#
        ),
        "[DONE]".to_string(),
    ]
    .iter()
    .map(|event| format!("data: {event}\n\n"))
    .collect()
}

/// Reads a request up to the end of its declared body.
///
/// Reading to end-of-stream would deadlock: the client keeps the connection
/// open waiting for the response it has not been sent yet.
fn read_http_request(stream: &mut TcpStream) -> String {
    let mut bytes = Vec::new();
    let mut buffer = [0_u8; 4096];
    let mut header_end = None;
    let mut content_length = 0_usize;

    while let Ok(read) = stream.read(&mut buffer) {
        if read == 0 {
            break;
        }
        bytes.extend_from_slice(&buffer[..read]);
        if header_end.is_none()
            && let Some(index) = bytes.windows(4).position(|window| window == b"\r\n\r\n")
        {
            let end = index + 4;
            header_end = Some(end);
            content_length = String::from_utf8_lossy(&bytes[..end])
                .lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse::<usize>().unwrap_or_default())
                })
                .unwrap_or_default();
        }
        if header_end.is_some_and(|end| bytes.len() >= end + content_length) {
            break;
        }
    }

    String::from_utf8_lossy(&bytes).into_owned()
}

#[tokio::test]
async fn run_and_turn_allowances_have_different_lifetimes() {
    let limit = ROUND_COST + 1;
    for run_limit in [false, true] {
        let endpoint = ScriptedEndpoint::start();
        let workspace = workspace_on(&endpoint).await;
        let spec = if run_limit {
            RunSpec::new("go").with_token_budget(limit)
        } else {
            RunSpec::new("go")
        };
        let mut run = workspace.prepare(spec).unwrap();
        for i in 0..3 {
            let result = run
                .send_with_options(
                    "same question",
                    basis::NullSink,
                    AllowAll,
                    TurnOptions::default().with_token_budget(if run_limit {
                        u64::MAX
                    } else {
                        limit
                    }),
                )
                .await;
            if run_limit && i == 2 {
                let error = result.expect_err("the run cannot start a third turn");
                assert_eq!(error.stopped_by(), Some(basis::Bound::TokenBudget));
                assert!(
                    matches!(error, RunError::BudgetExhausted { limit: cap, spent } if cap == limit && spent == 2 * ROUND_COST)
                );
            } else {
                assert!(result.unwrap().succeeded());
            }
        }
        assert_eq!(endpoint.served(), if run_limit { 2 } else { 3 });
        assert_eq!(run.history().len(), if run_limit { 4 } else { 6 });
    }
}

#[tokio::test]
async fn a_shared_pool_does_not_replace_the_run_limit() {
    let endpoint = ScriptedEndpoint::start();
    let workspace = workspace_on(&endpoint).await;
    let pool = BudgetPool::new(4 * ROUND_COST);
    let mut run = workspace
        .prepare(pool.spec("one").with_token_budget(ROUND_COST))
        .unwrap();
    let first = run
        .execute_with_approver(basis::NullSink, AllowAll)
        .await
        .unwrap();
    assert!(first.succeeded());
    assert!(matches!(
        run.send_with_options("two", basis::NullSink, AllowAll, TurnOptions::default())
            .await,
        Err(RunError::BudgetExhausted { .. })
    ));
    assert_eq!(pool.spent(), ROUND_COST);
    assert_eq!(endpoint.served(), 1);
}
