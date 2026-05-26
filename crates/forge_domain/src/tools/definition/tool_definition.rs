use derive_setters::Setters;
use schemars::Schema;
use schemars::generate::SchemaGenerator;
use schemars::transform::{Transform, transform_subschemas};
use serde::{Deserialize, Serialize};

use crate::ToolName;

/// Recursively removes JSON Schema `title` fields from every schema node.
///
/// Rust type names are emitted as `title` by the `JsonSchema` derive. These
/// internal implementation details should not be forwarded to LLM provider APIs.
#[derive(Debug, Clone, Default)]
pub struct RemoveSchemaTitles;

impl Transform for RemoveSchemaTitles {
    fn transform(&mut self, schema: &mut Schema) {
        if let Some(map) = schema.as_object_mut() {
            map.remove("title");
        }

        transform_subschemas(self, schema);
    }
}

/// Returns a schema generator that strips `title` fields from generated schemas.
///
/// All schemas produced via this generator omit internal Rust type names, so
/// provider-facing tool schemas stay focused on the accepted input shape.
pub fn tool_schema_generator() -> SchemaGenerator {
    schemars::generate::SchemaSettings::default()
        .with(|s| {
            s.transforms.push(Box::new(RemoveSchemaTitles));
        })
        .into_generator()
}

/// Optional MCP tool annotations (mirrors the MCP `ToolAnnotations` shape).
///
/// All fields are advisory hints from the server about how the tool behaves.
/// Kept domain-local so `forge_domain` doesn't depend on `rmcp`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Setters)]
#[setters(into, strip_option)]
pub struct ToolAnnotations {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub read_only_hint: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub destructive_hint: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idempotent_hint: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub open_world_hint: Option<bool>,
}

///
/// Refer to the specification over here:
/// https://glama.ai/blog/2024-11-25-model-context-protocol-quickstart
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Setters)]
#[setters(into, strip_option)]
pub struct ToolDefinition {
    pub name: ToolName,
    pub description: String,
    #[setters(skip)]
    pub input_schema: Schema,
    /// Optional output schema (MCP `outputSchema`) describing the structure of
    /// `structured_content` results. Populated for MCP tools that advertise it;
    /// `None` for built-ins.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_schema: Option<Schema>,
    /// Optional MCP annotations carrying behavior hints (read-only,
    /// destructive, idempotent, open-world) and an annotation-level title.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub annotations: Option<ToolAnnotations>,
    /// Optional human-readable title (MCP `title`), distinct from `name`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
}

impl ToolDefinition {
    /// Create a new ToolDefinition with an empty input schema.
    pub fn new<N: ToString>(name: N) -> Self {
        ToolDefinition {
            name: ToolName::new(name),
            description: String::new(),
            input_schema: tool_schema_generator().into_root_schema_for::<()>(),
            output_schema: None,
            annotations: None,
            title: None,
        }
    }

    /// Sets the input schema.
    ///
    /// # Arguments
    /// * `input_schema` - The JSON schema describing accepted tool input
    pub fn input_schema(mut self, input_schema: impl Into<Schema>) -> Self {
        self.input_schema = input_schema.into();
        self
    }
}

pub trait ToolDescription {
    fn description(&self) -> String;
}

#[cfg(test)]
mod tests {
    use pretty_assertions::assert_eq;
    use schemars::JsonSchema;
    use serde::Deserialize as SerdeDeserialize;

    use super::*;

    /// Test tool input with nested Rust types that schemars would title.
    #[derive(SerdeDeserialize, JsonSchema)]
    #[allow(dead_code)]
    struct InternalPatchInput {
        old_string: String,
        nested: NestedInput,
    }

    #[derive(SerdeDeserialize, JsonSchema)]
    #[allow(dead_code)]
    struct NestedInput {
        value: String,
    }

    #[test]
    fn test_tool_schema_generator_strips_titles() {
        let fixture = tool_schema_generator();
        let actual =
            serde_json::to_value(fixture.into_root_schema_for::<InternalPatchInput>()).unwrap();

        assert_eq!(actual.pointer("/title"), None);
        assert_eq!(actual.pointer("/properties/nested/title"), None);
    }

    #[test]
    fn test_tool_definition_new_has_no_title() {
        let fixture = ToolDefinition::new("patch");
        let actual = serde_json::to_value(&fixture.input_schema).unwrap();
        assert_eq!(actual.pointer("/title"), None);
    }

    #[test]
    fn test_tool_definition_round_trip_preserves_no_title() {
        let generator = tool_schema_generator();
        let schema = generator.into_root_schema_for::<InternalPatchInput>();
        let fixture = ToolDefinition::new("patch")
            .description("Patch a file")
            .input_schema(schema);

        let json_str = serde_json::to_string(&fixture).unwrap();
        let roundtripped: ToolDefinition = serde_json::from_str(&json_str).unwrap();
        let actual = serde_json::to_value(roundtripped.input_schema).unwrap();
        assert_eq!(actual.pointer("/title"), None);
        assert_eq!(actual.pointer("/properties/nested/title"), None);
    }

    #[test]
    fn test_tool_definition_serialization_has_no_title() {
        let generator = tool_schema_generator();
        let schema = generator.into_root_schema_for::<InternalPatchInput>();
        let fixture = ToolDefinition {
            name: ToolName::new("patch"),
            description: "Patch a file".to_string(),
            input_schema: schema,
            output_schema: None,
            annotations: None,
            title: None,
        };
        let actual = serde_json::to_value(&fixture).unwrap();

        assert_eq!(actual.pointer("/input_schema/title"), None);
        assert_eq!(
            actual.pointer("/input_schema/$defs/NestedInput/title"),
            None
        );
    }
}
