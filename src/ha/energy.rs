use serde_json::{Map, Value};

/// HA's error code from `energy/get_prefs` before the Energy dashboard was ever saved.
pub const PREFS_NOT_FOUND: &str = "not_found";

#[derive(Debug, Clone, PartialEq)]
pub struct DeviceListUpdate {
    pub device_consumption: Vec<Value>,
    pub added: bool,
}

/// Returns `device_consumption` from `prefs` with a device for `stat_consumption` appended,
/// unless one is already there. Existing entries are returned untouched and in order.
pub fn add_device(
    prefs: &Value,
    stat_consumption: &str,
    name: Option<&str>,
    included_in_stat: Option<&str>,
) -> Result<DeviceListUpdate, String> {
    if stat_consumption.trim().is_empty() {
        return Err("stat_consumption must not be empty".to_string());
    }
    let mut devices = match prefs.get("device_consumption") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(devices)) => devices.clone(),
        Some(_) => return Err("energy prefs 'device_consumption' is not an array".to_string()),
    };
    let present = devices
        .iter()
        .any(|d| d.get("stat_consumption").and_then(Value::as_str) == Some(stat_consumption));
    if present {
        return Ok(DeviceListUpdate {
            device_consumption: devices,
            added: false,
        });
    }

    let mut device = Map::new();
    device.insert(
        "stat_consumption".to_string(),
        Value::String(stat_consumption.to_string()),
    );
    if let Some(name) = name {
        device.insert("name".to_string(), Value::String(name.to_string()));
    }
    if let Some(parent) = included_in_stat {
        device.insert(
            "included_in_stat".to_string(),
            Value::String(parent.to_string()),
        );
    }
    devices.push(Value::Object(device));
    Ok(DeviceListUpdate {
        device_consumption: devices,
        added: true,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn prefs() -> Value {
        json!({
            "energy_sources": [{"type": "grid", "flow_from": [{"stat_energy_from": "sensor.grid_in"}]}],
            "device_consumption": [
                {"stat_consumption": "sensor.fridge_energy", "name": "Fridge"},
                {"stat_consumption": "sensor.tv_energy", "included_in_stat": "sensor.living_energy"},
            ],
            "device_consumption_water": [{"stat_consumption": "sensor.shower"}],
        })
    }

    #[test]
    fn appends_new_device_after_existing_ones() {
        let update = add_device(&prefs(), "sensor.plug_energy", Some("Plug"), None);
        let Ok(update) = update else {
            panic!("{update:?}");
        };
        assert!(update.added);
        assert_eq!(
            update.device_consumption,
            vec![
                json!({"stat_consumption": "sensor.fridge_energy", "name": "Fridge"}),
                json!({"stat_consumption": "sensor.tv_energy", "included_in_stat": "sensor.living_energy"}),
                json!({"stat_consumption": "sensor.plug_energy", "name": "Plug"}),
            ]
        );
    }

    #[test]
    fn existing_device_is_left_alone() {
        let update = add_device(&prefs(), "sensor.fridge_energy", Some("Renamed"), None);
        let Ok(update) = update else {
            panic!("{update:?}");
        };
        assert!(!update.added);
        assert_eq!(
            Some(&Value::Array(update.device_consumption)),
            prefs().get("device_consumption")
        );
    }

    #[test]
    fn works_without_existing_prefs() {
        let update = add_device(
            &json!({}),
            "sensor.plug_energy",
            None,
            Some("sensor.parent"),
        );
        assert_eq!(
            update.map(|u| u.device_consumption),
            Ok(vec![
                json!({"stat_consumption": "sensor.plug_energy", "included_in_stat": "sensor.parent"})
            ])
        );
    }

    #[test]
    fn rejects_empty_stat_and_malformed_prefs() {
        assert!(add_device(&prefs(), " ", None, None).is_err());
        assert!(add_device(&json!({"device_consumption": {}}), "sensor.x", None, None).is_err());
    }
}
