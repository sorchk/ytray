//! The shared MCP tool contract that Linux, macOS and Windows share.
//!
//! `contracts/mcp-tools.json` is the single source of truth for the tools the
//! two MCP endpoints expose. The file was copied verbatim from the macOS
//! sources (`darwin/Sources/YTray/MCPServer.swift` for the instance server and
//! `darwin/Sources/YTray/YTrayMCPService.swift` for the page server), so the
//! macOS implementation is the reference behaviour.
//!
//! The tests below compare the Linux implementation with the contract file:
//! the names of the tools and their order, and the `description`,
//! `inputSchema` and `annotations` of every tool, for both endpoints.

use serde_json::Value;
use std::path::{Path, PathBuf};

/// The name of the instance endpoint in the contract file.
const INSTANCE: &str = "instance";
/// The name of the page endpoint in the contract file.
const PAGE: &str = "page";

/// The path of the shared contract file.
///
/// `CARGO_MANIFEST_DIR` is `linux/core`, so two levels up is the root of the
/// repository.
fn contract_path() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../contracts/mcp-tools.json")
}

/// Read the shared contract file.
///
/// A missing or broken contract file is a failure, never a reason to skip the
/// comparison.
fn load_contract() -> Value {
    let path = contract_path();
    let text = std::fs::read_to_string(&path).unwrap_or_else(|error| {
        panic!(
            "the shared mcp tool contract {} cannot be read: {error}",
            path.display()
        )
    });
    serde_json::from_str(&text).unwrap_or_else(|error| {
        panic!(
            "the shared mcp tool contract {} is not valid json: {error}",
            path.display()
        )
    })
}

/// The tools of one endpoint of the contract file.
fn contract_tools(contract: &Value, segment: &str) -> Vec<Value> {
    contract
        .get("servers")
        .and_then(|servers| servers.get(segment))
        .and_then(|server| server.get("tools"))
        .and_then(Value::as_array)
        .unwrap_or_else(|| {
            panic!("the shared mcp tool contract has no tools for the {segment} server")
        })
        .clone()
}

/// The names of the tools, in the order the endpoint publishes them.
fn tool_names(tools: &[Value]) -> Vec<String> {
    tools
        .iter()
        .map(|tool| {
            tool.get("name")
                .and_then(Value::as_str)
                .unwrap_or_else(|| panic!("a tool of the endpoint has no name"))
                .to_string()
        })
        .collect()
}

/// Compare one field of every tool with the contract.
///
/// The tools are compared in the order of the contract, and the name of the
/// drifting tool is part of the failure message.
fn assert_field_matches(contract_tools: &[Value], actual_tools: &[Value], field: &str) {
    assert_eq!(
        contract_tools.len(),
        actual_tools.len(),
        "the endpoint publishes {} tools while the contract describes {}",
        actual_tools.len(),
        contract_tools.len()
    );
    for (index, expected) in contract_tools.iter().enumerate() {
        let actual = &actual_tools[index];
        let name = expected
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or_else(|| panic!("a tool of the contract has no name"));
        let expected_value = expected
            .get(field)
            .unwrap_or_else(|| panic!("the contract tool {name} of the contract has no {field}"));
        let actual_value = actual
            .get(field)
            .unwrap_or_else(|| panic!("the linux tool {name} has no {field}"));
        assert_eq!(
            expected_value, actual_value,
            "the {field} of the {name} tool drifted from the shared contract"
        );
    }
}

/// The path of the Linux readme of the repository.
///
/// `CARGO_MANIFEST_DIR` is `linux/core`, so two levels up is the root of the
/// repository.
fn readme_path() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../linux/README.md")
}

/// The keywords the Linux readme has to mention.
///
/// The readme is the only place where the ports of the two endpoints, the
/// tray, the autostart entry and the installation artefacts are written down
/// for the users, so a keyword going missing is a documentation regression.
const README_KEYWORDS: [&str; 5] = ["19222", "51373", "AppIndicator", "autostart", "AppImage"];

/// The Linux readme has to document the constraints of the Linux build.
#[test]
fn the_readme_documents_the_linux_constraints() {
    let path = readme_path();
    let text = std::fs::read_to_string(&path).unwrap_or_else(|error| {
        panic!(
            "the linux readme {} cannot be read: {error}. The readme documents the two mcp endpoints, the tray, the autostart entry and the installation.",
            path.display()
        )
    });
    let missing: Vec<&str> = README_KEYWORDS
        .iter()
        .copied()
        .filter(|keyword| !text.contains(keyword))
        .collect();
    assert!(
        missing.is_empty(),
        "the linux readme {} does not mention {}",
        path.display(),
        missing.join(", ")
    );
}

/// The tools the Linux instance endpoint publishes.
fn linux_instance_tools() -> Vec<Value> {
    let tools = ytray_core::mcp::tools();
    tools
        .as_array()
        .unwrap_or_else(|| panic!("the instance tools of linux are not an array"))
        .clone()
}

/// The tools the Linux page endpoint publishes.
fn linux_page_tools() -> Vec<Value> {
    ytray_core::mcp::page_server::page_tool_definitions()
}

#[test]
fn contract_file_is_present_and_well_formed() {
    let contract = load_contract();
    assert_eq!(
        contract.get("schemaVersion"),
        Some(&Value::from(1)),
        "the shared contract does not use the schema version 1"
    );
    let servers = contract
        .get("servers")
        .and_then(Value::as_object)
        .unwrap_or_else(|| panic!("the shared contract has no servers"));
    assert!(
        servers.contains_key(INSTANCE),
        "the shared contract has no {INSTANCE} server"
    );
    assert!(
        servers.contains_key(PAGE),
        "the shared contract has no {PAGE} server"
    );
    assert_eq!(
        servers[INSTANCE].get("port"),
        Some(&Value::from(19222)),
        "the instance server of the contract does not use the port 19222"
    );
    assert_eq!(
        servers[PAGE].get("port"),
        Some(&Value::from(51373)),
        "the page server of the contract does not use the port 51373"
    );
    for (segment, count) in [(INSTANCE, 5usize), (PAGE, 4usize)] {
        let tools = contract_tools(&contract, segment);
        assert_eq!(
            tools.len(),
            count,
            "the {segment} server of the contract does not describe {count} tools"
        );
        for tool in &tools {
            let name = tool
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or_else(|| panic!("a tool of the {segment} server has no name"));
            for key in ["name", "description", "inputSchema", "annotations"] {
                assert!(
                    tool.get(key).is_some(),
                    "the tool {name} of the {segment} server has no {key}"
                );
            }
        }
    }
}

#[test]
fn instance_tool_names_match_the_contract() {
    let contract = load_contract();
    let expected = tool_names(&contract_tools(&contract, INSTANCE));
    let actual = tool_names(&linux_instance_tools());
    assert_eq!(
        expected, actual,
        "the names of the tools of the instance endpoint drifted from the shared contract"
    );
}

#[test]
fn instance_tool_descriptions_match_the_contract() {
    let contract = load_contract();
    assert_field_matches(
        &contract_tools(&contract, INSTANCE),
        &linux_instance_tools(),
        "description",
    );
}

#[test]
fn instance_tool_input_schemas_match_the_contract() {
    let contract = load_contract();
    assert_field_matches(
        &contract_tools(&contract, INSTANCE),
        &linux_instance_tools(),
        "inputSchema",
    );
}

#[test]
fn instance_tool_annotations_match_the_contract() {
    let contract = load_contract();
    assert_field_matches(
        &contract_tools(&contract, INSTANCE),
        &linux_instance_tools(),
        "annotations",
    );
}

#[test]
fn page_tool_names_match_the_contract() {
    let contract = load_contract();
    let expected = tool_names(&contract_tools(&contract, PAGE));
    let actual = tool_names(&linux_page_tools());
    assert_eq!(
        expected, actual,
        "the names of the tools of the page endpoint drifted from the shared contract"
    );
}

#[test]
fn page_tool_descriptions_match_the_contract() {
    let contract = load_contract();
    assert_field_matches(
        &contract_tools(&contract, PAGE),
        &linux_page_tools(),
        "description",
    );
}

#[test]
fn page_tool_input_schemas_match_the_contract() {
    let contract = load_contract();
    assert_field_matches(
        &contract_tools(&contract, PAGE),
        &linux_page_tools(),
        "inputSchema",
    );
}

#[test]
fn page_tool_annotations_match_the_contract() {
    let contract = load_contract();
    assert_field_matches(
        &contract_tools(&contract, PAGE),
        &linux_page_tools(),
        "annotations",
    );
}
