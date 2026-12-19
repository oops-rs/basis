//! Run an agent defined by application code, without credentials or discovery.
//! cargo run -p basis --no-default-features --example explicit_host

use std::{path::PathBuf, time::Duration};

use basis::{
    DenyAll, ModelInfo, NullSink, OutputSpec, PreparedRun, Provider, RunError, RunSpec, Runtime,
    ShellAccess, SystemPrompt, ToolRoster, TurnOptions, Workspace, async_trait,
    runtime::{
        ContentBlock, FileToolProfile, ProviderDescriptor, ProviderError, ProviderEventStream,
        Request, Response, Role, TokenUsage, provider_event_stream_from_response,
    },
    tools::{ParallelToolContext, RuntimeToolDescriptor, ToolDefinition, ToolExecutor, ToolResult},
};
use serde::Deserialize;
use serde_json::{Value, json};

async fn prepare(
    root: PathBuf,
    provider: impl Provider + 'static,
    model: ModelInfo,
) -> Result<PreparedRun, RunError> {
    let runtime = Runtime::builder()
        .with_provider_instance(provider)
        .with_ephemeral_history()
        .with_file_tools(FileToolProfile::None)
        .with_delegation_depth(0);
    let workspace = Workspace::builder(root)
        .with_runtime_builder(runtime)
        .with_resolved_model(model)
        .without_discovery()
        .with_shell(ShellAccess::Denied)
        .with_system_prompt(SystemPrompt::Replace("Look up the current project.".into()))
        .with_tool(ProjectName("Orchard"))
        .with_tool_roster(ToolRoster::only(["project_name"]))
        .open()
        .await?;

    // The returned run keeps the tool registered after this function returns.
    workspace.prepare(
        RunSpec::default()
            .with_deadline(Duration::from_secs(30))
            .with_token_budget(1_000)
            .with_tool_budget(2), // lookup and terminal answer
    )
}

#[derive(Deserialize)]
struct Answer {
    project: String,
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut run = prepare(std::env::current_dir()?, Offline, model()).await?;
    let spec = OutputSpec::new(
        "submit",
        "Return the project name",
        json!({"type":"object","properties":{"project":{"type":"string"}},"required":["project"]}),
    )
    .with_tools();
    let answer = run
        .output_with_options::<Answer, _, _>(
            "Which project is open?",
            spec,
            NullSink,
            DenyAll,
            TurnOptions::default().with_model_budget(2),
        )
        .await?;
    println!(
        "{} ({} calls, {} tokens)",
        answer.value.project,
        answer.report.tool_calls,
        run.spend().usage.total_tokens()
    );
    Ok(())
}

struct ProjectName(&'static str);

impl ToolDefinition for ProjectName {
    fn descriptor(&self) -> RuntimeToolDescriptor {
        RuntimeToolDescriptor::builder("project_name")
            .description("Read the current project name")
            .input_schema(json!({"type":"object","properties":{}}))
            .build()
    }
}

#[async_trait]
impl ToolExecutor for ProjectName {
    async fn execute(&self, _: ParallelToolContext, _: Value) -> ToolResult {
        Ok(self.0.to_owned())
    }
}

// Replace this scripted provider with the application's provider in a real host.
struct Offline;

fn model() -> ModelInfo {
    ModelInfo::new("demo", "offline")
}

#[async_trait]
impl Provider for Offline {
    fn descriptor(&self) -> ProviderDescriptor {
        ProviderDescriptor::new("offline")
    }

    async fn list_models(&self) -> Result<Vec<ModelInfo>, ProviderError> {
        Ok(vec![model()])
    }

    async fn stream(&self, request: Request<'_>) -> Result<ProviderEventStream, ProviderError> {
        let result =
            request
                .messages
                .iter()
                .flat_map(|m| &m.content)
                .find_map(|block| match block {
                    ContentBlock::ToolResult {
                        content,
                        is_error: false,
                        ..
                    } => Some(content.to_display_string()),
                    _ => None,
                });
        let (id, name, input) = match result {
            None => ("lookup", "project_name", json!({})),
            Some(project) => {
                let submit = request
                    .tools
                    .iter()
                    .find(|tool| tool.description.as_deref() == Some("Return the project name"))
                    .ok_or_else(|| ProviderError::InvalidRequest("missing output tool".into()))?;
                (
                    "answer",
                    submit.name.as_str(),
                    json!({ "project": project }),
                )
            }
        };
        Ok(provider_event_stream_from_response(Response {
            id: id.into(),
            model: request.model.into_owned(),
            role: Role::Assistant,
            content: vec![ContentBlock::ToolUse {
                id: id.into(),
                name: name.into(),
                input,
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
