//! The Imou Bulb Cam 2C spotlight recipe (firmware 2.802), observed on the
//! device: prime the `WhiteLight` row in `Lighting_V2` to `Manual` at full
//! brightness, then trigger `CoaxialControlIO.control` (IO 1 = on, 2 = off).
//! The firmware exposes no readable IO status (`getStatus` is
//! `InterfaceNotFound`), so the driver keeps the state only from its own
//! successful commands.

use anyhow::bail;
use serde_json::{Value as Json, json};

const WHITE_LIGHT: &str = "WhiteLight";
const MANUAL: &str = "Manual";
const MARKER_FIELDS: [&str; 6] = [
    "LightType",
    "LightName",
    "Name",
    "Type",
    "TypeName",
    "LightTypeName",
];

fn row_marker(row: &Json) -> Option<&str> {
    let object = row.as_object()?;
    MARKER_FIELDS.iter().find_map(|key| {
        object
            .get(*key)
            .and_then(Json::as_str)
            .filter(|value| *value == WHITE_LIGHT)
    })
}

fn is_light_row(row: &Json) -> bool {
    row.is_object()
        && (row.get("Mode").is_some()
            || row.get("MiddleLight").is_some()
            || row.get("PercentOfMaxBrightness").is_some())
}

fn prime_row(row: &mut Json, changed: &mut bool) -> bool {
    let Some(object) = row.as_object_mut() else {
        return false;
    };
    if !object.contains_key("Mode")
        && !object.contains_key("MiddleLight")
        && !object.contains_key("PercentOfMaxBrightness")
    {
        return false;
    }
    if object.get("Mode").and_then(Json::as_str) != Some(MANUAL) {
        object.insert("Mode".into(), Json::String(MANUAL.into()));
        object.insert("PercentOfMaxBrightness".into(), Json::from(100));
        let updated = match object.get_mut("MiddleLight") {
            Some(Json::Array(items)) => items
                .first_mut()
                .and_then(Json::as_object_mut)
                .is_some_and(|first| {
                    first.insert("Light".into(), Json::from(100));
                    true
                }),
            _ => false,
        };
        if !updated {
            object.insert("MiddleLight".into(), json!([{"Angle": 50, "Light": 100}]));
        }
        *changed = true;
    }
    true
}

fn prime_marked(value: &mut Json, changed: &mut bool, found: &mut bool) {
    if row_marker(value).is_some() {
        if prime_row(value, changed) {
            *found = true;
        }
        return;
    }
    match value {
        Json::Object(object) => {
            if let Some(entry) = object.get_mut(WHITE_LIGHT)
                && prime_row(entry, changed)
            {
                *found = true;
            }
            for (key, child) in object.iter_mut() {
                if key == WHITE_LIGHT && row_marker(child).is_some() {
                    continue;
                }
                prime_marked(child, changed, found);
            }
        }
        Json::Array(items) => {
            for child in items {
                prime_marked(child, changed, found);
            }
        }
        _ => {}
    }
}

fn prime_by_position(value: &mut Json, changed: &mut bool, found: &mut bool) {
    match value {
        Json::Array(items) => {
            let light_rows = items.iter().filter(|item| is_light_row(item)).count();
            if light_rows >= 3 && light_rows == items.len() {
                // The observed order is InfraredLight, WhiteLight, AIMixLight.
                if let Some(row) = items.get_mut(1)
                    && prime_row(row, changed)
                {
                    *found = true;
                }
                return;
            }
            for child in items {
                prime_by_position(child, changed, found);
            }
        }
        Json::Object(object) => {
            for child in object.values_mut() {
                prime_by_position(child, changed, found);
            }
        }
        _ => {}
    }
}

/// Primes every `WhiteLight` row of a `Lighting_V2` table. Returns whether
/// anything changed (`false` when already primed); an error when no
/// `WhiteLight` row can be found.
pub fn prime_white_light(table: &mut Json) -> anyhow::Result<bool> {
    let mut changed = false;
    let mut found = false;
    prime_marked(table, &mut changed, &mut found);
    if !found {
        prime_by_position(table, &mut changed, &mut found);
    }
    if !found {
        bail!(moli_i18n::tr!("pilotes.imou.spotlight_introuvable"));
    }
    Ok(changed)
}

/// `CoaxialControlIO.control` parameters: IO 1 turns the spotlight on, IO 2 off.
#[must_use]
pub fn coaxial_payload(on: bool) -> Json {
    json!({
        "channel": 0,
        "info": [{
            "Type": 1,
            "IO": if on { 1 } else { 2 },
            "TriggerMode": 2
        }]
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn table() -> Json {
        json!([
            [
                [
                    {"LightType": "InfraredLight", "Mode": "Auto", "PercentOfMaxBrightness": 100, "MiddleLight": [{"Angle": 50, "Light": 50}]},
                    {"LightType": "WhiteLight", "Mode": "Auto", "PercentOfMaxBrightness": 100, "MiddleLight": [{"Angle": 50, "Light": 50}]},
                    {"LightType": "AIMixLight", "Mode": "Auto", "PercentOfMaxBrightness": 100, "MiddleLight": [{"Angle": 50, "Light": 50}]}
                ],
                [
                    {"LightType": "InfraredLight", "Mode": "Auto"},
                    {"LightType": "WhiteLight", "Mode": "Auto", "PercentOfMaxBrightness": 80, "MiddleLight": [{"Angle": 30, "Light": 20}]},
                    {"LightType": "AIMixLight", "Mode": "Auto"}
                ]
            ]
        ])
    }

    #[test]
    fn only_white_light_rows_change_and_the_rest_is_preserved() {
        let mut value = table();
        let before = value.clone();
        assert!(prime_white_light(&mut value).unwrap());
        assert_eq!(value[0][0][0], before[0][0][0], "infrared preserved");
        assert_eq!(value[0][0][2], before[0][0][2], "mixed light preserved");
        assert_eq!(value[0][1][0], before[0][1][0]);
        assert_eq!(value[0][1][2], before[0][1][2]);
        for profile in 0..2 {
            let white = &value[0][profile][1];
            assert_eq!(white["Mode"], "Manual");
            assert_eq!(white["PercentOfMaxBrightness"], 100);
            assert_eq!(white["MiddleLight"][0]["Light"], 100);
        }
        assert_eq!(value[0][1][1]["MiddleLight"][0]["Angle"], 30, "other fields kept");
        assert!(!prime_white_light(&mut value).unwrap(), "already manual is idempotent");
        assert_eq!(value, value.clone());
    }

    #[test]
    fn positional_fallback_finds_the_second_light_row() {
        let mut value = json!([[
            [
                {"Mode": "Auto"},
                {"Mode": "Auto", "PercentOfMaxBrightness": 100, "MiddleLight": [{"Angle": 50, "Light": 50}]},
                {"Mode": "Auto"}
            ]
        ]]);
        assert!(prime_white_light(&mut value).unwrap());
        assert_eq!(value[0][0][0]["Mode"], "Auto");
        assert_eq!(value[0][0][1]["Mode"], "Manual");
        assert_eq!(value[0][0][1]["MiddleLight"][0]["Light"], 100);
        assert_eq!(value[0][0][2]["Mode"], "Auto");
    }

    #[test]
    fn missing_white_light_is_an_error() {
        let mut value = json!([[[{"Mode": "Auto"}, {"Mode": "Auto"}]]]);
        assert!(prime_white_light(&mut value).is_err());
    }

    #[test]
    fn spotlight_payloads_match_the_verified_recipe() {
        assert_eq!(
            coaxial_payload(true),
            json!({"channel": 0, "info": [{"Type": 1, "IO": 1, "TriggerMode": 2}]})
        );
        assert_eq!(
            coaxial_payload(false),
            json!({"channel": 0, "info": [{"Type": 1, "IO": 2, "TriggerMode": 2}]})
        );
    }
}
