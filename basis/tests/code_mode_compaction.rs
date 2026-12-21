//! Auto-compaction over a code-mode transcript, end to end on the wire.
//!
//! A `code` call's children are recorded in the transcript but are not part
//! of what the provider sees: the provider sees one assistant `code` call and
//! one tool result for it. If compaction splits the transcript between that
//! call and its result, the next request carries a `tool` message whose
//! `tool_call_id` names no assistant `tool_calls` entry, and a real
//! chat/completions endpoint refuses it with a 400 (mobile-e2e#29,
//! mentra#7).
//!
//! This endpoint refuses such a request the same way, and records every
//! violation it saw, so a broken pairing fails the run *and* names itself.
//! Compaction is eager — one token — so a pass runs before every model
//! request, including the one that follows a `code` result.

#[path = "support/lookup.rs"]
mod lookup;

use std::{
    io::{Read, Write},
    net::{TcpListener, TcpStream},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    thread,
};

use basis::{
    AllowAll, CollectingSink, Compaction, ContextConfig, Event, MemoryConfig, RunProfile, RunSpec,
    Runtime, TurnOptions, Workspace, WorkspaceBuilder, hooks::HooksConfig, skills::SkillsConfig,
    templates::TemplatesConfig, tools::declared::ToolsConfig,
};
use mentra::{BuiltinProvider, ModelSelector};
use serde_json::{Value, json};

#[tokio::test]
async fn auto_compaction_after_code_children_keeps_every_tool_result_paired() {
    let endpoint = PairingEndpoint::start();
    let dir = tempfile::tempdir().expect("tempdir");
    let store_dir = tempfile::tempdir().expect("tempdir");
    std::fs::write(dir.path().join("a.txt"), "alpha").expect("seed a.txt");
    std::fs::write(dir.path().join("b.txt"), "beta").expect("seed b.txt");

    let workspace = offline(dir.path())
        .with_compaction(eager_compaction())
        .with_runtime(endpoint.runtime(store_dir.path()))
        .open()
        .await
        .expect("opens");

    let spec = || RunSpec::new("go").with_profile(RunProfile::new().with_code_mode());
    let mut run = workspace.prepare(spec()).expect("mints");

    let first = run
        .execute_with_approver(CollectingSink::default(), AllowAll)
        .await
        .expect("the first turn runs");
    assert!(first.failure.is_none(), "first turn failed: {first:?}");

    let second = run
        .send_with_options(
            "again",
            CollectingSink::default(),
            AllowAll,
            TurnOptions::default(),
        )
        .await
        .expect("the second turn runs");
    assert!(second.failure.is_none(), "second turn failed: {second:?}");

    let violations = endpoint.violations();
    assert!(
        violations.is_empty(),
        "every provider request must pair each tool result with its call: {violations:#?}"
    );

    // The scenario has to have actually happened, or the pairing check above
    // proves nothing: children ran inside `code`, and automatic compaction
    // replaced history after them.
    let mut events = first.sink.into_events();
    events.extend(second.sink.into_events());
    let compacted_after_children = events
        .iter()
        .filter(|event| matches!(event, Event::CompactionCompleted { replaced_items, .. } if *replaced_items > 0))
        .count();
    assert!(
        compacted_after_children > 0,
        "automatic compaction never replaced anything: {events:#?}"
    );
    assert!(
        endpoint.summarizing_requests() > 0,
        "the summarizer was never asked"
    );
    assert_eq!(
        endpoint.code_results_seen(),
        2,
        "both `code` calls must have come back with their results"
    );
}

/// One token: a pass before every model request.
fn eager_compaction() -> Compaction {
    Compaction::default()
        .with_auto_threshold_tokens(Some(1))
        .with_auto_threshold_percent(None)
}

/// The script both `code` calls run: one child alone, then two together.
const SCRIPT: &str = r#"
const a = await tools.lookup({ path: "a.txt" });
const [b, again] = await Promise.all([
  tools.lookup({ path: "b.txt" }),
  tools.lookup({ path: "a.txt" }),
]);
return { a, b, again };
"#;

const COMPACTION_SYSTEM_PROMPT: &str = "You are a coding-session compaction engine";

struct PairingEndpoint {
    base_url: String,
    state: Arc<EndpointState>,
}

#[derive(Default)]
struct EndpointState {
    violations: Mutex<Vec<String>>,
    summaries: AtomicUsize,
    code_calls: AtomicUsize,
    code_results: AtomicUsize,
}

impl PairingEndpoint {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind test endpoint");
        let address = listener.local_addr().expect("read endpoint address");
        let state = Arc::new(EndpointState::default());
        let shared = Arc::clone(&state);
        thread::spawn(move || {
            while let Ok((stream, _)) = listener.accept() {
                let shared = Arc::clone(&shared);
                thread::spawn(move || answer(stream, &shared));
            }
        });
        Self {
            base_url: format!("http://{address}/"),
            state,
        }
    }

    fn runtime(&self, store_dir: &Path) -> Arc<Runtime> {
        Arc::new(
            Runtime::builder()
                .with_tool(lookup::tool())
                .with_provider(BuiltinProvider::OpenAI)
                .with_api_key("test-key")
                .with_base_url(&self.base_url)
                .with_model(ModelSelector::Id("test-model".to_string()))
                .with_store_dir(store_dir)
                .build()
                .expect("the runtime builds without contacting anything"),
        )
    }

    fn violations(&self) -> Vec<String> {
        self.state
            .violations
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    fn summarizing_requests(&self) -> usize {
        self.state.summaries.load(Ordering::SeqCst)
    }

    fn code_results_seen(&self) -> usize {
        self.state.code_results.load(Ordering::SeqCst)
    }
}

fn answer(mut stream: TcpStream, state: &EndpointState) {
    let request = read_http_request(&mut stream);
    let Some(body) = request
        .split_once("\r\n\r\n")
        .and_then(|(_, body)| serde_json::from_str::<Value>(body).ok())
    else {
        // The model listing a runtime may open with: nothing to check.
        let _ = stream.write_all(
            b"HTTP/1.1 200 OK\r\nconnection: close\r\ncontent-type: application/json\r\ncontent-length: 11\r\n\r\n{\"data\":[]}",
        );
        return;
    };
    let messages = body["messages"].as_array().cloned().unwrap_or_default();

    if let Err(violation) = check_pairing(&messages) {
        state
            .violations
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(format!(
                "{violation}\nmessages: {:#}",
                Value::Array(messages.clone())
            ));
        let body =
            json!({"error": {"message": violation, "type": "invalid_request_error"}}).to_string();
        let _ = stream.write_all(
            format!(
                "HTTP/1.1 400 Bad Request\r\nconnection: close\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{body}",
                body.len()
            )
            .as_bytes(),
        );
        return;
    }

    let summarizing = request.contains(COMPACTION_SYSTEM_PROMPT);
    let last_role = messages
        .last()
        .and_then(|message| message["role"].as_str())
        .unwrap_or_default();
    let sse = if summarizing {
        state.summaries.fetch_add(1, Ordering::SeqCst);
        text_stream("summary: the user asked twice and code read two files")
    } else if last_role == "tool" {
        let reply = messages.last().unwrap()["content"].to_string();
        if !reply.contains("alpha") || !reply.contains("beta") {
            state
                .violations
                .lock()
                .unwrap()
                .push(format!("missing child output: {reply}"));
        }
        state.code_results.fetch_add(1, Ordering::SeqCst);
        text_stream("done")
    } else {
        let n = state.code_calls.fetch_add(1, Ordering::SeqCst) + 1;
        code_call_stream(&format!("call_code_{n}"))
    };
    let _ = stream.write_all(
        format!(
            "HTTP/1.1 200 OK\r\nconnection: close\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\n\r\n{sse}",
            sse.len()
        )
        .as_bytes(),
    );
}

/// What a strict chat/completions endpoint enforces: every `tool` message
/// answers a `tool_calls` id of the assistant message it follows, and every
/// such id is answered before the next non-tool message.
fn check_pairing(messages: &[Value]) -> Result<(), String> {
    let mut open: Vec<String> = Vec::new();
    for (index, message) in messages.iter().enumerate() {
        match message["role"].as_str() {
            Some("tool") => {
                let id = message["tool_call_id"].as_str().unwrap_or_default();
                let Some(position) = open.iter().position(|call| call == id) else {
                    return Err(format!(
                        "message {index}: tool result {id:?} has no preceding assistant tool_calls entry"
                    ));
                };
                open.remove(position);
            }
            role => {
                if !open.is_empty() {
                    return Err(format!(
                        "message {index} ({role:?}): tool_calls {open:?} were never answered"
                    ));
                }
                if role == Some("assistant")
                    && let Some(calls) = message["tool_calls"].as_array()
                {
                    open = calls
                        .iter()
                        .filter_map(|call| call["id"].as_str().map(str::to_owned))
                        .collect();
                }
            }
        }
    }
    if open.is_empty() {
        Ok(())
    } else {
        Err(format!("tool_calls {open:?} were never answered"))
    }
}

fn text_stream(text: &str) -> String {
    sse(&[
        json!({"id": "chatcmpl_1", "model": "test-model", "choices": [{"index": 0, "delta": {"role": "assistant", "content": text}}]}),
        json!({"id": "chatcmpl_1", "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]}),
    ])
}

fn code_call_stream(id: &str) -> String {
    let arguments = json!({ "source": SCRIPT }).to_string();
    sse(&[
        json!({"id": "chatcmpl_1", "model": "test-model", "choices": [{"index": 0, "delta": {
            "role": "assistant",
            "tool_calls": [{"index": 0, "id": id, "type": "function",
                "function": {"name": "code", "arguments": arguments}}]
        }}]}),
        json!({"id": "chatcmpl_1", "choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}]}),
    ])
}

fn sse(events: &[Value]) -> String {
    let mut body: String = events
        .iter()
        .map(|event| format!("data: {event}\n\n"))
        .collect();
    body.push_str("data: [DONE]\n\n");
    body
}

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

/// A builder that discovers nothing it was not shown.
fn offline(workspace: &Path) -> WorkspaceBuilder {
    Workspace::builder(workspace)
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
        .with_tools(ToolsConfig {
            workspace_file: PathBuf::from(".basis/tools.json"),
            global_dir: None,
            supplied: Vec::new(),
        })
        .with_memory(MemoryConfig::disabled())
}
