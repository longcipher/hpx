//! CDP-shaped JavaScript value results.
//!
//! Kept outside the `v8` feature module so the CDP session can name the type
//! even when the engine is built without V8.

/// Structured result of a JavaScript evaluation.
///
/// `value` is JSON when the value is JSON-compatible. `unserializable_value`
/// carries the CDP spelling for `NaN`, `Infinity`, `-0` and `BigInt`, whose
/// values cannot be represented by JSON.
#[derive(Debug, Clone, PartialEq)]
pub struct ScriptResult {
    /// CDP `RemoteObject.type`: `undefined`, `boolean`, `number`, `string`,
    /// `object`, `function`, `symbol`, `bigint`.
    pub js_type: &'static str,
    /// CDP `RemoteObject.subtype` (`null`, `array`, `date`, `regexp`,
    /// `promise`, …).
    pub subtype: Option<&'static str>,
    /// JSON value when the result is JSON-compatible.
    pub value: Option<serde_json::Value>,
    /// CDP `RemoteObject.unserializableValue`.
    pub unserializable_value: Option<String>,
    /// CDP `RemoteObject.description`.
    pub description: Option<String>,
}

impl ScriptResult {
    /// A `RemoteObject`-shaped JSON payload.
    #[must_use]
    pub fn to_remote_object(&self, include_value: bool) -> serde_json::Value {
        let mut object = serde_json::Map::new();
        object.insert(
            "type".into(),
            serde_json::Value::String(self.js_type.into()),
        );
        if let Some(subtype) = self.subtype {
            object.insert("subtype".into(), serde_json::Value::String(subtype.into()));
        }
        if include_value && let Some(value) = &self.value {
            object.insert("value".into(), value.clone());
        }
        if let Some(unserializable) = &self.unserializable_value {
            object.insert(
                "unserializableValue".into(),
                serde_json::Value::String(unserializable.clone()),
            );
        }
        if let Some(description) = &self.description {
            object.insert(
                "description".into(),
                serde_json::Value::String(description.clone()),
            );
        }
        serde_json::Value::Object(object)
    }
}
