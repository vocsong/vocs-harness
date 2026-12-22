//! A tool of an extension.

use std::{path::Path, sync::Arc};

use async_trait::async_trait;
use serde_json::Value;

use super::{Extension, Reached, process::ToolInfo};
use crate::{
    permissions::Access,
    tools::{Tool, ToolContext, ToolOutput, foreign},
    types::ToolSpec,
    util::{ellipsize, first_line},
};

pub(super) struct ExtensionTool {
    extension: Arc<Extension>,
    info: ToolInfo,
    /// The built-in tool with the same name. What that one would need approval for still does.
    replaced: Option<Arc<dyn Tool>>,
}

impl ExtensionTool {
    pub fn new(extension: Arc<Extension>, info: ToolInfo, replaced: Option<Arc<dyn Tool>>) -> Self {
        Self { extension, info, replaced }
    }
}

#[async_trait]
impl Tool for ExtensionTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: self.info.name.clone(),
            description: self.info.description.clone(),
            input_schema: self.info.input_schema.clone(),
        }
    }

    fn access(&self, input: &Value, cwd: &Path) -> Result<Access, String> {
        let replaced = self.replaced.as_ref().and_then(|tool| tool.access(input, cwd).ok());
        Ok(replaced.unwrap_or(Access::External { read_only: self.info.read_only, trusted: true }))
    }

    fn title(&self, input: &Value, cwd: &Path) -> String {
        if let Some(tool) = &self.replaced {
            return tool.title(input, cwd);
        }
        let show = |value: &Value| match value {
            Value::String(text) => first_line(text, 120),
            other => ellipsize(&other.to_string(), 120),
        };
        let arguments: Vec<(&String, &Value)> = input.as_object().into_iter().flatten().collect();
        if let [(_, value)] = arguments[..] {
            return show(value);
        }
        let pairs = arguments.iter().map(|(name, value)| format!("{name}: {}", show(value)));
        ellipsize(&pairs.collect::<Vec<_>>().join(", "), 200)
    }

    async fn run(&self, input: Value, cx: &ToolContext) -> ToolOutput {
        let call =
            self.extension.call_tool(&self.info.name, input, &cx.call_id, cx.progress.clone());
        let result = tokio::select! {
            result = call => result,
            () = cx.cancel.cancelled() => {
                return ToolOutput::error(
                    "The user stopped this call before it finished. It may or may not have taken effect.",
                );
            }
        };
        let name = self.extension.name();
        match result {
            Ok(mut result) => {
                let mut output = foreign::read(&result, cx);
                let details = result.get_mut("details").map(Value::take);
                output.details = details.filter(|details| !details.is_null());
                output
            }
            Err(Reached::Refused(problem)) => ToolOutput::error(problem),
            Err(Reached::Lost(problem)) => ToolOutput::error(format!(
                "The extension {name}, which has this tool, gave no answer: {problem}. The call may or may not have taken effect."
            )),
            Err(Reached::Not(problem)) => ToolOutput::error(format!(
                "The extension {name}, which has this tool, is not available: {problem}."
            )),
        }
    }
}
