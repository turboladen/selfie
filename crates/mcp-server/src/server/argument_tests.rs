// A call naming an argument its tool does not have is refused before the tool
// runs, and the refusal names the argument.

use std::time::Duration;

use rmcp::model::{CallToolRequestParams, CallToolResult, Tool};
use selfie::sync_service::MockSyncService;
use serde_json::{Value, json};

use super::{
    cancellation_tests::{connected, server_over},
    sync_tests::server_mocking,
    tests::LiveServer,
};
use crate::services::ServiceSet;

const UNKNOWN: &str = "no_such_argument";

fn tools() -> Vec<Tool> {
    let tools = LiveServer::tool_router().list_all();
    assert!(!tools.is_empty(), "the walk must have tools to walk");
    tools
}

// Every object in `schema` that accepts a name it does not list, as a path from
// the schema's root. A map, whose names are the caller's to choose, gives a
// schema for its values instead of listing names, and is not one.
fn open_objects(schema: &Value, path: &str, open: &mut Vec<String>) {
    match schema {
        Value::Object(fields) => {
            let is_object = match &fields.get("type") {
                Some(Value::Array(types)) => types.contains(&json!("object")),
                Some(name) => **name == json!("object"),
                None => false,
            };
            let lists_names = fields.contains_key("properties");
            let closed = match fields.get("additionalProperties") {
                Some(Value::Bool(allowed)) => !allowed,
                Some(_) => !lists_names,
                None => false,
            };
            if (is_object || lists_names) && !closed {
                open.push(path.to_string());
            }
            for (key, value) in fields {
                open_objects(value, &format!("{path}/{key}"), open);
            }
        }
        Value::Array(items) => {
            for (index, item) in items.iter().enumerate() {
                open_objects(item, &format!("{path}/{index}"), open);
            }
        }
        _ => {}
    }
}

// Calls `tool` over the protocol, as a client does.
async fn call<S: ServiceSet>(
    server: &super::SelfieServer<S>,
    tool: &str,
    arguments: Value,
) -> CallToolResult {
    let limit = Duration::from_secs(10);
    let Value::Object(arguments) = arguments else {
        panic!("arguments are an object: {arguments}");
    };
    let (client, serving) = connected(server).await;
    let result = tokio::time::timeout(
        limit,
        client.call_tool(CallToolRequestParams::new(tool.to_string()).with_arguments(arguments)),
    )
    .await
    .expect("the call answered")
    .unwrap();
    client.cancel().await.unwrap();
    // A panic in the serving task, such as a call a mock did not expect, is
    // reported here rather than lost.
    tokio::time::timeout(limit, serving)
        .await
        .expect("the server stopped")
        .expect("the server did not panic");
    result
}

fn assert_refuses(result: &CallToolResult, argument: &str, call: &str) {
    let text = &result.content[0].as_text().expect("results are text").text;
    assert_eq!(result.is_error, Some(true), "{call}: {text}");
    assert!(
        text.contains(&format!("unknown field `{argument}`")),
        "{call}: {text}"
    );
}

// The walk below proves nothing unless it can find an open object. A nested
// struct with no fields is one with no `properties` to notice.
#[test]
fn the_schema_walk_finds_an_open_object() {
    let struct_of = |field: Value| {
        json!({
            "type": "object",
            "additionalProperties": false,
            "properties": { "field": field },
        })
    };
    for (field, is_open) in [
        (json!({ "type": "object" }), true),
        (json!({ "type": ["object", "null"] }), true),
        (json!({ "type": "object", "properties": {} }), true),
        (
            json!({ "type": "object", "additionalProperties": true }),
            true,
        ),
        (
            json!({ "type": "object", "additionalProperties": false }),
            false,
        ),
        (
            json!({ "type": "object", "additionalProperties": { "type": "string" } }),
            false,
        ),
        (json!({ "type": "string" }), false),
    ] {
        let mut open = Vec::new();
        open_objects(&struct_of(field.clone()), "", &mut open);
        let expected = if is_open {
            vec!["/properties/field"]
        } else {
            vec![]
        };
        assert_eq!(open, expected, "{field}");
    }
}

// Walks the schemas a client reads, nested ones included, so a parameter struct
// added later cannot leave an argument name unchecked.
#[test]
fn every_tool_schema_refuses_unknown_arguments() {
    for tool in tools() {
        let schema = Value::Object((*tool.input_schema).clone());
        assert!(
            schema["properties"].is_object(),
            "{}: the root lists its arguments, even when it has none: {schema}",
            tool.name
        );
        let mut open = Vec::new();
        open_objects(&schema, "", &mut open);
        assert_eq!(open, Vec::<String>::new(), "{}: {schema}", tool.name);
    }
}

// The schema is a client's to check or ignore, so the server refuses too. The
// mock sync service expects no call, so one that reaches it panics.
#[tokio::test]
async fn every_tool_refuses_a_call_with_an_unknown_argument() {
    let (_temp, server) = server_mocking(MockSyncService::new());

    for tool in tools() {
        let result = call(&server, &tool.name, json!({ UNKNOWN: true })).await;
        assert_refuses(&result, UNKNOWN, &tool.name);
    }
}

// A misspelled `dry_run` deploys nothing. The control is the same call spelled
// correctly without it, which writes the target.
#[tokio::test]
async fn deploy_with_a_misspelled_dry_run_deploys_nothing() {
    let temp = tempfile::TempDir::new().unwrap();
    let packages = temp.path().join("packages");
    let target = temp.path().join("deployed.conf");
    std::fs::create_dir(&packages).unwrap();
    std::fs::write(packages.join("app.conf"), "content\n").unwrap();
    std::fs::write(
        packages.join("app.yml"),
        format!(
            "name: app\ndotfiles:\n  - source: app.conf\n    target: {}\n\
             environments:\n  test:\n    install: \"true\"\n",
            target.display()
        ),
    )
    .unwrap();
    let server = server_over(&packages, Some(&temp.path().join("state")));

    let result = call(&server, "selfie_dotfiles_deploy", json!({ "dryRun": true })).await;

    assert_refuses(&result, "dryRun", "selfie_dotfiles_deploy");
    assert!(!target.exists(), "a refused call deployed the dotfile");

    let result = call(&server, "selfie_dotfiles_deploy", json!({})).await;
    assert_ne!(result.is_error, Some(true), "{result:?}");
    assert!(target.exists(), "the control deploys the dotfile");
}

// An unknown name inside a nested object refuses the whole call, so a batch
// saves none of its updates.
#[tokio::test]
async fn an_unknown_nested_argument_saves_nothing() {
    let temp = tempfile::TempDir::new().unwrap();
    let spec = temp.path().join("t.yml");
    let written = "name: t\nenvironments:\n  test:\n    install: \"true\"\n";
    std::fs::write(&spec, written).unwrap();
    let server = server_over(temp.path(), None);

    for (tool, arguments, argument) in [
        (
            "selfie_spec_update_batch",
            json!({ "updates": [
                { "package": "t", "description": "first" },
                { "package": "t", "desc": "second" },
            ] }),
            "desc",
        ),
        (
            "selfie_spec_update",
            json!({ "package": "t", "add_environment": {
                "name": "other", "install": "true", "audt": "false",
            } }),
            "audt",
        ),
    ] {
        let result = call(&server, tool, arguments).await;

        assert_refuses(&result, argument, tool);
        assert_eq!(std::fs::read_to_string(&spec).unwrap(), written, "{tool}");
    }
}
