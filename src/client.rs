//! The two splash endpoints the monitor reads: `/status` (the whole
//! picture) and `/v1/models` (the served model's details).

use std::time::Duration;

use serde_json::Value;

use crate::http::{self, HttpError};
use crate::status::StatusDoc;

/// One served model as `GET /v1/models` reports it.
#[derive(Debug, Clone)]
pub struct ModelInfo {
    pub id: String,
    pub context_length: Option<i64>,
    pub vision: bool,
    pub modalities: Vec<String>,
    pub reasoning_efforts: Vec<String>,
    pub default_reasoning: Option<String>,
}

const TIMEOUT: Duration = Duration::from_millis(2500);

/// Fetches `/status` and verifies it is splash's: another service on the
/// port must not be mistaken for a splash server (the `instance` block
/// check splashmenubar's StatusClient makes).
pub fn fetch_status(port: u16) -> Result<StatusDoc, HttpError> {
    let resp = http::get(
        &format!("http://127.0.0.1:{port}/status"),
        TIMEOUT,
    )?;
    if resp.status != 200 {
        return Err(HttpError::Status(resp.status));
    }
    let doc = StatusDoc::parse(&resp.body)
        .map_err(|e| HttpError::Bad(format!("status JSON: {e}")))?;
    if !doc.is_splash() {
        return Err(HttpError::Bad(format!(
            "port {port} answered, but not with splash /status"
        )));
    }
    Ok(doc)
}

pub fn fetch_models(port: u16) -> Result<Vec<ModelInfo>, HttpError> {
    let resp = http::get(
        &format!("http://127.0.0.1:{port}/v1/models"),
        TIMEOUT,
    )?;
    if resp.status != 200 {
        return Err(HttpError::Status(resp.status));
    }
    let value: Value = serde_json::from_slice(&resp.body)
        .map_err(|e| HttpError::Bad(format!("models JSON: {e}")))?;
    let data = value
        .get("data")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    Ok(data
        .iter()
        .filter_map(|m| {
            let id = m.get("id")?.as_str()?.to_string();
            let reasoning = m.get("reasoning");
            Some(ModelInfo {
                id,
                context_length: m
                    .get("context_length")
                    .and_then(Value::as_i64)
                    .or_else(|| m.get("max_model_len").and_then(Value::as_i64)),
                vision: m.get("vision").and_then(Value::as_bool).unwrap_or(false),
                modalities: m
                    .get("input_modalities")
                    .and_then(Value::as_array)
                    .map(|a| {
                        a.iter()
                            .filter_map(Value::as_str)
                            .map(String::from)
                            .collect()
                    })
                    .unwrap_or_default(),
                reasoning_efforts: reasoning
                    .and_then(|r| r.get("efforts"))
                    .and_then(Value::as_array)
                    .map(|a| {
                        a.iter()
                            .filter_map(Value::as_str)
                            .map(String::from)
                            .collect()
                    })
                    .unwrap_or_default(),
                default_reasoning: reasoning
                    .and_then(|r| r.get("default"))
                    .and_then(Value::as_str)
                    .map(String::from),
            })
        })
        .collect())
}
