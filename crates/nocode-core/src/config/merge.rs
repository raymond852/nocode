//! 配置段合并（对齐原版 `config-merger.ts`）。

use serde_json::{Map, Value};

/// 逐键浅合并的段；其余已知段走专门规则。
const SHALLOW_SECTIONS: [&str; 14] = [
    "modelStream",
    "permission",
    "storage",
    "network",
    "features",
    "memory",
    "skills",
    "skillOverrides",
    "commandOverrides",
    "logging",
    "toolConcurrency",
    "modelAnomalyGuard",
    "ui",
    "browser",
];

/// 把高优先级来源 `next` 合并进 `result`。
pub(super) fn merge_sections(result: &mut Map<String, Value>, next: &Map<String, Value>) {
    for (key, value) in next {
        match key.as_str() {
            section if SHALLOW_SECTIONS.contains(&section) => {
                let merged = shallow_merge(result.get(key), value);
                result.insert(key.clone(), merged);
            }
            _ => {
                result.insert(key.clone(), value.clone());
            }
        }
    }
}

fn shallow_merge(current: Option<&Value>, next: &Value) -> Value {
    let mut merged = current
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    if let Some(next) = next.as_object() {
        merged.extend(next.iter().map(|(k, v)| (k.clone(), v.clone())));
    }
    Value::Object(merged)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn merge(sequence: &[Value]) -> Map<String, Value> {
        let mut out = Map::new();
        for layer in sequence {
            merge_sections(&mut out, layer.as_object().unwrap());
        }
        out
    }

    #[test]
    fn shallow_sections_keep_earlier_keys() {
        let out = merge(&[
            json!({"network": {"httpProxy": "a", "noProxy": "b"}}),
            json!({"network": {"httpProxy": "c"}}),
        ]);
        assert_eq!(out["network"], json!({"httpProxy": "c", "noProxy": "b"}));
    }
}
