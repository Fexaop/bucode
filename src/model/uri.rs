//! `vscode://` deep links and `command:` URIs.
//!
//! Parsing lives in the UI-free model so the CLI, workbench and future webview
//! handlers share one bounded implementation. URI syntax is validated by
//! `lsp_types::Uri` (fluent-uri); only the VS Code-specific payloads are
//! decoded here.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const MAX_URI_BYTES: usize = 8192;
pub const MAX_COMMAND_ID_BYTES: usize = 256;
pub const MAX_COMMAND_ARGS: usize = 64;

/// A supported VS Code deep link or command URI.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum UriTarget {
    File {
        path: PathBuf,
        line: Option<usize>,
        column: Option<usize>,
    },
    Settings {
        query: String,
    },
    Command {
        id: String,
        args: Vec<Value>,
    },
}

/// Parse a `vscode://` deep link or a `command:` URI.
///
/// Supported targets:
/// - `vscode://file/{path}[:line[:column]]`
/// - `vscode://settings/{query}`
/// - `command:{id}[?{json-args}]` and `vscode://command/{id}[?{json-args}]`
pub fn parse_uri(raw: &str) -> Result<UriTarget, String> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Err("empty URI".to_string());
    }
    if raw.len() > MAX_URI_BYTES {
        return Err(format!("URI exceeds {MAX_URI_BYTES} bytes"));
    }
    if raw.chars().any(char::is_control) {
        return Err("URI contains control characters".to_string());
    }
    let parsed: lsp_types::Uri = raw
        .parse()
        .map_err(|err| format!("invalid URI: {err}"))?;
    let scheme = parsed
        .scheme()
        .ok_or_else(|| "URI is missing a scheme".to_string())?;
    if scheme.eq_lowercase("command") {
        return parse_command_uri(parsed.path().as_str(), parsed.query().map(|q| q.as_str()));
    }
    if !scheme.eq_lowercase("vscode") {
        return Err(format!("unsupported URI scheme: {}", scheme.as_str()));
    }
    if parsed.fragment().is_some() {
        return Err("URI fragments are not supported".to_string());
    }
    let authority = parsed
        .authority()
        .map(|authority| authority.as_str())
        .unwrap_or("");
    if authority.eq_ignore_ascii_case("file") {
        if parsed.query().is_some() {
            return Err("file URI must not have a query".to_string());
        }
        return parse_file_uri(parsed.path().as_str());
    }
    if authority.eq_ignore_ascii_case("settings") {
        if parsed.query().is_some() {
            return Err("settings URI must not have a query".to_string());
        }
        return parse_settings_uri(parsed.path().as_str());
    }
    if authority.eq_ignore_ascii_case("command") {
        let path = crate::services::lsp::percent_decode(parsed.path().as_str());
        return parse_command_uri(&path, parsed.query().map(|q| q.as_str()));
    }
    Err(format!("unsupported vscode URI target: {authority}"))
}

fn parse_file_uri(encoded_path: &str) -> Result<UriTarget, String> {
    let decoded = crate::services::lsp::percent_decode(encoded_path);
    if decoded.chars().any(|ch| ch == '\0' || ch.is_control()) {
        return Err("file URI path contains control characters".to_string());
    }
    let (path, line, column) = split_position(&decoded)?;
    if path.is_empty() {
        return Err("file URI is missing a path".to_string());
    }
    let path = normalize_file_path(path);
    if path.is_empty() {
        return Err("file URI is missing a path".to_string());
    }
    Ok(UriTarget::File {
        path: PathBuf::from(path),
        line,
        column,
    })
}

fn parse_settings_uri(encoded_query: &str) -> Result<UriTarget, String> {
    let decoded = crate::services::lsp::percent_decode(encoded_query);
    if decoded.chars().any(char::is_control) {
        return Err("settings URI contains control characters".to_string());
    }
    let query = decoded.trim_start_matches('/').trim().to_string();
    Ok(UriTarget::Settings { query })
}

fn parse_command_uri(
    encoded_path: &str,
    encoded_query: Option<&str>,
) -> Result<UriTarget, String> {
    let decoded = crate::services::lsp::percent_decode(encoded_path);
    let id = decoded.trim_start_matches('/').trim();
    if id.is_empty() {
        return Err("command URI is missing a command id".to_string());
    }
    if id.len() > MAX_COMMAND_ID_BYTES {
        return Err(format!(
            "command URI id exceeds {MAX_COMMAND_ID_BYTES} bytes"
        ));
    }
    if id.chars().any(|ch| ch.is_whitespace() || ch.is_control()) {
        return Err("command URI id contains invalid characters".to_string());
    }
    let mut args = Vec::new();
    if let Some(query) = encoded_query.filter(|query| !query.is_empty()) {
        let decoded_query = crate::services::lsp::percent_decode(query);
        if decoded_query.len() > MAX_URI_BYTES {
            return Err(format!("command URI query exceeds {MAX_URI_BYTES} bytes"));
        }
        // Match VS Code's command-URI behavior: malformed JSON simply yields no
        // arguments, while arrays spread into positional arguments.
        match serde_json::from_str::<Value>(&decoded_query) {
            Ok(Value::Array(items)) => {
                args = items.into_iter().take(MAX_COMMAND_ARGS).collect();
            }
            Ok(value) => args.push(value),
            Err(_) => {}
        }
    }
    Ok(UriTarget::Command {
        id: id.to_string(),
        args,
    })
}

/// Split an optional `:line[:column]` suffix from a decoded path.
fn split_position(text: &str) -> Result<(&str, Option<usize>, Option<usize>), String> {
    let Some((before_colon, last)) = text.rsplit_once(':') else {
        return Ok((text, None, None));
    };
    if last.is_empty() || !last.bytes().all(|b| b.is_ascii_digit()) {
        return Ok((text, None, None));
    }
    let last_number = last
        .parse::<usize>()
        .map_err(|_| "URI position is out of range".to_string())?;
    if last_number == 0 {
        return Err("URI line and column must be >= 1".to_string());
    }
    if let Some((before_line, previous)) = before_colon.rsplit_once(':') {
        if !previous.is_empty() && previous.bytes().all(|b| b.is_ascii_digit()) {
            let line = previous
                .parse::<usize>()
                .map_err(|_| "URI position is out of range".to_string())?;
            if line == 0 {
                return Err("URI line and column must be >= 1".to_string());
            }
            return Ok((before_line, Some(line), Some(last_number)));
        }
    }
    Ok((before_colon, Some(last_number), None))
}

#[cfg(windows)]
fn normalize_file_path(path: &str) -> String {
    let bytes = path.as_bytes();
    if bytes.len() >= 3 && bytes[0] == b'/' && bytes[1].is_ascii_alphabetic() && bytes[2] == b':'
    {
        return path[1..].to_string();
    }
    path.to_string()
}

#[cfg(not(windows))]
fn normalize_file_path(path: &str) -> String {
    path.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_file_uri_with_line_and_column() {
        assert_eq!(
            parse_uri("vscode://file/tmp/project/src/main.rs:12:4").unwrap(),
            UriTarget::File {
                path: PathBuf::from("/tmp/project/src/main.rs"),
                line: Some(12),
                column: Some(4),
            }
        );
        assert_eq!(
            parse_uri("vscode://file/tmp/project/src/main.rs:12").unwrap(),
            UriTarget::File {
                path: PathBuf::from("/tmp/project/src/main.rs"),
                line: Some(12),
                column: None,
            }
        );
        assert_eq!(
            parse_uri("vscode://file/tmp/project/src/main.rs").unwrap(),
            UriTarget::File {
                path: PathBuf::from("/tmp/project/src/main.rs"),
                line: None,
                column: None,
            }
        );
    }

    #[test]
    fn decodes_percent_encoded_file_paths_and_preserves_colons_in_names() {
        assert_eq!(
            parse_uri("vscode://file/tmp/my%20project/a%3Ab.txt:3:2").unwrap(),
            UriTarget::File {
                path: PathBuf::from("/tmp/my project/a:b.txt"),
                line: Some(3),
                column: Some(2),
            }
        );
        assert_eq!(
            parse_uri("vscode://file/tmp/dir:name/file.rs").unwrap(),
            UriTarget::File {
                path: PathBuf::from("/tmp/dir:name/file.rs"),
                line: None,
                column: None,
            }
        );
    }

    #[test]
    fn parses_settings_and_command_uris() {
        assert_eq!(
            parse_uri("vscode://settings/editor.wordWrap").unwrap(),
            UriTarget::Settings {
                query: "editor.wordWrap".to_string(),
            }
        );
        assert_eq!(
            parse_uri("vscode://settings/").unwrap(),
            UriTarget::Settings {
                query: String::new(),
            }
        );
        assert_eq!(
            parse_uri(
                "command:workbench.action.openSettings?%5B%22%40lang%3Ago%20onSave%22%5D"
            )
            .unwrap(),
            UriTarget::Command {
                id: "workbench.action.openSettings".to_string(),
                args: vec![json!("@lang:go onSave")],
            }
        );
        assert_eq!(
            parse_uri("vscode://command/ext.cmd?%7B%22key%22%3A1%7D").unwrap(),
            UriTarget::Command {
                id: "ext.cmd".to_string(),
                args: vec![json!({ "key": 1 })],
            }
        );
        assert_eq!(
            parse_uri("command:workbench.action.closeAllEditors").unwrap(),
            UriTarget::Command {
                id: "workbench.action.closeAllEditors".to_string(),
                args: Vec::new(),
            }
        );
    }

    #[test]
    fn rejects_invalid_and_unsupported_uris() {
        assert!(parse_uri("").unwrap_err().contains("empty"));
        assert!(parse_uri("vscode://file").unwrap_err().contains("missing a path"));
        assert!(parse_uri("vscode://file/tmp/a.rs:0").unwrap_err().contains(">= 1"));
        assert!(parse_uri("vscode://file/tmp/a.rs:5:0").unwrap_err().contains(">= 1"));
        assert!(parse_uri("vscode://unknown/thing").unwrap_err().contains("unsupported"));
        assert!(parse_uri("https://example.com").unwrap_err().contains("unsupported"));
        assert!(parse_uri("vscode://file/tmp/a.rs?x=1").unwrap_err().contains("query"));
        assert!(parse_uri("vscode://file/tmp/a.rs#frag").unwrap_err().contains("fragments"));
        assert!(parse_uri("command:").unwrap_err().contains("command id"));
        assert!(parse_uri("command:foo bar").unwrap_err().contains("invalid"));
        let huge = format!("vscode://file/{}", "a".repeat(MAX_URI_BYTES + 1));
        assert!(parse_uri(&huge).unwrap_err().contains("exceeds"));
    }

    #[test]
    fn command_args_match_view_command_bounds_and_invalid_json_behavior() {
        let (_, args) = match parse_uri("command:ext.cmd?not-json").unwrap() {
            UriTarget::Command { args, .. } => (String::new(), args),
            _ => panic!("expected command"),
        };
        assert!(args.is_empty());

        let many = serde_json::to_string(&vec![0; MAX_COMMAND_ARGS + 5]).unwrap();
        let encoded: String = many
            .bytes()
            .map(|b| {
                if b.is_ascii_alphanumeric() {
                    (b as char).to_string()
                } else {
                    format!("%{b:02X}")
                }
            })
            .collect();
        let args = match parse_uri(&format!("command:ext.cmd?{encoded}")).unwrap() {
            UriTarget::Command { args, .. } => args,
            _ => panic!("expected command"),
        };
        assert_eq!(args.len(), MAX_COMMAND_ARGS);

        let long_id = format!("command:{}", "a".repeat(MAX_COMMAND_ID_BYTES + 1));
        assert!(parse_uri(&long_id).unwrap_err().contains("exceeds"));
    }
}
