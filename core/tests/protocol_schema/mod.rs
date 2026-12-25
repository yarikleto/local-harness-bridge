//! The published schema of the protocol, for tests that compare the core with it.
use jsonschema::Validator;
use local_harness_bridge_core::rpc;
use serde_json::{Value, json};

/// Fails unless `$defs/{definition}` describes every member of these messages. Receivers ignore members that they do
/// not know, but the schema has to list whatever this core emits.
pub fn assert_described<'a>(definition: &str, messages: impl IntoIterator<Item = &'a Value>) {
    let mut document = document();
    close(&mut document);
    let schema = validator(document, definition);
    for message in messages {
        let problems: Vec<String> = schema
            .iter_errors(message)
            .map(|problem| format!("  {}: {problem}", problem.instance_path()))
            .collect();
        assert!(
            problems.is_empty(),
            "docs/protocol/v1.schema.json does not describe this {definition}: {message}\n{}",
            problems.join("\n")
        );
    }
}

pub fn document() -> Value {
    serde_json::from_str(rpc::SCHEMA).unwrap()
}

/// Validates against one definition instead of a whole record.
pub fn validator(mut document: Value, definition: &str) -> Validator {
    let root = document.as_object_mut().unwrap();
    root.remove("anyOf");
    root.insert("$ref".into(), json!(format!("#/$defs/{definition}")));
    jsonschema::draft202012::new(&document).unwrap()
}

/// Removes the room that the schema leaves for later cores.
fn close(schema: &mut Value) {
    if schema.get("properties").is_some() && schema["additionalProperties"] == true {
        schema["additionalProperties"] = json!(false);
    }
    if let Some([known, any]) = schema
        .get("anyOf")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
    {
        if known.get("enum").is_some() && *any == json!({"type":"string"}) {
            schema["anyOf"] = json!([known]);
        }
    }
    match schema {
        Value::Object(members) => members.values_mut().for_each(close),
        Value::Array(entries) => entries.iter_mut().for_each(close),
        _ => {}
    }
}
