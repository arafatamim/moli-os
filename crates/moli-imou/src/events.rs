//! Unsolicited `eventManager` notifications (`client.notifyEventStream`):
//! `VideoMotion`, `SmartMotionHuman` and the IPC-S6D `Intelligent`
//! smart-human event, with `Action` Start/Stop.

use serde_json::Value as Json;

/// Point key and catalogue label for the two events surfaced in v1.
pub const POINTS: [(&str, &str); 2] = [
    ("motion", "pilotes.imou.mouvement"),
    ("person", "pilotes.imou.personne"),
];

/// One parsed event: the point it updates and the camera's local time.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Update {
    pub key: &'static str,
    pub active: bool,
    pub locale_time: Option<String>,
}

/// The point updates carried by one notification.
#[must_use]
pub fn event_updates(notification: &Json) -> Vec<Update> {
    let list = notification
        .get("params")
        .and_then(|params| params.get("eventList"))
        .or_else(|| notification.get("eventList"))
        .and_then(Json::as_array);
    let Some(list) = list else {
        return Vec::new();
    };
    list.iter()
        .filter_map(|event| {
            let code = event.get("Code").and_then(Json::as_str)?;
            let active = match event.get("Action").and_then(Json::as_str)? {
                "Start" => true,
                "Stop" => false,
                _ => return None,
            };
            let key = match code {
                "VideoMotion" => "motion",
                "SmartMotionHuman" => "person",
                // IPC-S6D-3M0WEB sends its on-device smart-motion (human)
                // detection as a generic `Intelligent` event.
                "Intelligent" => "person",
                _ => return None,
            };
            let locale_time = event
                .get("Data")
                .and_then(|data| data.get("LocaleTime"))
                .and_then(Json::as_str)
                .filter(|time| !time.is_empty())
                .map(str::to_owned);
            Some(Update {
                key,
                active,
                locale_time,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn start_and_stop_events_become_point_updates() {
        let notification = json!({
            "method": "eventManager.notify",
            "params": {
                "SID": "123",
                "eventList": [
                    {"Code": "SmartMotionHuman", "Action": "Start", "Index": 0,
                     "Data": {"LocaleTime": "2026-12-08 14:36:34", "UTC": 1796730994}},
                    {"Code": "VideoMotion", "Action": "Stop", "Index": 0, "Data": {}},
                    {"Code": "VideoMotion", "Action": "Start", "Index": 0, "Data": {}},
                    {"Code": "AudioMutation", "Action": "Start", "Index": 0, "Data": {}},
                    {"Code": "SmartMotionHuman", "Action": "Other", "Index": 0, "Data": {}}
                ]
            }
        });
        assert_eq!(
            event_updates(&notification),
            vec![
                Update {
                    key: "person",
                    active: true,
                    locale_time: Some("2026-12-08 14:36:34".into())
                },
                Update {
                    key: "motion",
                    active: false,
                    locale_time: None
                },
                Update {
                    key: "motion",
                    active: true,
                    locale_time: None
                }
            ]
        );
    }

    #[test]
    fn intelligent_events_from_ipc_s6d_map_to_person() {
        let notification = json!({
            "id": 2,
            "method": "client.notifyEventStream",
            "params": {
                "SID": 1234,
                "eventList": [{
                    "Code": "Intelligent",
                    "Action": "Start",
                    "Index": 0,
                    "Data": {
                        "event": "336700",
                        "outputData": {},
                        "LocaleTime": "2026-12-17 18:22:01",
                        "UTC": 1797510121
                    }
                }]
            }
        });
        assert_eq!(
            event_updates(&notification),
            vec![Update {
                key: "person",
                active: true,
                locale_time: Some("2026-12-17 18:22:01".into())
            }]
        );
    }

    #[test]
    fn notifications_without_events_are_ignored() {
        assert!(event_updates(&json!({})).is_empty());
        assert!(event_updates(&json!({"params": {"eventList": "bad"}})).is_empty());
        assert_eq!(
            event_updates(&json!({"eventList": [{"Code": "VideoMotion", "Action": "Stop"}]})),
            vec![Update {
                key: "motion",
                active: false,
                locale_time: None
            }]
        );
    }
}
