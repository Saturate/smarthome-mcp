use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::config::HaConfig;
use crate::ha::config_flow::{self, FlowState, MAX_FLOW_STEPS};
use crate::ha::dashboard::{self, ViewUpsert};
use crate::ha::energy::{self, DeviceListUpdate};
use crate::ha::ws::{HaWsClient, HaWsError};
use crate::util::parse_jinja_list;

const TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HaEntityState {
    pub entity_id: String,
    pub state: String,
    pub attributes: HashMap<String, Value>,
    pub last_changed: String,
    pub last_updated: String,
}

#[derive(Debug, Clone)]
pub struct HaClient {
    client: Client,
    base_url: String,
    ws: HaWsClient,
    config_edit: Arc<tokio::sync::Mutex<()>>,
}

impl HaClient {
    pub fn new(config: &HaConfig) -> Self {
        let base_url = config.url.trim_end_matches('/').to_string();
        let client = Client::builder()
            .timeout(TIMEOUT)
            .default_headers({
                let mut headers = reqwest::header::HeaderMap::new();
                headers.insert(
                    reqwest::header::AUTHORIZATION,
                    format!("Bearer {}", config.token).parse().unwrap(),
                );
                headers
            })
            .build()
            .expect("failed to build HTTP client");

        let ws = HaWsClient::new(&base_url, &config.token);
        Self {
            client,
            base_url,
            ws,
            config_edit: Arc::new(tokio::sync::Mutex::new(())),
        }
    }

    pub fn ws(&self) -> &HaWsClient {
        &self.ws
    }

    pub async fn ws_request(&self, msg_type: &str, fields: Value) -> Result<Value, HaError> {
        Ok(self.ws.request(msg_type, fields).await?)
    }

    pub async fn get_states(&self) -> Result<Vec<HaEntityState>, HaError> {
        let resp = self
            .client
            .get(format!("{}/api/states", self.base_url))
            .send()
            .await?
            .error_for_status()?;
        Ok(resp.json().await?)
    }

    pub async fn get_states_by_domain(&self, domain: &str) -> Result<Vec<HaEntityState>, HaError> {
        let states = self.get_states().await?;
        let prefix = format!("{domain}.");
        Ok(states
            .into_iter()
            .filter(|s| s.entity_id.starts_with(&prefix))
            .collect())
    }

    pub async fn get_state(&self, entity_id: &str) -> Result<HaEntityState, HaError> {
        let resp = self
            .client
            .get(format!("{}/api/states/{entity_id}", self.base_url))
            .send()
            .await?
            .error_for_status()?;
        Ok(resp.json().await?)
    }

    pub async fn call_service(
        &self,
        domain: &str,
        service: &str,
        data: Value,
    ) -> Result<Vec<HaEntityState>, HaError> {
        let resp = self
            .client
            .post(format!("{}/api/services/{domain}/{service}", self.base_url))
            .json(&data)
            .send()
            .await?
            .error_for_status()?;
        Ok(resp.json().await?)
    }

    pub async fn call_service_with_response(
        &self,
        domain: &str,
        service: &str,
        data: Value,
    ) -> Result<Value, HaError> {
        let resp = self
            .client
            .post(format!(
                "{}/api/services/{domain}/{service}?return_response",
                self.base_url
            ))
            .json(&data)
            .send()
            .await?
            .error_for_status()?;
        Ok(resp.json().await?)
    }

    pub async fn render_template(&self, template: &str) -> Result<String, HaError> {
        let resp = self
            .client
            .post(format!("{}/api/template", self.base_url))
            .json(&serde_json::json!({ "template": template }))
            .send()
            .await?
            .error_for_status()?;
        Ok(resp.text().await?)
    }

    pub async fn get_areas(&self) -> Result<Vec<String>, HaError> {
        let raw = self.render_template("{{ areas() | list }}").await?;
        Ok(parse_jinja_list(&raw))
    }

    pub async fn get_area_name(&self, area_id: &str) -> Result<String, HaError> {
        self.render_template(&format!("{{{{ area_name('{area_id}') }}}}"))
            .await
    }

    pub async fn get_entities_in_area(&self, area_id: &str) -> Result<Vec<String>, HaError> {
        let raw = self
            .render_template(&format!("{{{{ area_entities('{area_id}') | list }}}}"))
            .await?;
        Ok(parse_jinja_list(&raw))
    }

    pub async fn get_entity_meta_map(
        &self,
        entity_ids: &[String],
    ) -> Result<HashMap<String, EntityMeta>, HaError> {
        if entity_ids.is_empty() {
            return Ok(HashMap::new());
        }
        let id_list = entity_ids
            .iter()
            .map(|id| format!("'{id}'"))
            .collect::<Vec<_>>()
            .join(", ");
        let template = format!(
            r#"{{%- set ns = namespace(d={{}}) -%}}
{{%- for eid in [{id_list}] -%}}
  {{%- set ea = area_name(eid) -%}}
  {{%- set da = device_attr(eid, 'area_id') -%}}
  {{%- set dn = device_attr(eid, 'name_by_user') or device_attr(eid, 'name') -%}}
  {{%- set area = ea if ea else (area_name(da) if da else None) -%}}
  {{%- set ns.d = dict(ns.d, **{{eid: {{'area': area, 'device': dn}}}}) -%}}
{{%- endfor -%}}
{{{{ ns.d | tojson }}}}"#
        );
        let raw = self.render_template(&template).await?;
        serde_json::from_str(&raw).map_err(|e| HaError::Parse(e.to_string()))
    }

    pub async fn lovelace_dashboards(&self) -> Result<Value, HaError> {
        self.ws_request("lovelace/dashboards/list", Value::Null)
            .await
    }

    pub async fn lovelace_config(&self, url_path: Option<&str>) -> Result<Value, HaError> {
        self.ws_request(
            "lovelace/config",
            serde_json::json!({"url_path": url_path, "force": false}),
        )
        .await
    }

    pub async fn lovelace_save_config(
        &self,
        url_path: Option<&str>,
        config: Value,
    ) -> Result<Value, HaError> {
        self.ws_request(
            "lovelace/config/save",
            serde_json::json!({"url_path": url_path, "config": config}),
        )
        .await
    }

    pub async fn lovelace_create_dashboard(&self, fields: Value) -> Result<Value, HaError> {
        self.ws_request("lovelace/dashboards/create", fields).await
    }

    async fn post_flow(&self, path: &str, body: &Value) -> Result<Value, HaError> {
        let resp = self
            .client
            .post(format!("{}{path}", self.base_url))
            .json(body)
            .send()
            .await?;
        let status = resp.status();
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            return Err(HaError::Api {
                status: status.as_u16(),
                body,
            });
        }
        Ok(resp.json().await?)
    }

    async fn abort_flow(&self, flow_id: &str) {
        if flow_id.is_empty() {
            return;
        }
        let outcome = self
            .client
            .delete(format!(
                "{}/api/config/config_entries/flow/{flow_id}",
                self.base_url
            ))
            .send()
            .await;
        if let Err(e) = outcome {
            tracing::debug!(error = %e, flow_id, "failed to abort HA config flow");
        }
    }

    /// Runs a config flow for `handler` to completion, submitting `steps` in order to each form.
    ///
    /// Returns HA's `create_entry` response. Any other outcome aborts the flow and returns an error.
    pub async fn create_config_entry(
        &self,
        handler: &str,
        steps: Vec<Value>,
    ) -> Result<Value, HaError> {
        let mut response = self
            .post_flow(
                "/api/config/config_entries/flow",
                &serde_json::json!({"handler": handler, "show_advanced_options": true}),
            )
            .await?;
        let mut steps = steps.into_iter();
        let mut submitted = 0;

        loop {
            let (flow_id, step_id, errors, data_schema) = match config_flow::classify(&response) {
                FlowState::Created => return Ok(response),
                FlowState::Aborted { reason } => {
                    return Err(HaError::Flow(format!("HA aborted the flow: {reason}")));
                }
                FlowState::Unsupported { flow_type } => {
                    if let Some(id) = response.get("flow_id").and_then(Value::as_str) {
                        self.abort_flow(id).await;
                    }
                    return Err(HaError::Flow(format!(
                        "flow returned a '{flow_type}' step, which this tool cannot drive (only form steps are supported); the flow was aborted. Response: {response}"
                    )));
                }
                FlowState::Form {
                    flow_id,
                    step_id,
                    errors,
                    data_schema,
                } => (flow_id, step_id, errors, data_schema),
            };

            if config_flow::has_errors(&errors) {
                self.abort_flow(&flow_id).await;
                return Err(HaError::Flow(format!(
                    "HA rejected step '{step_id}': {errors}"
                )));
            }
            let Some(data) = steps.next() else {
                self.abort_flow(&flow_id).await;
                return Err(HaError::Flow(format!(
                    "flow needs input for step '{step_id}' but no more step data was given; schema: {data_schema}"
                )));
            };
            if submitted >= MAX_FLOW_STEPS {
                self.abort_flow(&flow_id).await;
                return Err(HaError::Flow(format!(
                    "flow did not finish within {MAX_FLOW_STEPS} steps"
                )));
            }
            submitted += 1;

            response = match self
                .post_flow(&format!("/api/config/config_entries/flow/{flow_id}"), &data)
                .await
            {
                Ok(next) => next,
                Err(e) => {
                    self.abort_flow(&flow_id).await;
                    return Err(e);
                }
            };
        }
    }

    pub async fn entity_registry(&self) -> Result<Value, HaError> {
        self.ws_request("config/entity_registry/list", Value::Null)
            .await
    }

    pub async fn energy_prefs(&self) -> Result<Value, HaError> {
        self.ws_request("energy/get_prefs", Value::Null).await
    }

    pub async fn energy_save_device_consumption(
        &self,
        device_consumption: Vec<Value>,
    ) -> Result<Value, HaError> {
        self.ws_request(
            "energy/save_prefs",
            serde_json::json!({"device_consumption": device_consumption}),
        )
        .await
    }

    /// Adds or replaces one view by `path`, holding the config-edit lock across read and save
    /// so parallel calls from this server can't overwrite each other.
    pub async fn upsert_dashboard_view(
        &self,
        url_path: Option<&str>,
        view: Value,
    ) -> Result<ViewUpsert, HaError> {
        let _edit = self.config_edit.lock().await;
        let mut config = match self.lovelace_config(url_path).await {
            Ok(config) => config,
            Err(HaError::Ws(HaWsError::Command { code, .. }))
                if code == dashboard::CONFIG_NOT_FOUND && url_path.is_some() =>
            {
                serde_json::json!({"views": []})
            }
            Err(HaError::Ws(HaWsError::Command { code, .. }))
                if code == dashboard::CONFIG_NOT_FOUND =>
            {
                return Err(HaError::Invalid(
                    "the default dashboard is auto-generated. Saving a view would replace it with a single-view dashboard; take control with ha_dashboard.save_config and a full config instead.".to_string(),
                ));
            }
            Err(e) => return Err(e),
        };
        let outcome = dashboard::upsert_view(&mut config, view).map_err(HaError::Invalid)?;
        self.lovelace_save_config(url_path, config).await?;
        Ok(outcome)
    }

    /// Appends a device to the Energy dashboard unless present, holding the config-edit lock
    /// across read and save. Only `device_consumption` is written.
    pub async fn add_energy_device(
        &self,
        stat_consumption: &str,
        name: Option<&str>,
        included_in_stat: Option<&str>,
    ) -> Result<DeviceListUpdate, HaError> {
        let _edit = self.config_edit.lock().await;
        let prefs = match self.energy_prefs().await {
            Ok(prefs) => prefs,
            Err(HaError::Ws(HaWsError::Command { code, .. }))
                if code == energy::PREFS_NOT_FOUND =>
            {
                serde_json::json!({})
            }
            Err(e) => return Err(e),
        };
        let update = energy::add_device(&prefs, stat_consumption, name, included_in_stat)
            .map_err(HaError::Invalid)?;
        if !update.added {
            return Ok(update);
        }
        let saved = self
            .energy_save_device_consumption(update.device_consumption)
            .await?;
        let device_consumption = saved
            .get("device_consumption")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        Ok(DeviceListUpdate {
            device_consumption,
            added: true,
        })
    }

    pub async fn check_connection(&self) -> Result<(), HaError> {
        self.client
            .get(format!("{}/api/", self.base_url))
            .send()
            .await?
            .error_for_status()?;
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EntityMeta {
    pub area: Option<String>,
    pub device: Option<String>,
}

#[derive(Debug, thiserror::Error)]
pub enum HaError {
    #[error("HTTP error: {0}")]
    Http(#[from] reqwest::Error),
    #[error("parse error: {0}")]
    Parse(String),
    #[error("HA returned HTTP {status}: {body}")]
    Api { status: u16, body: String },
    #[error("{0}")]
    Invalid(String),
    #[error("config flow failed: {0}")]
    Flow(String),
    #[error(transparent)]
    Ws(#[from] HaWsError),
}
