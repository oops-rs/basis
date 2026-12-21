//! A host read operation that works without the bundled editors.
use mentra::tool::{ExecutableTool, ToolDurability, ToolExecutionCategory, ToolSpec, tool_fn};
use serde_json::json;

#[derive(serde::Deserialize)]
struct Input {
    path: String,
}

pub fn tool() -> impl ExecutableTool {
    let descriptor = ToolSpec::builder("lookup")
        .description("Read a text file in the workspace")
        .durability(ToolDurability::ReplaySafe)
        .execution_category(ToolExecutionCategory::ReadOnlyParallel)
        .input_schema(json!({
            "type":"object", "properties":{"path":{"type":"string"}}, "required":["path"]
        }))
        .build();
    tool_fn(descriptor, |ctx, input: Input| async move {
        let (_, bytes) = ctx.read_file_bytes(&input.path)?;
        String::from_utf8(bytes).map_err(|e| e.to_string())
    })
}
