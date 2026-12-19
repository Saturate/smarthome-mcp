use serde_json::Value;

/// Upper bound on form submissions in one flow, so a flow that keeps asking can't loop forever.
pub const MAX_FLOW_STEPS: usize = 10;

/// What a config flow response asks for next.
#[derive(Debug, Clone, PartialEq)]
pub enum FlowState {
    Form {
        flow_id: String,
        step_id: String,
        errors: Value,
        data_schema: Value,
    },
    Created,
    Aborted {
        reason: String,
    },
    Unsupported {
        flow_type: String,
    },
}

pub fn classify(response: &Value) -> FlowState {
    let field = |name: &str| {
        response
            .get(name)
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string()
    };
    match response.get("type").and_then(Value::as_str) {
        Some("form") => FlowState::Form {
            flow_id: field("flow_id"),
            step_id: field("step_id"),
            errors: response.get("errors").cloned().unwrap_or(Value::Null),
            data_schema: response.get("data_schema").cloned().unwrap_or(Value::Null),
        },
        Some("create_entry") => FlowState::Created,
        Some("abort") => FlowState::Aborted {
            reason: field("reason"),
        },
        other => FlowState::Unsupported {
            flow_type: other.unwrap_or("missing").to_string(),
        },
    }
}

pub fn has_errors(errors: &Value) -> bool {
    match errors {
        Value::Object(map) => !map.is_empty(),
        Value::Null => false,
        _ => true,
    }
}

/// Entity ids in an entity registry listing that belong to `entry_id`.
pub fn entities_for_entry(registry: &Value, entry_id: &str) -> Vec<String> {
    registry
        .as_array()
        .map(|entries| {
            entries
                .iter()
                .filter(|e| e.get("config_entry_id").and_then(Value::as_str) == Some(entry_id))
                .filter_map(|e| e.get("entity_id").and_then(Value::as_str))
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn classifies_form() {
        let state = classify(&json!({
            "type": "form", "flow_id": "abc", "step_id": "user",
            "errors": {"base": "x"}, "data_schema": [{"name": "name"}],
        }));
        assert_eq!(
            state,
            FlowState::Form {
                flow_id: "abc".to_string(),
                step_id: "user".to_string(),
                errors: json!({"base": "x"}),
                data_schema: json!([{"name": "name"}]),
            }
        );
    }

    #[test]
    fn classifies_terminal_and_unknown_types() {
        assert_eq!(
            classify(&json!({"type": "create_entry"})),
            FlowState::Created
        );
        assert_eq!(
            classify(&json!({"type": "abort", "reason": "already_configured"})),
            FlowState::Aborted {
                reason: "already_configured".to_string()
            }
        );
        assert_eq!(
            classify(&json!({"type": "menu"})),
            FlowState::Unsupported {
                flow_type: "menu".to_string()
            }
        );
        assert_eq!(
            classify(&json!({})),
            FlowState::Unsupported {
                flow_type: "missing".to_string()
            }
        );
    }

    #[test]
    fn errors_detection() {
        assert!(!has_errors(&Value::Null));
        assert!(!has_errors(&json!({})));
        assert!(has_errors(&json!({"base": "invalid"})));
    }

    #[test]
    fn filters_registry_by_entry() {
        let registry = json!([
            {"entity_id": "sensor.plug_daily", "config_entry_id": "e1"},
            {"entity_id": "sensor.other", "config_entry_id": "e2"},
            {"entity_id": "sensor.plug_daily_2", "config_entry_id": "e1"},
            {"entity_id": "sensor.no_entry", "config_entry_id": null},
        ]);
        assert_eq!(
            entities_for_entry(&registry, "e1"),
            vec!["sensor.plug_daily", "sensor.plug_daily_2"]
        );
        assert!(entities_for_entry(&json!({}), "e1").is_empty());
    }
}
