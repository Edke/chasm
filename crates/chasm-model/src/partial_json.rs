//! What a JSON object streamed in pieces holds so far.

use serde_json::Value;

/// The object the start of JSON text `text` has given so far: strings cut
/// short as far as they go, and a key or value that hasn't begun to parse
/// left out. `None` until the text is the start of an object.
pub(crate) fn partial_object(text: &str) -> Option<Value> {
    let scan = scan(text);
    let first = if let Some(end) = scan.string_end {
        close_with(&text[..end], true, &scan.stack)
    } else {
        close_with(text, false, &scan.stack)
    };
    if let Ok(v) = serde_json::from_str::<Value>(&first)
        && v.is_object()
    {
        return Some(v);
    }
    if let Some((at, depth)) = scan.cut {
        let second = close_with(&text[..at], false, &scan.stack[..depth]);
        if let Ok(v) = serde_json::from_str::<Value>(&second)
            && v.is_object()
        {
            return Some(v);
        }
    }
    None
}

fn close_with(prefix: &str, close_string: bool, stack: &[u8]) -> String {
    let mut out = String::with_capacity(prefix.len() + usize::from(close_string) + stack.len());
    out.push_str(prefix);
    if close_string {
        out.push('"');
    }
    for &open in stack.iter().rev() {
        out.push(if open == b'{' { '}' } else { ']' });
    }
    out
}

struct Scan {
    /// The containers open at the end, outermost first.
    stack: Vec<u8>,
    /// Where a string open at the end can be closed: its end, less any
    /// escape cut short.
    string_end: Option<usize>,
    /// The last place the text can be cut to end where a member or element
    /// does, and how many containers are open there.
    cut: Option<(usize, usize)>,
}

fn scan(text: &str) -> Scan {
    let bytes = text.as_bytes();
    let mut stack = Vec::new();
    let mut cut = None;
    let mut in_string = false;
    // Where the escape being read began.
    let mut escape: Option<usize> = None;
    for (i, &b) in bytes.iter().enumerate() {
        if in_string {
            if let Some(start) = escape {
                let done = match bytes[start + 1] {
                    b'u' => i - start == 5,
                    _ => true,
                };
                if done {
                    escape = None;
                }
                continue;
            }
            match b {
                b'\\' => escape = Some(i),
                b'"' => in_string = false,
                _ => {}
            }
            continue;
        }
        match b {
            b'"' => in_string = true,
            b'{' | b'[' => {
                stack.push(b);
                cut = Some((i + 1, stack.len()));
            }
            b'}' | b']' => {
                stack.pop();
                cut = Some((i + 1, stack.len()));
            }
            b',' => cut = Some((i, stack.len())),
            _ => {}
        }
    }
    let string_end = in_string.then(|| escape.unwrap_or(bytes.len()));
    Scan {
        stack,
        string_end,
        cut,
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::partial_object;

    #[test]
    fn fills_in_what_has_streamed() {
        let cases = [
            ("", None),
            ("{", Some(json!({}))),
            (r#"{"comm"#, Some(json!({}))),
            (r#"{"command""#, Some(json!({}))),
            (r#"{"command": "#, Some(json!({}))),
            (
                r#"{"command": "cat <<EOF\nab"#,
                Some(json!({"command": "cat <<EOF\nab"})),
            ),
            (r#"{"command": "a\"#, Some(json!({"command": "a"}))),
            (r#"{"command": "a\u00"#, Some(json!({"command": "a"}))),
            (r#"{"command": "a\u0041"#, Some(json!({"command": "aA"}))),
            (r#"{"command": "ls", "desc"#, Some(json!({"command": "ls"}))),
            (
                r#"{"command": "ls", "description": "#,
                Some(json!({"command": "ls"})),
            ),
            (
                r#"{"command": "ls", "timeout": 12"#,
                Some(json!({"command": "ls", "timeout": 12})),
            ),
            (r#"{"a": tr"#, Some(json!({}))),
            (r#"{"a": [1, {"b": "c"#, Some(json!({"a": [1, {"b": "c"}]}))),
            (r#"{"command": "ls"}"#, Some(json!({"command": "ls"}))),
            ("[1", None),
        ];
        for (text, want) in cases {
            assert_eq!(partial_object(text), want, "{text}");
        }
    }
}
