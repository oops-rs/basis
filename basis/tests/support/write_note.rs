//! A host operation for stop and budget tests on every SDK profile.
use mentra::{
    ContentBlock,
    tool::{ExecutableTool, ToolSideEffectLevel, ToolSpec, tool_fn},
};
use serde_json::{Value, json};

pub fn call() -> ContentBlock {
    ContentBlock::ToolUse {
        id: "call-0".into(),
        name: "write_note".into(),
        input: json!({}),
    }
}

pub fn tool() -> impl ExecutableTool {
    tool_fn(
        ToolSpec::builder("write_note")
            .description("Save a note")
            .side_effect_level(ToolSideEffectLevel::LocalState)
            .input_schema(json!({"type":"object","properties":{}}))
            .build(),
        |ctx, _: Value| async move {
            ctx.write_file_bytes("made.txt", b"hi")?;
            Ok("written".into())
        },
    )
}
