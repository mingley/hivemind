//! Line-delimited JSON protocol between clients and `hivemindd`.
//!
//! See `docs/m1-implementation-notes.md` for the method list and framing.

use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const PROTOCOL: &str = "hivemind-socket-v1";
pub const RUN_DIR: &str = "run";
pub const SOCK_NAME: &str = "hivemindd.sock";
pub const REMEMBER_IF_ABSENT_ABOUT: &str = "remember_if_absent_about";
pub const REMEMBER_WITH_LEASE: &str = "remember_with_lease";
pub const BRIEF_FILTERED: &str = "brief_filtered";
pub const RECALL_BY_TIME: &str = "recall_by_time";
pub const RECALL_LATEST: &str = "recall_latest";

/// Older daemons ignore unknown fields. Use a distinct method when a requested
/// guard or time filter is essential to the meaning of the call.
pub(crate) fn wire_method<'a>(method: &'a str, params: &Value) -> &'a str {
    match method {
        "remember" if !params["lease"].is_null() || !params["lease_token"].is_null() => {
            REMEMBER_WITH_LEASE
        }
        "brief"
            if !params["since_offset"].is_null()
                || !params["store_id"].is_null()
                || (!params["kinds"].is_null()
                    && !params["kinds"].as_array().is_some_and(Vec::is_empty)) =>
        {
            BRIEF_FILTERED
        }
        "remember" if !params["if_absent_about"].is_null() => REMEMBER_IF_ABSENT_ABOUT,
        "recall" if params["latest"] == true => RECALL_LATEST,
        "recall"
            if params["timeline"] == true
                || !params["since"].is_null()
                || !params["before"].is_null() =>
        {
            RECALL_BY_TIME
        }
        _ => method,
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Request {
    pub id: u64,
    pub method: String,
    #[serde(default)]
    pub params: Value,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Response {
    pub id: u64,
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<ErrorBody>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ErrorBody {
    pub code: String,
    pub message: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Hello {
    pub protocol: String,
    pub version: String,
    pub store_id: String,
    pub next_offset: u64,
}

impl Response {
    pub fn ok(id: u64, result: impl Serialize) -> Self {
        Self {
            id,
            ok: true,
            result: Some(serde_json::to_value(result).expect("response value")),
            error: None,
        }
    }

    pub fn err(id: u64, code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            id,
            ok: false,
            result: None,
            error: Some(ErrorBody {
                code: code.into(),
                message: message.into(),
            }),
        }
    }
}

/// Socket path: `<store>/run/hivemindd.sock`.
pub fn socket_path(store_dir: &std::path::Path) -> std::path::PathBuf {
    store_dir.join(RUN_DIR).join(SOCK_NAME)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn older_daemons_cannot_silently_drop_new_guards_or_brief_filters() {
        let both = json!({"if_absent_about": "parser", "lease": "item", "lease_token": 3});
        assert_eq!(wire_method("remember", &both), REMEMBER_WITH_LEASE);
        assert_eq!(
            wire_method("remember", &json!({"lease_token": 3})),
            REMEMBER_WITH_LEASE
        );
        assert_eq!(
            wire_method("remember", &json!({"lease": "item"})),
            REMEMBER_WITH_LEASE
        );
        for params in [
            json!({"kinds": ["handoff"]}),
            json!({"since_offset": 0, "store_id": "store"}),
        ] {
            assert_eq!(wire_method("brief", &params), BRIEF_FILTERED);
        }
        assert_eq!(
            wire_method("brief", &json!({"kinds": [], "since_offset": null})),
            "brief"
        );
        assert_eq!(
            wire_method("remember", &json!({"lease": null, "lease_token": null})),
            "remember"
        );
    }
}
