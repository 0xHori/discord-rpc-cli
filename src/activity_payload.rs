use super::{ActivityConfig, ActivityTimer};
use serde_json::{Map, Value, json};

pub(super) fn build_set_activity(pid: u32, nonce: &str, activity: Option<Value>) -> Value {
    json!({
        "cmd": "SET_ACTIVITY",
        "args": { "pid": pid, "activity": activity },
        "nonce": nonce,
    })
}

pub(super) fn build_activity_payload(start: u64, config: &ActivityConfig) -> Value {
    Value::Object(build_activity(Some(start), config))
}

pub(super) fn preview_activity_payload(config: &ActivityConfig) -> Value {
    let mut activity = build_activity(None, config);
    activity.remove("secrets");
    Value::Object(activity)
}

fn build_activity(start: Option<u64>, config: &ActivityConfig) -> Map<String, Value> {
    let mut activity = string_fields(&[("details", &config.details), ("state", &config.state)]);
    let timestamps = match config.timer {
        Some(ActivityTimer::None) => None,
        Some(ActivityTimer::Elapsed) => Some(json!({"start": start})),
        Some(ActivityTimer::Countdown { seconds }) => {
            let end = start.map(|start| start.saturating_add(u64::from(seconds.get())));
            Some(json!({"end": end}))
        }
        None => Some(match (config.timestamps.start, config.timestamps.end) {
            (None, None) => json!({"start": start}),
            (Some(start), None) => json!({"start": start}),
            (None, Some(end)) => json!({"end": end}),
            (Some(start), Some(end)) => json!({"start": start, "end": end}),
        }),
    };
    if let Some(timestamps) = timestamps {
        activity.insert("timestamps".into(), timestamps);
    }

    if let Some(instance) = config.instance {
        activity.insert("instance".into(), json!(instance));
    }

    let secrets = string_fields(&[
        ("join", &config.secrets.join),
        ("spectate", &config.secrets.spectate),
        ("match", &config.secrets.match_id),
    ]);

    let mut party = string_fields(&[("id", &config.party.id)]);
    if let Some(size) = config.party.size {
        party.insert("size".into(), json!(size));
    }

    let assets = string_fields(&[
        ("large_image", &config.large_image),
        ("large_text", &config.large_text),
        ("small_image", &config.small_image),
        ("small_text", &config.small_text),
    ]);

    for (name, section) in [("secrets", secrets), ("party", party), ("assets", assets)] {
        if !section.is_empty() {
            activity.insert(name.into(), Value::Object(section));
        }
    }

    if !config.buttons().is_empty() {
        let buttons = config
            .buttons()
            .iter()
            .map(|button| json!({"label": button.label, "url": button.url}))
            .collect();
        activity.insert("buttons".into(), Value::Array(buttons));
    }

    activity
}

fn string_fields(fields: &[(&str, &Option<String>)]) -> Map<String, Value> {
    fields
        .iter()
        .filter_map(|(key, value)| {
            value
                .as_ref()
                .map(|value| ((*key).to_owned(), json!(value)))
        })
        .collect()
}
