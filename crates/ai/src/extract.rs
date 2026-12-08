//! Tolerant JSON extraction from free-form model output.

use serde_json::Value;

/// Finds the end (exclusive byte index) of the balanced object starting at
/// `start`, which must point at a `{`. Braces inside strings are ignored.
fn balanced_end(text: &str, start: usize) -> Option<usize> {
    let mut depth = 0usize;
    let mut in_string = false;
    let mut escaped = false;
    for (offset, ch) in text[start..].char_indices() {
        if in_string {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_string = false;
            }
            continue;
        }
        match ch {
            '"' => in_string = true,
            '{' => depth += 1,
            '}' => {
                depth -= 1;
                if depth == 0 {
                    return Some(start + offset + 1);
                }
            }
            _ => {}
        }
    }
    None
}

/// Extracts a JSON object from `text`, ignoring any prose or code fences
/// around it. Every `{` is tried as a start. Among the objects that parse, the
/// first whose `schema` field equals `expected_schema` wins; otherwise the
/// first object that parses is returned.
pub fn extract_json_object(text: &str, expected_schema: Option<&str>) -> Option<Value> {
    let mut first_valid: Option<Value> = None;
    for (start, _) in text.match_indices('{') {
        let Some(end) = balanced_end(text, start) else {
            continue;
        };
        let Ok(value @ Value::Object(_)) = serde_json::from_str::<Value>(&text[start..end]) else {
            continue;
        };
        if let Some(expected) = expected_schema
            && value.get("schema").and_then(Value::as_str) == Some(expected)
        {
            return Some(value);
        }
        if expected_schema.is_none() {
            return Some(value);
        }
        first_valid.get_or_insert(value);
    }
    first_valid
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_plain_object() {
        let v = extract_json_object(r#"{"a":1}"#, None).unwrap();
        assert_eq!(v["a"], 1);
    }

    #[test]
    fn extracts_from_fenced_block_with_prose() {
        let text = "Sure, here is the plan:\n```json\n{\"a\": 2}\n```\nHope that helps.";
        let v = extract_json_object(text, None).unwrap();
        assert_eq!(v["a"], 2);
    }

    #[test]
    fn skips_braces_inside_strings() {
        let text = r#"{"a":"} not the end { \" still string }","b":3}"#;
        let v = extract_json_object(text, None).unwrap();
        assert_eq!(v["b"], 3);
    }

    #[test]
    fn prefers_object_with_expected_schema() {
        let text = r#"Example: {"a":1} and the answer: {"schema":"aituner.plan/1","x":2}"#;
        let v = extract_json_object(text, Some("aituner.plan/1")).unwrap();
        assert_eq!(v["x"], 2);
        let first = extract_json_object(text, Some("other/1")).unwrap();
        assert_eq!(first["a"], 1);
    }

    #[test]
    fn no_json_returns_none() {
        assert!(extract_json_object("no braces here", None).is_none());
        assert!(extract_json_object("{ unbalanced", None).is_none());
    }

    #[test]
    fn skips_invalid_candidate_and_finds_later_object() {
        let v = extract_json_object("{not json} then {\"ok\":true}", None).unwrap();
        assert_eq!(v["ok"], true);
    }
}
