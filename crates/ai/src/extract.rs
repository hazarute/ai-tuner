//! Tolerant JSON extraction from free-form model output.

use serde_json::Value;

/// Largest answer, in bytes, that is examined at all.
pub const MAX_ANSWER_BYTES: usize = 256 * 1024;

/// Unclosed `{` starts tried before the scan gives up; each one costs a pass
/// over the rest of the text, so this bounds the total work.
const MAX_UNCLOSED_STARTS: usize = 16;

/// Result of scanning an answer for top-level JSON object spans.
pub(crate) struct Scan {
    /// Top-level spans that parsed as objects, in order of appearance.
    pub candidates: Vec<Value>,
    /// Why the scan found a problem: a syntax error or an unclosed object.
    pub problem: Option<String>,
}

/// Finds the end (exclusive byte index) of the balanced object starting at
/// `start`, which must point at a `{`. Braces inside strings are ignored.
/// Works on bytes: the structural characters are ASCII and never occur inside
/// a multi-byte UTF-8 sequence.
fn balanced_end(text: &str, start: usize) -> Option<usize> {
    let mut depth = 0usize;
    let mut in_string = false;
    let mut escaped = false;
    for (offset, &b) in text.as_bytes()[start..].iter().enumerate() {
        if in_string {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_string = false;
            }
            continue;
        }
        match b {
            b'"' => in_string = true,
            b'{' => depth += 1,
            b'}' => {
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

/// Collects the top-level object spans of `text`. After a balanced span the
/// scan resumes after its end, so nested objects are never candidates. A `{`
/// that never closes is skipped, so a stray brace in prose does not hide a
/// later object.
pub(crate) fn scan(text: &str) -> Scan {
    let mut out = Scan {
        candidates: Vec::new(),
        problem: None,
    };
    let mut pos = 0;
    let mut unclosed = 0;
    while let Some(rel) = text[pos..].find('{') {
        let start = pos + rel;
        match balanced_end(text, start) {
            Some(end) => {
                match serde_json::from_str::<Value>(&text[start..end]) {
                    Ok(value @ Value::Object(_)) => out.candidates.push(value),
                    Ok(_) => {}
                    Err(e) => {
                        out.problem.get_or_insert_with(|| {
                            format!("the JSON object has a syntax error: {e}")
                        });
                    }
                }
                pos = end;
            }
            None => {
                out.problem.get_or_insert_with(|| {
                    "the JSON object is not closed; the answer looks truncated".to_string()
                });
                unclosed += 1;
                if unclosed >= MAX_UNCLOSED_STARTS {
                    break;
                }
                pos = start + 1;
            }
        }
    }
    out
}

/// Extracts a JSON object from `text`, ignoring any prose or code fences
/// around it. Only top-level objects are considered. Among those that parse,
/// the first whose `schema` field equals `expected_schema` wins; otherwise the
/// first one that parses is returned. Answers above [`MAX_ANSWER_BYTES`]
/// yield `None`.
pub fn extract_json_object(text: &str, expected_schema: Option<&str>) -> Option<Value> {
    if text.len() > MAX_ANSWER_BYTES {
        return None;
    }
    let candidates = scan(text).candidates;
    if let Some(expected) = expected_schema
        && let Some(i) = candidates
            .iter()
            .position(|v| v.get("schema").and_then(Value::as_str) == Some(expected))
    {
        return candidates.into_iter().nth(i);
    }
    candidates.into_iter().next()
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
    fn stray_brace_in_prose_before_object_is_ignored() {
        let v = extract_json_object("use { sparingly. {\"ok\":true}", None).unwrap();
        assert_eq!(v["ok"], true);
    }

    #[test]
    fn nested_schema_object_is_not_picked() {
        let text = r#"{"outer":{"schema":"aituner.plan/1","x":1}}"#;
        let v = extract_json_object(text, Some("aituner.plan/1")).unwrap();
        assert!(v.get("outer").is_some());
    }

    #[test]
    fn huge_answer_is_rejected_fast() {
        let text = "{".repeat(300 * 1024);
        let t = std::time::Instant::now();
        assert!(extract_json_object(&text, None).is_none());
        assert!(t.elapsed() < std::time::Duration::from_millis(50));
    }

    #[test]
    fn many_braces_below_limit_is_linear_enough() {
        let text = "{".repeat(200 * 1024);
        let t = std::time::Instant::now();
        assert!(extract_json_object(&text, None).is_none());
        assert!(t.elapsed() < std::time::Duration::from_millis(200));
    }

    #[test]
    fn skips_invalid_candidate_and_finds_later_object() {
        let v = extract_json_object("{not json} then {\"ok\":true}", None).unwrap();
        assert_eq!(v["ok"], true);
    }
}
