//! Canonical memory-tool schemas for token accounting.
//!
//! Mirrors the MCP surface in `crates/hivemind/src/mcp.rs` without depending on
//! the `hivemind` binary crate (rmcp). Token counts use the same chars÷4
//! estimator as `hivemind_engine::recall::estimate_tokens`.

use std::sync::LazyLock;

use serde_json::{Value, json};

use crate::baselines::Condition;
use crate::ledger::estimate_tokens;

/// One MCP (or baseline) tool definition as an agent would see it in tools/list.
#[derive(Clone, Debug)]
pub struct ToolDef {
    pub name: &'static str,
    pub description: &'static str,
    pub input_schema: Value,
}

// Generated and checked against the server by service_mcp::hivebench_tools_match_mcp.
// Keep the parsed strings alive for ToolDef without linking the server into hivebench.
static MCP_TOOLS: LazyLock<Vec<Value>> = LazyLock::new(|| {
    serde_json::from_str(include_str!("mcp-tools.json")).expect("valid MCP tools snapshot")
});

/// Hivemind MCP definitions in the same order as tools/list.
pub fn hivemind_mcp_tools() -> Vec<ToolDef> {
    MCP_TOOLS
        .iter()
        .map(|tool| ToolDef {
            name: tool["name"].as_str().expect("MCP tool name"),
            description: tool["description"].as_str().expect("MCP tool description"),
            input_schema: tool["inputSchema"].clone(),
        })
        .collect()
}

fn b1b_notes_tools() -> Vec<ToolDef> {
    vec![ToolDef {
        name: "read_notes",
        description: "Read the always-loaded curated notes file (AGENTS.md style).",
        input_schema: json!({
            "type": "object",
            "properties": {},
            "additionalProperties": false
        }),
    }]
}

fn b1c_markdown_tools() -> Vec<ToolDef> {
    vec![
        ToolDef {
            name: "read_memory_index",
            description: "Read MEMORY.md index of topic files.",
            input_schema: json!({
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }),
        },
        ToolDef {
            name: "grep_memory",
            description: "Grep topic markdown files for query tokens.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "query": { "type": "string" }
                },
                "required": ["query"]
            }),
        },
    ]
}

fn oracle_inject_tools() -> Vec<ToolDef> {
    vec![ToolDef {
        name: "inject_gold",
        description: "Inject verified gold memories for the oracle condition.",
        input_schema: json!({
            "type": "object",
            "properties": {
                "claim_ids": { "type": "array", "items": { "type": "string" } }
            },
            "required": ["claim_ids"]
        }),
    }]
}

/// Tools charged under a given evaluation condition.
pub fn tools_for_condition(condition: Condition) -> Vec<ToolDef> {
    match condition {
        Condition::B0 => Vec::new(),
        Condition::B1b => b1b_notes_tools(),
        Condition::B1c => b1c_markdown_tools(),
        Condition::Oracle => oracle_inject_tools(),
        Condition::B2 | Condition::Hivemind => hivemind_mcp_tools(),
    }
}

/// Render a tools/list payload the way an agent loop would serialize it.
pub fn render_tools_list(tools: &[ToolDef]) -> String {
    let list: Vec<Value> = tools
        .iter()
        .map(|t| {
            json!({
                "name": t.name,
                "description": t.description,
                "inputSchema": t.input_schema,
            })
        })
        .collect();
    serde_json::to_string(&list).expect("tool list json")
}

/// Measured tool-schema tokens for a condition (chars÷4 over tools/list JSON).
pub fn tool_schema_tokens(condition: Condition) -> u64 {
    // Charge compact JSON, excluding the snapshot's indentation and line breaks.
    static MCP_TOKENS: LazyLock<u64> = LazyLock::new(|| {
        estimate_tokens(&serde_json::to_string(&*MCP_TOOLS).expect("tool list json"))
    });
    match condition {
        Condition::Hivemind | Condition::B2 => *MCP_TOKENS,
        Condition::B0 => 0,
        _ => estimate_tokens(&render_tools_list(&tools_for_condition(condition))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hivemind_conditions_charge_the_full_tool_list() {
        for condition in [Condition::Hivemind, Condition::B2] {
            let rendered = render_tools_list(&tools_for_condition(condition));
            assert_eq!(
                serde_json::from_str::<Vec<Value>>(&rendered).unwrap(),
                *MCP_TOOLS
            );
            assert_eq!(tool_schema_tokens(condition), estimate_tokens(&rendered));
        }
    }

    #[test]
    fn b0_has_no_memory_tool_schemas() {
        assert_eq!(tool_schema_tokens(Condition::B0), 0);
    }
}
