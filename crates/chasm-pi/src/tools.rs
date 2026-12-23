//! Pi's tools as chasm renders them.

use chasm_model::ToolKind;
use serde_json::Value;

/// Whether tool `name` is the upstream `subagent` extension, whose runs
/// are native subagents.
pub fn is_subagent(name: &str) -> bool {
    name == "subagent"
}

/// Pi's input keys, and the key chasm's tool renderers read for each.
const INPUT_KEYS: &[(&str, &str)] = &[
    ("path", "file_path"),
    ("oldText", "old_string"),
    ("newText", "new_string"),
];

/// The tool family of Pi tool `name`: its built-in tools by name, others
/// by the names extensions commonly give theirs.
pub fn tool_kind(name: &str) -> ToolKind {
    match name {
        "bash" => ToolKind::Bash,
        "read" => ToolKind::Read,
        "edit" => ToolKind::Edit,
        "write" => ToolKind::Write,
        "find" | "ls" => ToolKind::Glob,
        "grep" => ToolKind::Grep,
        "web_search" => ToolKind::WebSearch,
        "web_fetch" | "fetch" => ToolKind::WebFetch,
        _ if name.starts_with("mcp_") || name.starts_with("mcp__") => ToolKind::Mcp,
        _ => ToolKind::Other,
    }
}

/// Pi tool `name`'s input with its keys renamed to those chasm's renderers
/// read (`path` to `file_path`, and each of `edit`'s `edits` to
/// `old_string` and `new_string`). Other keys stay as they are, as does a
/// `path` that names a directory to search rather than a file, and a key
/// already present wins over a renamed one.
pub fn normalise_input(name: &str, raw: &Value) -> Value {
    if !matches!(name, "read" | "edit" | "write") {
        return raw.clone();
    }
    chasm_model::rename_object_keys(raw, INPUT_KEYS, &["edits"])
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn the_subagent_extension_is_recognised() {
        assert!(is_subagent("subagent"));
        assert!(!is_subagent("agents"));
    }

    #[test]
    fn built_in_tools_are_known_by_name() {
        for (name, kind) in [
            ("bash", ToolKind::Bash),
            ("read", ToolKind::Read),
            ("edit", ToolKind::Edit),
            ("write", ToolKind::Write),
            ("find", ToolKind::Glob),
            ("ls", ToolKind::Glob),
            ("grep", ToolKind::Grep),
            ("web_search", ToolKind::WebSearch),
            ("mcp__github__list", ToolKind::Mcp),
            ("subagent", ToolKind::Other),
        ] {
            assert_eq!(tool_kind(name), kind, "{name}");
        }
    }

    #[test]
    fn file_tools_name_their_file_as_chasm_renders_it() {
        assert_eq!(
            normalise_input("read", &json!({"path": "a.rs", "offset": 3})),
            json!({"file_path": "a.rs", "offset": 3})
        );
        assert_eq!(
            normalise_input(
                "edit",
                &json!({"path": "a.rs", "edits": [{"oldText": "x", "newText": "y"}]})
            ),
            json!({"file_path": "a.rs", "edits": [{"old_string": "x", "new_string": "y"}]})
        );
        // A search's path is where it looks, not a file.
        assert_eq!(
            normalise_input("grep", &json!({"pattern": "x", "path": "src"})),
            json!({"pattern": "x", "path": "src"})
        );
        assert_eq!(
            normalise_input("write", &json!({"path": "a", "file_path": "b"})),
            json!({"file_path": "b"})
        );
    }
}
