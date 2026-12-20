//! Die after the runtime writes a charge but before the driver can save it.
use std::process::{self, Command};

use mentra::{
    BuiltinProvider, ContentBlock, ModelInfo, Provider, ProviderDescriptor, ProviderError,
    ProviderEventStream, Request, Role, TokenUsage, agent::AgentEvent, provider::Response,
    provider_event_stream_from_response, runtime::FileRuntimeStore,
};

use super::*;

const WORKER: &str = "BASIS_TEST_ACCOUNTING_DIR";

struct Model;

#[basis::async_trait]
impl Provider for Model {
    fn descriptor(&self) -> ProviderDescriptor {
        ProviderDescriptor::new(BuiltinProvider::OpenAI)
    }

    async fn list_models(&self) -> Result<Vec<ModelInfo>, ProviderError> {
        Ok(vec![ModelInfo::new("test", BuiltinProvider::OpenAI)])
    }

    async fn stream(&self, _: Request<'_>) -> Result<ProviderEventStream, ProviderError> {
        Ok(provider_event_stream_from_response(Response {
            id: "response".into(),
            model: "test".into(),
            role: Role::Assistant,
            content: vec![ContentBlock::ToolUse {
                id: "1".into(),
                name: "check_background".into(),
                input: json!({}),
            }],
            stop_reason: Some("tool_use".into()),
            usage: Some(TokenUsage {
                input_tokens: Some(7),
                output_tokens: Some(3),
                ..Default::default()
            }),
        }))
    }
}

async fn worker(data: DataDir, task: &str, at_tool: bool) {
    let paths = record(&data, task, None, true, None);
    let (key, _) = valid_task_handle(task).unwrap();
    let runtime = mentra::Runtime::builder()
        .with_store(FileRuntimeStore::new(data.store_dir(key)))
        .with_provider_instance(Model)
        .build()
        .unwrap();
    let session = runtime
        .create_session("meter", ModelInfo::new("test", BuiltinProvider::OpenAI))
        .unwrap();
    let mut run = basis::run::prepare_with_session(
        session,
        data.root(),
        "same",
        &basis::ContextConfig::none(),
        "openai",
        "test",
    )
    .unwrap();
    let mut meta = load_meta(&paths).unwrap();
    meta.agent_id = run.agent_id().into();
    meta.usage.input_tokens = 11;
    meta.tool_calls = 5;
    resume::begin(&paths, &mut meta, &run, &TaskInput::Prompt, false).unwrap();
    let _tap = run.register_agent_event_tap(move |event| match event {
        AgentEvent::AssistantMessageCommitted { .. } if !at_tool => process::exit(73),
        AgentEvent::UsageReport { .. } if !at_tool => panic!("usage arrived before commit"),
        AgentEvent::ToolExecutionStarted { .. } if at_tool => process::exit(73),
        _ => {}
    });
    let result = run.execute_with_approver(basis::NullSink, AllowAll).await;
    panic!("missed the crash point: {result:?}");
}

#[tokio::test]
async fn a_cancel_after_process_death_includes_committed_charges() {
    let task = handle(1);
    if let Some(dir) = std::env::var_os(WORKER) {
        worker(
            DataDir::from_path(dir).unwrap(),
            &task,
            std::env::var_os("BASIS_TEST_AT_TOOL").is_some(),
        )
        .await;
        unreachable!();
    }

    for at_tool in [false, true] {
        let (dir, data) = data();
        let mut child = Command::new(std::env::current_exe().unwrap());
        child.arg("--exact").arg("attach::tests::accounting::a_cancel_after_process_death_includes_committed_charges")
            .env(WORKER, dir.path()).env_remove("BASIS_TEST_AT_TOOL");
        if at_tool {
            child.env("BASIS_TEST_AT_TOOL", "1");
        }
        assert_eq!(child.status().unwrap().code(), Some(73));
        let paths = data.agent_dir(&task).unwrap();
        let before = load_meta(&paths).unwrap();
        assert_eq!(before.usage.total_tokens(), 11);
        assert_eq!(before.tool_calls, 5);
        request_cancel(&paths, None).unwrap();
        for _ in 0..2 {
            let terminal = drive_attached(&data, &task).await;
            assert_eq!(terminal["state"], "cancelled");
            let saved = load_meta(&paths).unwrap();
            assert_eq!(saved.usage.total_tokens(), 21);
            assert_eq!(saved.usage.model_responses, 1);
            assert_eq!(saved.tool_calls, 5 + usize::from(at_tool));
        }
    }
}
