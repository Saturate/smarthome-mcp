use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio_tungstenite::tungstenite::Message;

use smarthome_mcp::config::HaConfig;
use smarthome_mcp::ha::HaClient;

const READ_DELAY: Duration = Duration::from_millis(100);

#[derive(Default)]
struct FakeState {
    energy: Value,
    lovelace: Value,
}

async fn handle(state: &Mutex<FakeState>, msg: &Value) -> Value {
    let result = match msg["type"].as_str() {
        Some("energy/get_prefs") => {
            tokio::time::sleep(READ_DELAY).await;
            state.lock().map(|s| s.energy.clone()).unwrap_or_default()
        }
        Some("energy/save_prefs") => {
            if let Ok(mut s) = state.lock() {
                s.energy["device_consumption"] = msg["device_consumption"].clone();
                s.energy.clone()
            } else {
                Value::Null
            }
        }
        Some("lovelace/config") => {
            tokio::time::sleep(READ_DELAY).await;
            state.lock().map(|s| s.lovelace.clone()).unwrap_or_default()
        }
        Some("lovelace/config/save") => {
            if let Ok(mut s) = state.lock() {
                s.lovelace = msg["config"].clone();
            }
            Value::Null
        }
        _ => Value::Null,
    };
    json!({"id": msg["id"], "type": "result", "success": true, "result": result})
}

async fn fake_ha(listener: TcpListener, state: Arc<Mutex<FakeState>>) {
    while let Ok((tcp, _)) = listener.accept().await {
        let state = state.clone();
        tokio::spawn(async move {
            let Ok(mut ws) = tokio_tungstenite::accept_async(tcp).await else {
                return;
            };
            let _ = ws.send(Message::text(r#"{"type":"auth_required"}"#)).await;
            let _ = ws.next().await;
            let _ = ws.send(Message::text(r#"{"type":"auth_ok"}"#)).await;
            let (sink, mut stream) = ws.split();
            let sink = Arc::new(tokio::sync::Mutex::new(sink));
            while let Some(Ok(Message::Text(text))) = stream.next().await {
                let Ok(msg) = serde_json::from_str::<Value>(text.as_str()) else {
                    continue;
                };
                let state = state.clone();
                let sink = sink.clone();
                tokio::spawn(async move {
                    let reply = handle(&state, &msg).await;
                    let _ = sink
                        .lock()
                        .await
                        .send(Message::text(reply.to_string()))
                        .await;
                });
            }
        });
    }
}

async fn connected_client(state: FakeState) -> (HaClient, Arc<Mutex<FakeState>>) {
    let state = Arc::new(Mutex::new(state));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(fake_ha(listener, state.clone()));
    let client = HaClient::new(&HaConfig {
        url: format!("http://{addr}"),
        token: "t".to_string(),
    });
    client.ws().start();
    for _ in 0..100 {
        if client.ws().is_connected() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(client.ws().is_connected());
    (client, state)
}

#[tokio::test]
async fn parallel_energy_adds_keep_every_device_and_source() {
    let (client, state) = connected_client(FakeState {
        energy: json!({
            "energy_sources": [{"type": "grid"}],
            "device_consumption": [{"stat_consumption": "sensor.fridge"}],
        }),
        ..FakeState::default()
    })
    .await;

    let other = client.clone();
    let (a, b) = tokio::join!(
        client.add_energy_device("sensor.plug_a", Some("A"), None),
        other.add_energy_device("sensor.plug_b", Some("B"), None),
    );
    assert!(a.is_ok() && b.is_ok(), "{a:?} {b:?}");

    let energy = state.lock().map(|s| s.energy.clone()).unwrap();
    let stats: Vec<&str> = energy["device_consumption"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|d| d["stat_consumption"].as_str())
        .collect();
    assert_eq!(stats.len(), 3, "{stats:?}");
    assert!(stats.contains(&"sensor.fridge"));
    assert!(stats.contains(&"sensor.plug_a"));
    assert!(stats.contains(&"sensor.plug_b"));
    assert_eq!(energy["energy_sources"], json!([{"type": "grid"}]));
}

#[tokio::test]
async fn parallel_view_upserts_keep_every_view() {
    let (client, state) = connected_client(FakeState {
        lovelace: json!({"title": "Plugs", "views": [{"path": "home"}]}),
        ..FakeState::default()
    })
    .await;

    let other = client.clone();
    let (a, b) = tokio::join!(
        client.upsert_dashboard_view(Some("energy-plugs"), json!({"path": "daily"})),
        other.upsert_dashboard_view(Some("energy-plugs"), json!({"path": "monthly"})),
    );
    assert!(a.is_ok() && b.is_ok(), "{a:?} {b:?}");

    let lovelace = state.lock().map(|s| s.lovelace.clone()).unwrap();
    let paths: Vec<&str> = lovelace["views"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|v| v["path"].as_str())
        .collect();
    assert_eq!(paths.len(), 3, "{paths:?}");
    assert!(paths.contains(&"home"));
    assert!(paths.contains(&"daily"));
    assert!(paths.contains(&"monthly"));
    assert_eq!(lovelace["title"], "Plugs");
}
