use std::sync::Arc;

use rmcp::handler::server::wrapper::Parameters;
use rmcp::tool;
use rmcp::tool_router;
use rmcp::transport::streamable_http_server::{
    session::local::LocalSessionManager, tower::StreamableHttpServerConfig,
    tower::StreamableHttpService,
};
use schemars::JsonSchema;
use serde::Deserialize;
use tokio_util::sync::CancellationToken;

use crate::auth::AuthResolver;
use crate::auth::middleware::{AuthLayer, BackendCheckLayer};
use crate::backend_status::BackendStatus;
use crate::ha::client::HaError;
use crate::ha::{HaClient, HaWsError, config_flow, dashboard, energy};
use crate::z2m::Z2mClient;

#[derive(Clone)]
pub struct SmartHomeMcp {
    ha: Option<HaClient>,
    z2m: Option<Z2mClient>,
}

impl SmartHomeMcp {
    fn text_result(data: impl serde::Serialize) -> String {
        serde_json::to_string_pretty(&data).unwrap_or_else(|e| format!("serialization error: {e}"))
    }

    fn ha_or_err(&self) -> Result<&HaClient, String> {
        self.ha
            .as_ref()
            .ok_or_else(|| "Home Assistant backend is not configured".to_string())
    }

    fn z2m_or_err(&self) -> Result<&Z2mClient, String> {
        self.z2m
            .as_ref()
            .ok_or_else(|| "Zigbee2MQTT backend is not configured".to_string())
    }
}

// ── Tool parameter types ────────────────────────────────────────────

#[derive(Debug, Deserialize, JsonSchema)]
struct EntityIdParam {
    #[schemars(description = "Entity id, e.g. light.kitchen or sensor.temperature")]
    entity_id: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct AreaParam {
    #[schemars(description = "Area id as known in Home Assistant")]
    area: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct EntityListParam {
    #[schemars(description = "Entity domain: light, sensor, switch, binary_sensor, climate, etc.")]
    domain: String,
    #[schemars(
        description = "Filter by device_class attribute, e.g. temperature, humidity, motion"
    )]
    device_class: Option<String>,
    #[schemars(description = "Filter by state value, e.g. on, off. Omit to return all.")]
    state: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct EntitySearchParam {
    #[schemars(description = "Search term to match against entity_id and friendly_name")]
    query: String,
    #[schemars(description = "Optionally restrict to a domain (light, sensor, etc.)")]
    domain: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct BrightnessParam {
    #[schemars(description = "The light entity id")]
    entity_id: String,
    #[schemars(description = "Brightness level 0-255")]
    brightness: u8,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct TodoGetParam {
    #[schemars(description = "Todo list entity id, e.g. todo.shopping_list")]
    entity_id: String,
    #[schemars(description = "Filter by status: needs_action or completed. Omit for all.")]
    status: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct TodoAddParam {
    #[schemars(description = "Todo list entity id, e.g. todo.shopping_list")]
    entity_id: String,
    #[schemars(description = "The item text to add")]
    item: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct TodoUpdateParam {
    #[schemars(description = "Todo list entity id")]
    entity_id: String,
    #[schemars(description = "Current item text (must match exactly)")]
    item: String,
    #[schemars(description = "New text for the item")]
    rename: Option<String>,
    #[schemars(description = "New status: needs_action or completed")]
    status: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct TodoRemoveParam {
    #[schemars(description = "Todo list entity id")]
    entity_id: String,
    #[schemars(description = "The item text to remove (must match exactly)")]
    item: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct Z2mDeviceNameParam {
    #[schemars(description = "Zigbee device friendly name")]
    device: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct Z2mDeviceSetParam {
    #[schemars(description = "Zigbee device friendly name")]
    device: String,
    #[schemars(
        description = "JSON payload with device attributes to set (e.g. {\"state\": \"ON\", \"brightness\": 200})"
    )]
    payload: serde_json::Value,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct Z2mDeviceRenameParam {
    #[schemars(description = "Current device friendly name")]
    from: String,
    #[schemars(description = "New device friendly name")]
    to: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct Z2mGroupAddParam {
    #[schemars(description = "Group friendly name")]
    friendly_name: String,
    #[schemars(description = "Optional group ID")]
    id: Option<u32>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct Z2mPermitJoinParam {
    #[schemars(description = "Enable or disable permit join")]
    value: bool,
    #[schemars(description = "Optional: only permit join for a specific device")]
    device: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct ServiceCallParam {
    #[schemars(description = "Service domain, e.g. switch, climate")]
    domain: String,
    #[schemars(description = "Service name, e.g. turn_on, set_temperature")]
    service: String,
    #[schemars(description = "Service data payload")]
    data: Option<serde_json::Value>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct DashboardUrlPathParam {
    #[schemars(
        description = "Dashboard url_path, e.g. energy-plugs. Omit for the default dashboard."
    )]
    url_path: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct DashboardCreateParam {
    #[schemars(
        description = "URL slug for the new dashboard. Must be lowercase and contain a hyphen, e.g. energy-plugs."
    )]
    url_path: String,
    #[schemars(description = "Title shown in the sidebar")]
    title: String,
    #[schemars(description = "Optional icon, e.g. mdi:flash")]
    icon: Option<String>,
    #[schemars(description = "Show in the sidebar (default true)")]
    show_in_sidebar: Option<bool>,
    #[schemars(description = "Only admins can see it (default false)")]
    require_admin: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct DashboardSaveParam {
    #[schemars(description = "Dashboard url_path. Omit for the default dashboard.")]
    url_path: Option<String>,
    #[schemars(
        description = "Complete dashboard config ({\"views\": [...]}). Replaces the whole dashboard."
    )]
    config: serde_json::Value,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct DashboardViewParam {
    #[schemars(description = "Dashboard url_path. Omit for the default dashboard.")]
    url_path: Option<String>,
    #[schemars(
        description = "One view object with a string 'path'. Replaces the view with the same path or is appended."
    )]
    view: serde_json::Value,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct HelperCreateParam {
    #[schemars(
        description = "Integration domain that owns the config flow, e.g. utility_meter, template, derivative, counter"
    )]
    handler: String,
    #[schemars(
        description = "Fields for the first form step, e.g. for utility_meter: {\"name\": \"Plug daily\", \"source\": \"sensor.plug_energy\", \"cycle\": \"daily\", \"offset\": 0, \"tariffs\": [], \"net_consumption\": false, \"delta_values\": false, \"periodically_resetting\": true, \"always_available\": false}"
    )]
    data: serde_json::Value,
    #[schemars(
        description = "Fields for any later form steps, in order. Omit for single-step helpers."
    )]
    next_steps: Option<Vec<serde_json::Value>>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct EnergyAddDeviceParam {
    #[schemars(
        description = "Statistic id of the device's energy sensor (kWh, total_increasing), e.g. sensor.plug_energy"
    )]
    stat_consumption: String,
    #[schemars(description = "Optional display name in the Energy dashboard")]
    name: Option<String>,
    #[schemars(
        description = "Optional statistic id of an upstream device this one is metered under"
    )]
    included_in_stat: Option<String>,
}

// ── State summarization ─────────────────────────────────────────────

const USEFUL_ATTRIBUTES: &[&str] = &[
    "brightness",
    "color_temp",
    "rgb_color",
    "unit_of_measurement",
    "device_class",
    "current_temperature",
    "temperature",
    "hvac_action",
];

fn summarize_state(entity: &crate::ha::client::HaEntityState) -> serde_json::Value {
    let mut result = serde_json::json!({
        "entity_id": entity.entity_id,
        "state": entity.state,
        "friendly_name": entity.attributes.get("friendly_name")
            .unwrap_or(&serde_json::Value::String(entity.entity_id.clone())),
    });
    let obj = result.as_object_mut().unwrap();
    for key in USEFUL_ATTRIBUTES {
        if let Some(val) = entity.attributes.get(*key) {
            obj.insert((*key).to_string(), val.clone());
        }
    }
    result
}

const ENTITY_LOOKUP_ATTEMPTS: usize = 10;
const ENTITY_LOOKUP_DELAY: std::time::Duration = std::time::Duration::from_millis(300);

async fn lookup_entry_entities(ha: &HaClient, entry_id: &str) -> Result<Vec<String>, HaError> {
    let mut ids = Vec::new();
    for _ in 0..ENTITY_LOOKUP_ATTEMPTS {
        let registry = ha.entity_registry().await?;
        ids = config_flow::entities_for_entry(&registry, entry_id);
        if !ids.is_empty() {
            break;
        }
        tokio::time::sleep(ENTITY_LOOKUP_DELAY).await;
    }
    Ok(ids)
}

// ── Tool implementations ────────────────────────────────────────────

#[tool_router(server_handler)]
impl SmartHomeMcp {
    // ── Entity state queries ────────────────────────────────────────

    #[tool(
        name = "ha_entity.get_state",
        description = "Get the current state and attributes of any entity"
    )]
    async fn ha_entity_get_state(&self, Parameters(p): Parameters<EntityIdParam>) -> String {
        let ha = match self.ha_or_err() {
            Ok(h) => h,
            Err(e) => return e,
        };
        match ha.get_state(&p.entity_id).await {
            Ok(state) => Self::text_result(summarize_state(&state)),
            Err(e) => format!("error: {e}"),
        }
    }

    #[tool(
        name = "ha_entity.list",
        description = "List all entities for a domain (e.g. light, sensor, switch, climate) with their current states. Optionally filter by device_class or state."
    )]
    async fn ha_entity_list(&self, Parameters(p): Parameters<EntityListParam>) -> String {
        let ha = match self.ha_or_err() {
            Ok(h) => h,
            Err(e) => return e,
        };
        match ha.get_states_by_domain(&p.domain).await {
            Ok(mut entities) => {
                if let Some(ref dc) = p.device_class {
                    entities.retain(|e| {
                        e.attributes.get("device_class").and_then(|v| v.as_str()) == Some(dc)
                    });
                }
                if let Some(ref state) = p.state {
                    entities.retain(|e| e.state == *state);
                }
                let ids: Vec<String> = entities.iter().map(|e| e.entity_id.clone()).collect();
                let meta_map = ha.get_entity_meta_map(&ids).await.unwrap_or_default();
                let result: Vec<serde_json::Value> = entities
                    .iter()
                    .map(|e| {
                        let mut s = summarize_state(e);
                        let obj = s.as_object_mut().unwrap();
                        if let Some(meta) = meta_map.get(&e.entity_id) {
                            obj.insert("area".to_string(), serde_json::json!(meta.area));
                            obj.insert("device".to_string(), serde_json::json!(meta.device));
                        }
                        s
                    })
                    .collect();
                Self::text_result(result)
            }
            Err(e) => format!("error: {e}"),
        }
    }

    #[tool(
        name = "ha_entity.search",
        description = "Search entities by keyword across entity IDs and friendly names. Returns matching entities with their current states."
    )]
    async fn ha_entity_search(&self, Parameters(p): Parameters<EntitySearchParam>) -> String {
        let ha = match self.ha_or_err() {
            Ok(h) => h,
            Err(e) => return e,
        };
        let states_result = match p.domain {
            Some(ref d) => ha.get_states_by_domain(d).await,
            None => ha.get_states().await,
        };
        match states_result {
            Ok(states) => {
                let q = p.query.to_lowercase();
                let matches: Vec<_> = states
                    .iter()
                    .filter(|e| {
                        let name = e
                            .attributes
                            .get("friendly_name")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_lowercase();
                        e.entity_id.to_lowercase().contains(&q) || name.contains(&q)
                    })
                    .collect();
                let ids: Vec<String> = matches.iter().map(|e| e.entity_id.clone()).collect();
                let meta_map = ha.get_entity_meta_map(&ids).await.unwrap_or_default();
                let result: Vec<serde_json::Value> = matches
                    .iter()
                    .map(|e| {
                        let mut s = summarize_state(e);
                        let obj = s.as_object_mut().unwrap();
                        if let Some(meta) = meta_map.get(&e.entity_id) {
                            obj.insert("area".to_string(), serde_json::json!(meta.area));
                            obj.insert("device".to_string(), serde_json::json!(meta.device));
                        }
                        s
                    })
                    .collect();
                Self::text_result(result)
            }
            Err(e) => format!("error: {e}"),
        }
    }

    // ── Area queries ────────────────────────────────────────────────

    #[tool(
        name = "ha_area.list",
        description = "List all areas configured in Home Assistant"
    )]
    async fn ha_area_list(&self) -> String {
        let ha = match self.ha_or_err() {
            Ok(h) => h,
            Err(e) => return e,
        };
        match ha.get_areas().await {
            Ok(area_ids) => {
                let mut areas = Vec::new();
                for id in &area_ids {
                    let name = ha.get_area_name(id).await.unwrap_or_else(|_| id.clone());
                    areas.push(serde_json::json!({"id": id, "name": name}));
                }
                Self::text_result(areas)
            }
            Err(e) => format!("error: {e}"),
        }
    }

    #[tool(
        name = "ha_area.get_status",
        description = "Get the state of all entities in an area"
    )]
    async fn ha_area_get_status(&self, Parameters(p): Parameters<AreaParam>) -> String {
        let ha = match self.ha_or_err() {
            Ok(h) => h,
            Err(e) => return e,
        };
        match ha.get_entities_in_area(&p.area).await {
            Ok(entity_ids) => {
                let mut states = Vec::new();
                for id in &entity_ids {
                    match ha.get_state(id).await {
                        Ok(s) => states.push(summarize_state(&s)),
                        Err(e) => states
                            .push(serde_json::json!({"entity_id": id, "error": e.to_string()})),
                    }
                }
                Self::text_result(serde_json::json!({"area": p.area, "entities": states}))
            }
            Err(e) => format!("error: {e}"),
        }
    }

    // ── Todo read ───────────────────────────────────────────────────

    #[tool(
        name = "ha_todo.get_items",
        description = "Get items from a Home Assistant todo list. Use ha_entity.list with domain 'todo' to discover available lists first."
    )]
    async fn ha_todo_get_items(&self, Parameters(p): Parameters<TodoGetParam>) -> String {
        let ha = match self.ha_or_err() {
            Ok(h) => h,
            Err(e) => return e,
        };
        let mut data = serde_json::json!({"entity_id": p.entity_id});
        if let Some(status) = p.status {
            data["status"] = serde_json::Value::String(status);
        }
        match ha
            .call_service_with_response("todo", "get_items", data)
            .await
        {
            Ok(result) => Self::text_result(result),
            Err(e) => format!("error: {e}"),
        }
    }

    // ── Light controls ──────────────────────────────────────────────

    #[tool(name = "ha_light.turn_on", description = "Turn on a light entity")]
    async fn ha_light_turn_on(&self, Parameters(p): Parameters<EntityIdParam>) -> String {
        let ha = match self.ha_or_err() {
            Ok(h) => h,
            Err(e) => return e,
        };
        match ha
            .call_service(
                "light",
                "turn_on",
                serde_json::json!({"entity_id": p.entity_id}),
            )
            .await
        {
            Ok(result) => Self::text_result(result.iter().map(summarize_state).collect::<Vec<_>>()),
            Err(e) => format!("error: {e}"),
        }
    }

    #[tool(name = "ha_light.turn_off", description = "Turn off a light entity")]
    async fn ha_light_turn_off(&self, Parameters(p): Parameters<EntityIdParam>) -> String {
        let ha = match self.ha_or_err() {
            Ok(h) => h,
            Err(e) => return e,
        };
        match ha
            .call_service(
                "light",
                "turn_off",
                serde_json::json!({"entity_id": p.entity_id}),
            )
            .await
        {
            Ok(result) => Self::text_result(result.iter().map(summarize_state).collect::<Vec<_>>()),
            Err(e) => format!("error: {e}"),
        }
    }

    #[tool(
        name = "ha_light.set_brightness",
        description = "Set the brightness of a light (0-255)"
    )]
    async fn ha_light_set_brightness(&self, Parameters(p): Parameters<BrightnessParam>) -> String {
        let ha = match self.ha_or_err() {
            Ok(h) => h,
            Err(e) => return e,
        };
        match ha
            .call_service(
                "light",
                "turn_on",
                serde_json::json!({"entity_id": p.entity_id, "brightness": p.brightness}),
            )
            .await
        {
            Ok(result) => Self::text_result(result.iter().map(summarize_state).collect::<Vec<_>>()),
            Err(e) => format!("error: {e}"),
        }
    }

    #[tool(
        name = "ha_light.turn_on_in_area",
        description = "Turn on all lights in a named area (e.g. kitchen, living_room)"
    )]
    async fn ha_light_turn_on_in_area(&self, Parameters(p): Parameters<AreaParam>) -> String {
        let ha = match self.ha_or_err() {
            Ok(h) => h,
            Err(e) => return e,
        };
        match ha.get_entities_in_area(&p.area).await {
            Ok(entities) => {
                let lights: Vec<_> = entities
                    .into_iter()
                    .filter(|e| e.starts_with("light."))
                    .collect();
                if lights.is_empty() {
                    return Self::text_result(
                        serde_json::json!({"message": format!("No lights found in area '{}'", p.area)}),
                    );
                }
                match ha
                    .call_service("light", "turn_on", serde_json::json!({"entity_id": lights}))
                    .await
                {
                    Ok(result) => {
                        Self::text_result(result.iter().map(summarize_state).collect::<Vec<_>>())
                    }
                    Err(e) => format!("error: {e}"),
                }
            }
            Err(e) => format!("error: {e}"),
        }
    }

    #[tool(
        name = "ha_light.turn_off_in_area",
        description = "Turn off all lights in a named area"
    )]
    async fn ha_light_turn_off_in_area(&self, Parameters(p): Parameters<AreaParam>) -> String {
        let ha = match self.ha_or_err() {
            Ok(h) => h,
            Err(e) => return e,
        };
        match ha.get_entities_in_area(&p.area).await {
            Ok(entities) => {
                let lights: Vec<_> = entities
                    .into_iter()
                    .filter(|e| e.starts_with("light."))
                    .collect();
                if lights.is_empty() {
                    return Self::text_result(
                        serde_json::json!({"message": format!("No lights found in area '{}'", p.area)}),
                    );
                }
                match ha
                    .call_service(
                        "light",
                        "turn_off",
                        serde_json::json!({"entity_id": lights}),
                    )
                    .await
                {
                    Ok(result) => {
                        Self::text_result(result.iter().map(summarize_state).collect::<Vec<_>>())
                    }
                    Err(e) => format!("error: {e}"),
                }
            }
            Err(e) => format!("error: {e}"),
        }
    }

    // ── Todo write ──────────────────────────────────────────────────

    #[tool(
        name = "ha_todo.add_item",
        description = "Add an item to a Home Assistant todo list"
    )]
    async fn ha_todo_add_item(&self, Parameters(p): Parameters<TodoAddParam>) -> String {
        let ha = match self.ha_or_err() {
            Ok(h) => h,
            Err(e) => return e,
        };
        match ha
            .call_service(
                "todo",
                "add_item",
                serde_json::json!({"entity_id": p.entity_id, "item": p.item}),
            )
            .await
        {
            Ok(result) => Self::text_result(
                serde_json::json!({"added": p.item, "list": p.entity_id, "state": result}),
            ),
            Err(e) => format!("error: {e}"),
        }
    }

    #[tool(
        name = "ha_todo.update_item",
        description = "Update a todo item's text or status (mark as completed/needs_action). Use ha_todo.get_items first to find the item name."
    )]
    async fn ha_todo_update_item(&self, Parameters(p): Parameters<TodoUpdateParam>) -> String {
        let ha = match self.ha_or_err() {
            Ok(h) => h,
            Err(e) => return e,
        };
        let mut data = serde_json::json!({"entity_id": p.entity_id, "item": p.item});
        if let Some(rename) = &p.rename {
            data["rename"] = serde_json::Value::String(rename.clone());
        }
        if let Some(status) = &p.status {
            data["status"] = serde_json::Value::String(status.clone());
        }
        match ha.call_service("todo", "update_item", data).await {
            Ok(result) => Self::text_result(
                serde_json::json!({"updated": p.item, "list": p.entity_id, "state": result}),
            ),
            Err(e) => format!("error: {e}"),
        }
    }

    #[tool(
        name = "ha_todo.remove_item",
        description = "Remove an item from a Home Assistant todo list"
    )]
    async fn ha_todo_remove_item(&self, Parameters(p): Parameters<TodoRemoveParam>) -> String {
        let ha = match self.ha_or_err() {
            Ok(h) => h,
            Err(e) => return e,
        };
        match ha
            .call_service(
                "todo",
                "remove_item",
                serde_json::json!({"entity_id": p.entity_id, "item": p.item}),
            )
            .await
        {
            Ok(result) => Self::text_result(
                serde_json::json!({"removed": p.item, "list": p.entity_id, "state": result}),
            ),
            Err(e) => format!("error: {e}"),
        }
    }

    // ── Generic service call ────────────────────────────────────────

    #[tool(
        name = "ha_service.call",
        description = "Call any Home Assistant service (escape hatch for anything not covered by other tools)"
    )]
    async fn ha_service_call(&self, Parameters(p): Parameters<ServiceCallParam>) -> String {
        let ha = match self.ha_or_err() {
            Ok(h) => h,
            Err(e) => return e,
        };
        let data = p.data.unwrap_or(serde_json::json!({}));
        match ha.call_service(&p.domain, &p.service, data).await {
            Ok(result) => Self::text_result(result),
            Err(e) => format!("error: {e}"),
        }
    }

    // ── Dashboards ──────────────────────────────────────────────────

    #[tool(
        name = "ha_dashboard.list",
        description = "List Lovelace dashboards (the default dashboard is not included; its url_path is omitted)"
    )]
    async fn ha_dashboard_list(&self) -> String {
        let ha = match self.ha_or_err() {
            Ok(h) => h,
            Err(e) => return e,
        };
        match ha.lovelace_dashboards().await {
            Ok(result) => Self::text_result(result),
            Err(e) => format!("error: {e}"),
        }
    }

    #[tool(
        name = "ha_dashboard.get_config",
        description = "Get a dashboard's Lovelace config. Omit url_path for the default dashboard."
    )]
    async fn ha_dashboard_get_config(
        &self,
        Parameters(p): Parameters<DashboardUrlPathParam>,
    ) -> String {
        let ha = match self.ha_or_err() {
            Ok(h) => h,
            Err(e) => return e,
        };
        match ha.lovelace_config(p.url_path.as_deref()).await {
            Ok(result) => Self::text_result(result),
            Err(e) => format!("error: {e}"),
        }
    }

    #[tool(
        name = "ha_dashboard.create",
        description = "Create a new storage-mode dashboard. url_path must be a lowercase slug containing a hyphen."
    )]
    async fn ha_dashboard_create(&self, Parameters(p): Parameters<DashboardCreateParam>) -> String {
        let ha = match self.ha_or_err() {
            Ok(h) => h,
            Err(e) => return e,
        };
        if let Err(e) = dashboard::validate_url_path(&p.url_path) {
            return format!("error: {e}");
        }
        let mut fields = serde_json::json!({
            "url_path": p.url_path,
            "title": p.title,
            "mode": "storage",
            "show_in_sidebar": p.show_in_sidebar.unwrap_or(true),
            "require_admin": p.require_admin.unwrap_or(false),
        });
        if let Some(icon) = p.icon {
            fields["icon"] = serde_json::Value::String(icon);
        }
        match ha.lovelace_create_dashboard(fields).await {
            Ok(result) => Self::text_result(result),
            Err(e) => format!("error: {e}"),
        }
    }

    #[tool(
        name = "ha_dashboard.save_config",
        description = "Replace a dashboard's whole Lovelace config. Read it with ha_dashboard.get_config first; to change one view use ha_dashboard.upsert_view."
    )]
    async fn ha_dashboard_save_config(
        &self,
        Parameters(p): Parameters<DashboardSaveParam>,
    ) -> String {
        let ha = match self.ha_or_err() {
            Ok(h) => h,
            Err(e) => return e,
        };
        if !p.config.is_object() {
            return "error: config must be a JSON object".to_string();
        }
        match ha
            .lovelace_save_config(p.url_path.as_deref(), p.config)
            .await
        {
            Ok(_) => Self::text_result(serde_json::json!({
                "saved": p.url_path.as_deref().unwrap_or("default dashboard"),
            })),
            Err(e) => format!("error: {e}"),
        }
    }

    #[tool(
        name = "ha_dashboard.upsert_view",
        description = "Add a view to a dashboard, or replace the view with the same path, keeping every other view. Works on a freshly created empty dashboard."
    )]
    async fn ha_dashboard_upsert_view(
        &self,
        Parameters(p): Parameters<DashboardViewParam>,
    ) -> String {
        let ha = match self.ha_or_err() {
            Ok(h) => h,
            Err(e) => return e,
        };
        let url_path = p.url_path.as_deref();
        let mut config = match ha.lovelace_config(url_path).await {
            Ok(config) => config,
            Err(HaError::Ws(HaWsError::Command { code, .. }))
                if code == dashboard::CONFIG_NOT_FOUND && url_path.is_some() =>
            {
                serde_json::json!({"views": []})
            }
            Err(HaError::Ws(HaWsError::Command { code, .. }))
                if code == dashboard::CONFIG_NOT_FOUND =>
            {
                return "error: the default dashboard is auto-generated. Saving a view would replace it with a single-view dashboard; take control with ha_dashboard.save_config and a full config instead.".to_string();
            }
            Err(e) => return format!("error: {e}"),
        };
        let outcome = match dashboard::upsert_view(&mut config, p.view) {
            Ok(outcome) => outcome,
            Err(e) => return format!("error: {e}"),
        };
        match ha.lovelace_save_config(url_path, config).await {
            Ok(_) => Self::text_result(serde_json::json!({
                "dashboard": url_path.unwrap_or("default dashboard"),
                "view": outcome,
            })),
            Err(e) => format!("error: {e}"),
        }
    }

    // ── Helpers ─────────────────────────────────────────────────────

    #[tool(
        name = "ha_helper.create",
        description = "Create a helper (config entry) through its config flow, e.g. utility_meter. Returns the created entry and its entity ids. If the flow needs more input, the error includes the form schema."
    )]
    async fn ha_helper_create(&self, Parameters(p): Parameters<HelperCreateParam>) -> String {
        let ha = match self.ha_or_err() {
            Ok(h) => h,
            Err(e) => return e,
        };
        if !p.data.is_object() {
            return "error: data must be a JSON object of form fields".to_string();
        }
        let mut steps = vec![p.data];
        steps.extend(p.next_steps.unwrap_or_default());
        if steps.iter().any(|s| !s.is_object()) {
            return "error: every entry in next_steps must be a JSON object".to_string();
        }
        let created = match ha.create_config_entry(&p.handler, steps).await {
            Ok(created) => created,
            Err(e) => return format!("error: {e}"),
        };
        let entry = created
            .get("result")
            .cloned()
            .unwrap_or(serde_json::Value::Null);
        let mut out = serde_json::json!({
            "title": created.get("title"),
            "entry": entry,
        });
        if let Some(entry_id) = entry.get("entry_id").and_then(serde_json::Value::as_str) {
            match lookup_entry_entities(ha, entry_id).await {
                Ok(ids) => out["entity_ids"] = serde_json::json!(ids),
                Err(e) => out["entity_ids_error"] = serde_json::json!(e.to_string()),
            }
        }
        Self::text_result(out)
    }

    // ── Energy ──────────────────────────────────────────────────────

    #[tool(
        name = "ha_energy.get_prefs",
        description = "Get Energy dashboard preferences: energy sources and individual devices"
    )]
    async fn ha_energy_get_prefs(&self) -> String {
        let ha = match self.ha_or_err() {
            Ok(h) => h,
            Err(e) => return e,
        };
        match ha.energy_prefs().await {
            Ok(prefs) => Self::text_result(prefs),
            Err(HaError::Ws(HaWsError::Command { code, .. }))
                if code == energy::PREFS_NOT_FOUND =>
            {
                Self::text_result(serde_json::json!({
                    "message": "Energy dashboard has not been configured yet",
                }))
            }
            Err(e) => format!("error: {e}"),
        }
    }

    #[tool(
        name = "ha_energy.add_device",
        description = "Add a device to the Energy dashboard's individual devices. Does nothing if a device with the same stat_consumption is already there; never changes energy sources or other devices."
    )]
    async fn ha_energy_add_device(
        &self,
        Parameters(p): Parameters<EnergyAddDeviceParam>,
    ) -> String {
        let ha = match self.ha_or_err() {
            Ok(h) => h,
            Err(e) => return e,
        };
        let prefs = match ha.energy_prefs().await {
            Ok(prefs) => prefs,
            Err(HaError::Ws(HaWsError::Command { code, .. }))
                if code == energy::PREFS_NOT_FOUND =>
            {
                serde_json::json!({})
            }
            Err(e) => return format!("error: {e}"),
        };
        let update = match energy::add_device(
            &prefs,
            &p.stat_consumption,
            p.name.as_deref(),
            p.included_in_stat.as_deref(),
        ) {
            Ok(update) => update,
            Err(e) => return format!("error: {e}"),
        };
        if !update.added {
            return Self::text_result(serde_json::json!({
                "added": false,
                "message": format!("{} is already an individual device", p.stat_consumption),
                "device_consumption": update.device_consumption,
            }));
        }
        match ha
            .energy_save_device_consumption(update.device_consumption)
            .await
        {
            Ok(saved) => Self::text_result(serde_json::json!({
                "added": true,
                "device_consumption": saved.get("device_consumption"),
            })),
            Err(e) => format!("error: {e}"),
        }
    }

    // ── Z2M read tools ──────────────────────────────────────────────

    #[tool(
        name = "z2m_device.list",
        description = "List all Zigbee devices with their exposed features"
    )]
    async fn z2m_device_list(&self) -> String {
        let z2m = match self.z2m_or_err() {
            Ok(z) => z,
            Err(e) => return e,
        };
        let devices = z2m.get_devices().await;
        let result: Vec<serde_json::Value> = devices
            .iter()
            .map(|d| {
                let mut v = serde_json::json!({
                    "friendly_name": d.friendly_name,
                    "ieee_address": d.ieee_address,
                    "type": d.device_type,
                });
                if let Some(ref def) = d.definition {
                    v["model"] = serde_json::json!(def.model);
                    v["vendor"] = serde_json::json!(def.vendor);
                    v["description"] = serde_json::json!(def.description);
                    v["exposes"] = serde_json::json!(def.exposes);
                }
                v
            })
            .collect();
        Self::text_result(result)
    }

    #[tool(
        name = "z2m_device.get_state",
        description = "Get current state of a Zigbee device (includes availability)"
    )]
    async fn z2m_device_get_state(&self, Parameters(p): Parameters<Z2mDeviceNameParam>) -> String {
        let z2m = match self.z2m_or_err() {
            Ok(z) => z,
            Err(e) => return e,
        };
        let state = z2m.get_device_state(&p.device).await;
        let availability = z2m.get_device_availability(&p.device).await;
        Self::text_result(serde_json::json!({
            "device": p.device,
            "state": state,
            "available": availability,
        }))
    }

    #[tool(name = "z2m_group.list", description = "List all Zigbee2MQTT groups")]
    async fn z2m_group_list(&self) -> String {
        let z2m = match self.z2m_or_err() {
            Ok(z) => z,
            Err(e) => return e,
        };
        Self::text_result(z2m.get_groups().await)
    }

    #[tool(
        name = "z2m_bridge.info",
        description = "Get Zigbee2MQTT bridge info (coordinator, version, network)"
    )]
    async fn z2m_bridge_info(&self) -> String {
        let z2m = match self.z2m_or_err() {
            Ok(z) => z,
            Err(e) => return e,
        };
        match z2m.get_bridge_info().await {
            Some(info) => Self::text_result(info),
            None => {
                Self::text_result(serde_json::json!({"message": "bridge info not yet available"}))
            }
        }
    }

    // ── Z2M control tools ───────────────────────────────────────────

    #[tool(
        name = "z2m_device.set",
        description = "Set Zigbee device state. Payload is validated against the device's exposes definition."
    )]
    async fn z2m_device_set(&self, Parameters(p): Parameters<Z2mDeviceSetParam>) -> String {
        let z2m = match self.z2m_or_err() {
            Ok(z) => z,
            Err(e) => return e,
        };

        let devices = z2m.get_devices().await;
        if let Some(exposes) = z2m.find_device_exposes(&devices, &p.device)
            && let Err(errors) = z2m.validate_payload(&exposes, &p.payload)
        {
            return Self::text_result(serde_json::json!({
                "error": "payload validation failed",
                "errors": errors,
            }));
        }

        let availability = z2m.get_device_availability(&p.device).await;
        match z2m.set_device_state(&p.device, p.payload).await {
            Ok(()) => {
                let mut result = serde_json::json!({"device": p.device, "status": "sent"});
                if availability == Some(false) {
                    result["warning"] =
                        serde_json::json!("device is currently unavailable; command queued");
                }
                Self::text_result(result)
            }
            Err(e) => format!("error: {e}"),
        }
    }

    #[tool(name = "z2m_device.rename", description = "Rename a Zigbee device")]
    async fn z2m_device_rename(&self, Parameters(p): Parameters<Z2mDeviceRenameParam>) -> String {
        let z2m = match self.z2m_or_err() {
            Ok(z) => z,
            Err(e) => return e,
        };
        match z2m
            .bridge_request(
                "device/rename",
                serde_json::json!({"from": p.from, "to": p.to}),
            )
            .await
        {
            Ok(resp) => Self::text_result(resp),
            Err(e) => format!("error: {e}"),
        }
    }

    #[tool(name = "z2m_group.add", description = "Create a Zigbee2MQTT group")]
    async fn z2m_group_add(&self, Parameters(p): Parameters<Z2mGroupAddParam>) -> String {
        let z2m = match self.z2m_or_err() {
            Ok(z) => z,
            Err(e) => return e,
        };
        let mut data = serde_json::json!({"friendly_name": p.friendly_name});
        if let Some(id) = p.id {
            data["id"] = serde_json::json!(id);
        }
        match z2m.bridge_request("group/add", data).await {
            Ok(resp) => Self::text_result(resp),
            Err(e) => format!("error: {e}"),
        }
    }

    #[tool(
        name = "z2m_bridge.permit_join",
        description = "Enable or disable Zigbee permit join"
    )]
    async fn z2m_bridge_permit_join(
        &self,
        Parameters(p): Parameters<Z2mPermitJoinParam>,
    ) -> String {
        let z2m = match self.z2m_or_err() {
            Ok(z) => z,
            Err(e) => return e,
        };
        let mut data = serde_json::json!({"value": p.value});
        if let Some(device) = p.device {
            data["device"] = serde_json::json!(device);
        }
        match z2m.bridge_request("permit_join", data).await {
            Ok(resp) => Self::text_result(resp),
            Err(e) => format!("error: {e}"),
        }
    }

    #[tool(
        name = "z2m_bridge.networkmap",
        description = "Request Zigbee network map"
    )]
    async fn z2m_bridge_networkmap(&self) -> String {
        let z2m = match self.z2m_or_err() {
            Ok(z) => z,
            Err(e) => return e,
        };
        match z2m
            .bridge_request(
                "networkmap",
                serde_json::json!({"type": "raw", "routes": false}),
            )
            .await
        {
            Ok(resp) => Self::text_result(resp),
            Err(e) => format!("error: {e}"),
        }
    }
}

pub fn create_router() -> axum::Router {
    create_mcp_router(None, None, None)
}

pub fn create_mcp_router(
    ha: Option<HaClient>,
    z2m: Option<Z2mClient>,
    auth: Option<AuthResolver>,
) -> axum::Router {
    let ct = CancellationToken::new();
    let config = StreamableHttpServerConfig::default().with_cancellation_token(ct);
    let session_manager = Arc::new(LocalSessionManager::default());

    let backend_status = BackendStatus::new(ha.clone(), z2m.clone());
    let health_status = backend_status.clone();

    let service = StreamableHttpService::new(
        move || {
            Ok(SmartHomeMcp {
                ha: ha.clone(),
                z2m: z2m.clone(),
            })
        },
        session_manager,
        config,
    );

    let router = match auth {
        Some(resolver) => {
            let layer = AuthLayer::new(resolver).with_backend_status(backend_status);
            let layered = tower::ServiceBuilder::new().layer(layer).service(service);
            axum::Router::new().nest_service("/mcp", layered)
        }
        None => {
            let layered = tower::ServiceBuilder::new()
                .layer(BackendCheckLayer::new(backend_status))
                .service(service);
            axum::Router::new().nest_service("/mcp", layered)
        }
    };

    router.route(
        "/health",
        axum::routing::get(move || health_handler(health_status.clone())),
    )
}

async fn health_handler(status: BackendStatus) -> axum::Json<serde_json::Value> {
    let mut backends = serde_json::Map::new();
    let mut all_ok = true;
    let mut any_configured = false;

    if status.ha_configured() {
        any_configured = true;
        let websocket = match status.ha_ws_available() {
            Some(true) => serde_json::json!({"status": "ok"}),
            _ => serde_json::json!({
                "status": "unavailable",
                "error": status.ha_ws_error().unwrap_or_else(|| "not connected".to_string()),
            }),
        };
        if status.ha_available() == Some(true) {
            backends.insert(
                "ha".to_string(),
                serde_json::json!({"status": "ok", "websocket": websocket}),
            );
        } else {
            all_ok = false;
            backends.insert(
                "ha".to_string(),
                serde_json::json!({
                    "status": "unavailable",
                    "error": "HA REST API unreachable",
                    "websocket": websocket,
                }),
            );
        }
    }

    if status.z2m_configured() {
        any_configured = true;
        if status.z2m_available().await == Some(true) {
            backends.insert("z2m".to_string(), serde_json::json!({"status": "ok"}));
        } else {
            all_ok = false;
            backends.insert(
                "z2m".to_string(),
                serde_json::json!({"status": "unavailable", "error": "MQTT not connected"}),
            );
        }
    }

    let status_str = if !any_configured || all_ok {
        "ok"
    } else if backends
        .values()
        .all(|v| v.get("status").and_then(|s| s.as_str()) == Some("unavailable"))
    {
        "unavailable"
    } else {
        "degraded"
    };

    axum::Json(serde_json::json!({
        "status": status_str,
        "backends": backends,
    }))
}
