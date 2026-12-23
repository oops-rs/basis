use std::time::Duration;

use mentra::tool::ToolResultContent;
use serde_json::{Value, json};
use tokio::sync::mpsc;

use super::{Batch, Result};

async fn evaluate(
    source: String,
    names: Vec<String>,
    dispatch: impl AsyncFnMut(String, Value) -> Result<ToolResultContent>,
) -> Result<Value> {
    evaluate_with_time(source, names, dispatch, super::SCRIPT_TIME).await
}

async fn evaluate_with_time(
    source: String,
    names: Vec<String>,
    mut dispatch: impl AsyncFnMut(String, Value) -> Result<ToolResultContent>,
    script_time: Duration,
) -> Result<Value> {
    let drive = |mut batches: mpsc::Receiver<Batch>| async move {
        while let Some(batch) = batches.recv().await {
            let mut answers = Vec::new();
            for (name, arguments) in batch.calls {
                answers.push(dispatch(name, arguments).await);
            }
            let _ = batch.reply.send(answers);
        }
    };
    super::evaluate(source, names, drive, script_time).await
}

#[tokio::test]
async fn chains_tools_with_computed_input_and_returns_only_the_selection() {
    let mut calls = Vec::new();
    let output = evaluate(
        r#"
        const records = JSON.parse(await tools["mcp__ci__list-runs"]({branch: "main"}));
        const summaries = [];
        for (const run of records.filter(r => r.failed)) {
            summaries.push(await tools.summary({id: run.id}));
        }
        return summaries;
        "#
        .into(),
        vec!["mcp__ci__list-runs".into(), "summary".into()],
        async |name, args| {
            calls.push((name.clone(), args.clone()));
            match name.as_str() {
                "mcp__ci__list-runs" => Ok(ToolResultContent::text(
                    r#"[{"id":"01","failed":false},{"id":"02","failed":true}]"#,
                )),
                "summary" => Ok(ToolResultContent::Structured(json!({"failed": args["id"]}))),
                _ => unreachable!(),
            }
        },
    )
    .await
    .unwrap();
    assert_eq!(
        calls,
        [
            ("mcp__ci__list-runs".into(), json!({"branch":"main"})),
            ("summary".into(), json!({"id":"02"}))
        ]
    );
    assert_eq!(output, json!([{"failed":"02"}]));
}

#[tokio::test]
async fn each_invocation_offers_only_bound_names_and_keeps_text_as_text() {
    let source = "return [typeof globalThis.marker, typeof tools.code, typeof tools.toString, \
        typeof tools.hidden, typeof process, typeof fetch, await tools.id({})]";
    let first = evaluate(
        "globalThis.marker = 1".into(),
        vec![],
        async |_, _| unreachable!(),
    )
    .await;
    assert_eq!(first.unwrap(), Value::Null);
    let second = evaluate(
        source.into(),
        vec!["code".into(), "id".into()],
        async |name, _| {
            assert_eq!(name, "id");
            Ok(ToolResultContent::text("4821"))
        },
    )
    .await
    .unwrap();
    assert_eq!(
        second,
        json!([
            "undefined",
            "undefined",
            "undefined",
            "undefined",
            "undefined",
            "undefined",
            "4821"
        ])
    );
}

#[tokio::test]
async fn a_tool_error_rejects_the_promise_and_skips_the_dependent_call() {
    let mut calls = Vec::new();
    let result = evaluate(
        "await tools.denied({}); return await tools.later({});".into(),
        vec!["denied".into(), "later".into()],
        async |name, _| {
            calls.push(name);
            Err("approval denied".into())
        },
    )
    .await;
    assert!(result.unwrap_err().contains("approval denied"));
    assert_eq!(calls, ["denied"]);
}

#[tokio::test]
async fn a_promise_uses_the_arguments_at_the_call_site() {
    let result = evaluate(
        "const arg = {n: 1}; const pending = tools.echo(arg); arg.n = 2; return await pending;"
            .into(),
        vec!["echo".into()],
        async |_, args| Ok(ToolResultContent::Structured(args)),
    )
    .await
    .unwrap();
    assert_eq!(result, json!({"n":1}));
}

#[tokio::test]
async fn returning_with_an_unfinished_call_cannot_report_success() {
    let result = evaluate(
        "tools.wait({}); return 'done'".into(),
        vec!["wait".into()],
        async |_, _| std::future::pending().await,
    )
    .await;
    assert!(result.unwrap_err().contains("await pending tool calls"));
}

const SLOW_TOOL: Duration = Duration::from_millis(300);

async fn evaluate_with_slow_tool(source: &str, script_time: Duration) -> Result<Value> {
    evaluate_with_time(
        source.into(),
        vec!["slow".into()],
        async |_, _| {
            tokio::time::sleep(SLOW_TOOL).await;
            Ok(ToolResultContent::text("done"))
        },
        script_time,
    )
    .await
}

#[tokio::test]
async fn script_time_stops_busy_and_idle_scripts() {
    for source in [
        "while (true) {}",
        "await new Promise(() => {})",
        "await tools.slow({}); while (true) {}",
        "await tools.slow({}); await new Promise(() => {})",
    ] {
        let error = evaluate_with_slow_tool(source, Duration::from_millis(40))
            .await
            .unwrap_err();
        assert!(error.contains("timed out"), "{source}: {error}");
    }
}

#[tokio::test]
async fn a_queued_job_that_throws_fails_the_script_with_what_it_threw() {
    let source = "queueMicrotask(() => { throw new Error('from a job') }); \
        await new Promise(() => {})";
    let error = evaluate_with_slow_tool(source, Duration::from_secs(30))
        .await
        .unwrap_err();
    assert!(error.contains("from a job"), "{error}");
}

#[tokio::test]
async fn a_script_stopped_inside_a_queued_job_reports_its_time_limit() {
    let source = "await null; while (true) {}";
    let error = evaluate_with_slow_tool(source, Duration::from_millis(50))
        .await
        .unwrap_err();
    assert!(error.contains("50ms"), "{error}");
}

#[tokio::test]
async fn time_inside_tool_calls_is_not_script_time() {
    // Three calls in sequence, queued ones included, outlast the script's
    // own allowance several times over.
    let script_time = SLOW_TOOL / 2;
    let output = evaluate_with_slow_tool(
        "return await Promise.all([tools.slow({}), tools.slow({}), tools.slow({})])",
        script_time,
    )
    .await
    .unwrap();
    assert_eq!(output, json!(["done", "done", "done"]));
}

#[tokio::test]
async fn a_script_must_return_bounded_json() {
    for source in ["return 1n", "return 'x'.repeat(1024 * 1024)"] {
        let result = evaluate(source.into(), vec![], async |_, _| unreachable!()).await;
        assert!(result.is_err(), "{source}");
    }
}

#[tokio::test]
async fn dropping_the_evaluation_drops_a_pending_tool_and_skips_its_continuation() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::sync::oneshot;

    let calls = Arc::new(AtomicUsize::new(0));
    let observed = calls.clone();
    let (started, waiting) = oneshot::channel();
    let (held_by_call, dropped) = oneshot::channel::<()>();
    let task = tokio::spawn(async move {
        let mut started = Some(started);
        let mut held_by_call = Some(held_by_call);
        evaluate(
            "await tools.wait({}); await tools.later({})".into(),
            vec!["wait".into(), "later".into()],
            async move |_, _| {
                observed.fetch_add(1, Ordering::SeqCst);
                let _held = held_by_call.take().unwrap();
                started.take().unwrap().send(()).unwrap();
                std::future::pending().await
            },
        )
        .await
    });
    waiting.await.unwrap();
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    // A pending call owns this sender; cancellation must drop it.
    assert!(dropped.await.is_err());
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

async fn echo_batches(sizes: &mut Vec<usize>, mut batches: mpsc::Receiver<Batch>) {
    while let Some(batch) = batches.recv().await {
        sizes.push(batch.calls.len());
        let mut answers = Vec::new();
        for (_, arguments) in batch.calls {
            tokio::task::yield_now().await;
            answers.push(Ok(ToolResultContent::Structured(arguments)));
        }
        let _ = batch.reply.send(answers);
    }
}

#[tokio::test]
async fn calls_started_together_reach_the_owner_as_one_batch() {
    let mut sizes = Vec::new();
    let output = super::evaluate(
        r#"
        const first = await tools.echo({n: 0});
        const ids = [1, 2, 3];
        const second = await Promise.all(ids.map(async n => {
            const once = await tools.echo({n});
            return tools.echo({n: once.n * 10});
        }));
        return [first.n, ...second.map(value => value.n)];
        "#
        .into(),
        vec!["echo".into()],
        |batches| echo_batches(&mut sizes, batches),
        super::SCRIPT_TIME,
    )
    .await
    .unwrap();
    assert_eq!(output, json!([0, 10, 20, 30]));
    assert_eq!(sizes, [1, 3, 3]);
}

#[tokio::test]
async fn each_full_width_round_can_start_the_next_together() {
    let mut sizes = Vec::new();
    let source = r#"
        const ids = Array.from({length: WIDTH}, (_, i) => i);
        return Promise.all(ids.map(async id => {
            for (let round = 0; round < 32; round++) {
                const reply = await tools.echo({id, round});
                if (reply.id !== id || reply.round !== round) throw Error("misrouted reply");
            }
            return id;
        }));
    "#
    .replace("WIDTH", &super::MAX_PENDING_CALLS.to_string());
    let result = super::evaluate(
        source,
        vec!["echo".into()],
        |batches| echo_batches(&mut sizes, batches),
        super::SCRIPT_TIME,
    )
    .await
    .unwrap();
    assert_eq!(
        result,
        json!((0..super::MAX_PENDING_CALLS).collect::<Vec<_>>())
    );
    assert_eq!(sizes, [super::MAX_PENDING_CALLS; 32]);
}

#[tokio::test]
async fn a_rejected_call_preserves_its_neighbors_in_the_same_batch() {
    let result = evaluate(
        r#"
        return Promise.all([1,2,3].map(async n => {
            try { return await tools.lookup({n}); }
            catch (e) { return e.message; }
        }));
        "#
        .into(),
        vec!["lookup".into()],
        async |_, input| {
            if input["n"] == 2 {
                Err("denied".into())
            } else {
                Ok(ToolResultContent::Structured(input["n"].clone()))
            }
        },
    )
    .await
    .unwrap();
    assert_eq!(result, json!([1, "lookup: denied", 3]));
}

#[tokio::test]
async fn an_incomplete_batch_cannot_resolve_the_wrong_promise() {
    let result = super::evaluate(
        "return Promise.all([tools.a({}), tools.a({})])".into(),
        vec!["a".into()],
        |mut batches| async move {
            let batch = batches.recv().await.unwrap();
            let _ = batch
                .reply
                .send(vec![Ok(ToolResultContent::text("only one"))]);
        },
        super::SCRIPT_TIME,
    )
    .await;
    assert!(result.unwrap_err().contains("wrong number of results"));
}
