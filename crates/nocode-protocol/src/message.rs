use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::RpcError;

pub const ENVELOPE_PROTOCOL: &str = "2.0";

/// JSON-RPC id：整数或字符串。
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(untagged)]
pub enum RpcId {
    Number(i64),
    String(String),
}

impl std::fmt::Display for RpcId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RpcId::Number(n) => write!(f, "{n}"),
            RpcId::String(s) => write!(f, "{s}"),
        }
    }
}

/// 请求（期待响应）。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Request {
    pub jsonrpc: String,
    pub id: RpcId,
    pub method: String,
    #[serde(default)]
    pub params: Value,
}

/// 通知（不期待响应）。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Notification {
    pub jsonrpc: String,
    pub method: String,
    #[serde(default)]
    pub params: Value,
}

/// 响应。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Response {
    pub jsonrpc: String,
    pub id: RpcId,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<RpcError>,
}

impl Response {
    pub fn ok(id: RpcId, result: Value) -> Self {
        Self {
            jsonrpc: ENVELOPE_PROTOCOL.into(),
            id,
            result: Some(result),
            error: None,
        }
    }

    pub fn err(id: RpcId, error: RpcError) -> Self {
        Self {
            jsonrpc: ENVELOPE_PROTOCOL.into(),
            id,
            result: None,
            error: Some(error),
        }
    }
}

/// 三元组信封（对齐原版 `zcodeProtocolMessageSchema` 的 union）。
///
/// serde `untagged` 无法区分 Request/Response（二者都有 `jsonrpc`+`id`，
/// 且 Response 的 result/error 可缺省），因此按字段判别式手工反序列化：
/// 含 `result`/`error` → Response；含 `id` → Request；否则 Notification。
#[derive(Debug, Clone, PartialEq)]
pub enum Envelope {
    Response(Response),
    Request(Request),
    Notification(Notification),
}

impl serde::Serialize for Envelope {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        match self {
            Envelope::Response(r) => r.serialize(serializer),
            Envelope::Request(r) => r.serialize(serializer),
            Envelope::Notification(n) => n.serialize(serializer),
        }
    }
}

impl<'de> serde::Deserialize<'de> for Envelope {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let value = Value::deserialize(deserializer)?;
        let obj = value
            .as_object()
            .ok_or_else(|| serde::de::Error::custom("envelope must be a JSON object"))?;
        if obj.contains_key("result") || obj.contains_key("error") {
            serde_json::from_value(value)
                .map(Envelope::Response)
                .map_err(serde::de::Error::custom)
        } else if obj.contains_key("id") {
            serde_json::from_value(value)
                .map(Envelope::Request)
                .map_err(serde::de::Error::custom)
        } else {
            serde_json::from_value(value)
                .map(Envelope::Notification)
                .map_err(serde::de::Error::custom)
        }
    }
}

impl Envelope {
    pub fn request(id: RpcId, method: impl Into<String>, params: Value) -> Self {
        Envelope::Request(Request {
            jsonrpc: ENVELOPE_PROTOCOL.into(),
            id,
            method: method.into(),
            params,
        })
    }

    pub fn notification(method: impl Into<String>, params: Value) -> Self {
        Envelope::Notification(Notification {
            jsonrpc: ENVELOPE_PROTOCOL.into(),
            method: method.into(),
            params,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn request_roundtrip() {
        let env = Envelope::request(RpcId::Number(1), "turn.submit", json!({"text": "hi"}));
        let line = serde_json::to_string(&env).unwrap();
        let back: Envelope = serde_json::from_str(&line).unwrap();
        assert_eq!(back, env);
    }

    #[test]
    fn notification_roundtrip() {
        let env = Envelope::notification("message.delta", json!({"text": "abc"}));
        let line = serde_json::to_string(&env).unwrap();
        let back: Envelope = serde_json::from_str(&line).unwrap();
        assert_eq!(back, env);
    }

    #[test]
    fn response_ok_roundtrip() {
        let env = Envelope::Response(Response::ok(
            RpcId::String("abc".into()),
            json!({"session_id": "s1"}),
        ));
        let line = serde_json::to_string(&env).unwrap();
        let back: Envelope = serde_json::from_str(&line).unwrap();
        assert_eq!(back, env);
    }

    #[test]
    fn response_err_roundtrip() {
        let env = Envelope::Response(Response::err(
            RpcId::Number(2),
            RpcError::new(crate::error::ErrorCode::AgentBusy, "busy"),
        ));
        let line = serde_json::to_string(&env).unwrap();
        let back: Envelope = serde_json::from_str(&line).unwrap();
        match &back {
            Envelope::Response(r) => {
                assert_eq!(r.error.as_ref().unwrap().code, -32003);
                assert!(r.result.is_none());
            }
            other => panic!("unexpected envelope: {other:?}"),
        }
    }

    #[test]
    fn untagged_discriminates_response_first() {
        // Response 与 Request 都带 id；serde untagged 依声明顺序尝试。
        // 只有 result/error 字段的消息必须识别为 Response。
        let line = r#"{"jsonrpc":"2.0","id":1,"result":{}}"#;
        let env: Envelope = serde_json::from_str(line).unwrap();
        assert!(matches!(env, Envelope::Response(_)));
    }
}
