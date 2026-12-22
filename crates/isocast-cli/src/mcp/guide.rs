//! The scene design guide (docs/scene-design.md, its only source) and where
//! agents meet it: `search`, an MCP resource, `apply`'s reply, and the skill
//! `isocast mcp install` writes.

use rmcp::ErrorData as McpError;
use rmcp::model::{
    ListResourcesResult, ReadResourceRequestParams, ReadResourceResponse, ReadResourceResult,
    Resource, ResourceContents,
};
use serde_json::Value;

pub const SCENE_DESIGN: &str = include_str!("../../../../docs/scene-design.md");
const URI: &str = "isocast://guide/scene-design";
const TITLE: &str = "Scene design guide";
const ABOUT: &str = "How to build or change scenes so they look designed, not generated: sizes, \
                     margins, colour, type, motion, vertical video, and what to leave out.";

/// Whether `query` asks how scenes should look, so that `search` answers
/// with the guide.
pub fn answers(query: &str) -> bool {
    words(query).any(|word| matches!(word.as_str(), "design" | "guide" | "guidelines" | "taste"))
}

/// Whether `query` is about something people will look at.
pub fn concerns(query: &str) -> bool {
    const LOOKS: &[&str] = &[
        "background",
        "badge",
        "banner",
        "border",
        "color",
        "colour",
        "font",
        "glow",
        "gradient",
        "layout",
        "lower",
        "overlay",
        "radius",
        "shadow",
        "starting",
        "style",
        "text",
        "vertical",
    ];
    words(query).any(|word| LOOKS.contains(&word.as_str()))
}

fn words(query: &str) -> impl Iterator<Item = String> {
    query
        .split(|c: char| !c.is_ascii_alphanumeric())
        .map(str::to_ascii_lowercase)
}

pub const SEE_GUIDE: &str = "search {\"query\":\"scene design\"}";

/// Tell whoever changed scenes with `apply` or `apply_checked` (in `reply`)
/// to look at them, and where the guide is.
pub fn point(reply: &mut Value) {
    let scenes = reply
        .get("changes")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|change| change.get("path")?.as_str())
        .any(|path| path.starts_with("scenes"));
    if scenes
        && reply.get("applied") != Some(&Value::Bool(false))
        && let Some(reply) = reply.as_object_mut()
    {
        reply.insert(
            "next".into(),
            format!(
                "Look at the scene before you say it's done (`snapshot` shows it larger). What \
                 makes one look good: `{SEE_GUIDE}`."
            )
            .into(),
        );
    }
}

pub fn list_resources() -> ListResourcesResult {
    ListResourcesResult::with_all_items(vec![
        Resource::new(URI, "scene-design")
            .with_title(TITLE)
            .with_description(ABOUT)
            .with_mime_type("text/markdown"),
    ])
}

pub fn read_resource(
    request: &ReadResourceRequestParams,
) -> Result<ReadResourceResponse, McpError> {
    if request.uri != URI {
        return Err(McpError::resource_not_found(
            format!("no resource {:?}; there is: {URI}", request.uri),
            None,
        ));
    }
    let text = ResourceContents::text(SCENE_DESIGN, URI).with_mime_type("text/markdown");
    Ok(ReadResourceResult::new(vec![text]).into())
}
