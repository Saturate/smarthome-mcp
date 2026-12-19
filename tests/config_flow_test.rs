use std::sync::{Arc, Mutex};

use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::routing::{delete, post};
use axum::{Json, Router};
use serde_json::{Value, json};

use smarthome_mcp::config::HaConfig;
use smarthome_mcp::ha::HaClient;
use smarthome_mcp::ha::client::HaError;

#[derive(Clone, Copy)]
enum Script {
    UtilityMeter,
    TwoSteps,
    RejectsData,
    SchemaError,
    Menu,
}

#[derive(Clone)]
struct Mock {
    script: Script,
    calls: Arc<Mutex<Vec<String>>>,
}

impl Mock {
    fn record(&self, call: String) {
        if let Ok(mut calls) = self.calls.lock() {
            calls.push(call);
        }
    }
}

fn form(step_id: &str, errors: Value) -> Json<Value> {
    Json(json!({
        "type": "form",
        "flow_id": "flow1",
        "handler": "utility_meter",
        "step_id": step_id,
        "data_schema": [{"name": "name", "required": true}],
        "errors": errors,
    }))
}

fn created() -> Json<Value> {
    Json(json!({
        "type": "create_entry",
        "flow_id": "flow1",
        "title": "Plug daily",
        "result": {"entry_id": "entry123", "domain": "utility_meter", "title": "Plug daily"},
    }))
}

async fn start(
    State(mock): State<Mock>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> (StatusCode, Json<Value>) {
    let auth = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_string();
    mock.record(format!("start {} {auth}", body["handler"]));
    if let Script::Menu = mock.script {
        return (
            StatusCode::OK,
            Json(json!({
                "type": "menu",
                "flow_id": "flow1",
                "handler": "template",
                "step_id": "user",
                "menu_options": ["binary_sensor", "sensor"],
            })),
        );
    }
    (StatusCode::OK, form("user", json!({})))
}

async fn step(
    State(mock): State<Mock>,
    Path(flow_id): Path<String>,
    Json(body): Json<Value>,
) -> (StatusCode, Json<Value>) {
    mock.record(format!("step {flow_id} {body}"));
    match mock.script {
        Script::UtilityMeter => {
            if body["source"] == "sensor.plug_energy" && body["cycle"] == "daily" {
                (StatusCode::OK, created())
            } else {
                (StatusCode::OK, form("user", json!({"base": "unexpected"})))
            }
        }
        Script::TwoSteps => {
            if body.get("second").is_some() {
                (StatusCode::OK, created())
            } else {
                (StatusCode::OK, form("options", json!({})))
            }
        }
        Script::RejectsData => (
            StatusCode::OK,
            form("user", json!({"source": "entity_not_found"})),
        ),
        Script::Menu => (StatusCode::OK, created()),
        Script::SchemaError => (
            StatusCode::BAD_REQUEST,
            Json(json!({"message": "extra keys not allowed @ data['bogus']"})),
        ),
    }
}

async fn abort(State(mock): State<Mock>, Path(flow_id): Path<String>) -> Json<Value> {
    mock.record(format!("delete {flow_id}"));
    Json(json!({"message": "ok"}))
}

async fn serve(script: Script) -> (HaClient, Arc<Mutex<Vec<String>>>) {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let mock = Mock {
        script,
        calls: calls.clone(),
    };
    let app = Router::new()
        .route("/api/config/config_entries/flow", post(start))
        .route("/api/config/config_entries/flow/{flow_id}", post(step))
        .route("/api/config/config_entries/flow/{flow_id}", delete(abort))
        .with_state(mock);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    let client = HaClient::new(&HaConfig {
        url: format!("http://{addr}"),
        token: "test-token".to_string(),
    });
    (client, calls)
}

fn calls(log: &Arc<Mutex<Vec<String>>>) -> Vec<String> {
    log.lock().map(|c| c.clone()).unwrap_or_default()
}

fn utility_meter_fields() -> Value {
    json!({
        "name": "Plug daily",
        "source": "sensor.plug_energy",
        "cycle": "daily",
        "offset": 0,
        "tariffs": [],
        "net_consumption": false,
        "delta_values": false,
        "periodically_resetting": true,
        "always_available": false,
    })
}

#[tokio::test]
async fn utility_meter_flow_creates_entry() {
    let (client, log) = serve(Script::UtilityMeter).await;
    let created = client
        .create_config_entry("utility_meter", vec![utility_meter_fields()])
        .await
        .unwrap();
    assert_eq!(created["result"]["entry_id"], "entry123");
    let calls = calls(&log);
    assert_eq!(calls.len(), 2, "{calls:?}");
    assert_eq!(calls[0], "start \"utility_meter\" Bearer test-token");
    assert!(calls[1].starts_with("step flow1 "));
    let sent: Value = serde_json::from_str(calls[1].trim_start_matches("step flow1 ")).unwrap();
    assert_eq!(sent, utility_meter_fields());
}

#[tokio::test]
async fn multi_step_flow_submits_steps_in_order() {
    let (client, log) = serve(Script::TwoSteps).await;
    let created = client
        .create_config_entry("template", vec![json!({"first": 1}), json!({"second": 2})])
        .await
        .unwrap();
    assert_eq!(created["type"], "create_entry");
    assert_eq!(calls(&log).len(), 3);
}

#[tokio::test]
async fn missing_step_data_aborts_and_returns_schema() {
    let (client, log) = serve(Script::TwoSteps).await;
    let err = client
        .create_config_entry("template", vec![json!({"first": 1})])
        .await
        .unwrap_err();
    let msg = err.to_string();
    assert!(msg.contains("options"), "{msg}");
    assert!(msg.contains("schema"), "{msg}");
    assert_eq!(calls(&log).last().map(String::as_str), Some("delete flow1"));
}

#[tokio::test]
async fn form_errors_abort_the_flow() {
    let (client, log) = serve(Script::RejectsData).await;
    let err = client
        .create_config_entry("utility_meter", vec![utility_meter_fields()])
        .await
        .unwrap_err();
    assert!(err.to_string().contains("entity_not_found"), "{err}");
    assert_eq!(calls(&log).last().map(String::as_str), Some("delete flow1"));
}

#[tokio::test]
async fn http_error_aborts_and_keeps_ha_message() {
    let (client, log) = serve(Script::SchemaError).await;
    let err = client
        .create_config_entry("utility_meter", vec![json!({"bogus": 1})])
        .await
        .unwrap_err();
    assert!(
        matches!(err, HaError::Api { status: 400, ref body } if body.contains("extra keys")),
        "{err}"
    );
    assert_eq!(calls(&log).last().map(String::as_str), Some("delete flow1"));
}

#[tokio::test]
async fn menu_flow_is_rejected_clearly_and_aborted() {
    let (client, log) = serve(Script::Menu).await;
    let err = client
        .create_config_entry("template", vec![json!({"name": "x"})])
        .await
        .unwrap_err();
    let msg = err.to_string();
    assert!(msg.contains("'menu'"), "{msg}");
    assert!(msg.contains("only form steps"), "{msg}");
    assert_eq!(
        calls(&log),
        vec![
            "start \"template\" Bearer test-token".to_string(),
            "delete flow1".to_string()
        ]
    );
}
