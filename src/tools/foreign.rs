//! Results of tools that live in other programs: MCP servers and extensions.

use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde_json::Value;

use super::{
    ToolContext, ToolOutput,
    files::decode_image,
    output::{clean, shorten},
};
use crate::{types::ResultContent, util::random_id};

/// Turns such a result into one for the model. The content is a list of parts, or just text.
pub fn read(result: &Value, cx: &ToolContext) -> ToolOutput {
    let mut texts: Vec<String> = Vec::new();
    let mut images = Vec::new();
    let is_error = result["isError"] == true;
    texts.extend(result["content"].as_str().map(clean));
    for part in result["content"].as_array().into_iter().flatten() {
        let text = |key: &str| part[key].as_str().unwrap_or_default();
        match text("type") {
            "text" => texts.push(clean(text("text"))),
            "image" => match decode_image(text("data")) {
                Ok(_) if !cx.images => {
                    texts.push("[an image, which this model cannot see]".into());
                }
                // The Claude API takes nothing but text from a call that failed.
                Ok(source) if !is_error => images.push(ResultContent::Image { source }),
                _ => texts.push(save(text("data"), text("mimeType"), cx)),
            },
            "audio" => texts.push(save(text("data"), text("mimeType"), cx)),
            "resource" => {
                let resource = &part["resource"];
                let uri = resource["uri"].as_str().unwrap_or_default();
                match (resource["text"].as_str(), resource["blob"].as_str()) {
                    (Some(text), _) => texts.push(format!("{uri}:\n{}", clean(text))),
                    (None, Some(blob)) => {
                        let kind = resource["mimeType"].as_str().unwrap_or_default();
                        texts.push(format!("{uri}: {}", save(blob, kind, cx)));
                    }
                    (None, None) => texts.push(uri.to_owned()),
                }
            }
            "resource_link" => {
                let about = [text("name"), text("description")].join(" ");
                texts.push(format!("{} ({})", text("uri"), about.trim()));
            }
            other => texts.push(format!("[content of an unknown type: {other}]")),
        }
    }
    let structured = result.get("structuredContent").filter(|value| !value.is_null());
    if texts.iter().all(|text| text.trim().is_empty())
        && let Some(structured) = structured
    {
        texts = vec![serde_json::to_string_pretty(structured).unwrap_or_default()];
    }
    let text = shorten(texts.join("\n\n").trim(), &cx.logs, "result");
    let mut content = Vec::new();
    if !text.is_empty() || images.is_empty() {
        content.push(ResultContent::text(if text.is_empty() { "Done.".into() } else { text }));
    }
    content.extend(images);
    ToolOutput { content, is_error, ..ToolOutput::default() }
}

/// Saves something that the model cannot read directly.
fn save(data: &str, kind: &str, cx: &ToolContext) -> String {
    let Ok(bytes) = STANDARD.decode(data) else {
        return format!("[{kind} that could not be decoded]");
    };
    let extension: String =
        kind.rsplit('/').next().unwrap_or("").chars().filter(char::is_ascii_alphanumeric).collect();
    let extension = if extension.is_empty() { "bin".to_owned() } else { extension };
    let path = cx.logs.join(format!("result-{}.{extension}", random_id(8)));
    match std::fs::create_dir_all(&cx.logs).and_then(|()| std::fs::write(&path, bytes)) {
        Ok(()) => format!("[{kind}, saved as {}]", path.display()),
        Err(error) => format!("[{kind} that could not be saved: {error}]"),
    }
}
