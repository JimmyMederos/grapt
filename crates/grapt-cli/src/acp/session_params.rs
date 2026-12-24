//! Parameter validation, placement comparison, and MCP declaration decoding for ACP sessions.

use std::path::Path;

use serde_json::{json, Map, Value};

use super::session_state::McpRegistration;
use super::RpcFault;

pub(super) fn cwd(params: &Value) -> Result<String, RpcFault> {
    let value = required_string(params, "cwd")?;
    if !Path::new(value).is_absolute() {
        return Err(RpcFault::invalid_params("cwd must be absolute"));
    }
    Ok(value.to_owned())
}

pub(super) fn same_durable_cwd(actual: &str, requested: &str) -> bool {
    if same_durable_cwd_for(actual, requested, grapt_types::Platform::host()) {
        return true;
    }
    matches!(
        (std::fs::canonicalize(actual), std::fs::canonicalize(requested)),
        (Ok(actual), Ok(requested)) if actual == requested
    )
}

fn same_durable_cwd_for(actual: &str, requested: &str, platform: grapt_types::Platform) -> bool {
    if actual == requested {
        return true;
    }
    let (Ok(actual_ref), Ok(requested_ref)) = (
        grapt_types::LocationRef::on(platform, actual, None),
        grapt_types::LocationRef::on(platform, requested, None),
    ) else {
        return false;
    };
    if actual_ref.canonical_id() == requested_ref.canonical_id() {
        return true;
    }
    match platform {
        grapt_types::Platform::Windows => normalize_windows_directory(actual_ref.directory())
            .eq_ignore_ascii_case(&normalize_windows_directory(requested_ref.directory())),
        grapt_types::Platform::Posix => {
            trim_posix_trailing_slash(actual_ref.directory())
                == trim_posix_trailing_slash(requested_ref.directory())
        }
    }
}

fn trim_posix_trailing_slash(directory: &str) -> &str {
    let trimmed = directory.trim_end_matches('/');
    if trimmed.is_empty() {
        "/"
    } else {
        trimmed
    }
}

fn normalize_windows_directory(directory: &str) -> String {
    let normalized = if directory
        .get(..8)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("//?/UNC/"))
    {
        format!("//{}", &directory[8..])
    } else if let Some(local) = directory.strip_prefix("//?/") {
        let bytes = local.as_bytes();
        if bytes.len() >= 3
            && bytes[0].is_ascii_alphabetic()
            && bytes[1] == b':'
            && bytes[2] == b'/'
        {
            local.to_owned()
        } else {
            directory.to_owned()
        }
    } else {
        directory.to_owned()
    };
    let trimmed = normalized.trim_end_matches('/');
    if trimmed.is_empty() {
        "/".to_owned()
    } else if trimmed.len() == 2 && trimmed.as_bytes()[1] == b':' {
        format!("{trimmed}/")
    } else {
        trimmed.to_owned()
    }
}

pub(super) fn mcp_servers(
    params: &Value,
    required: bool,
) -> Result<Vec<McpRegistration>, RpcFault> {
    let servers = match params.get("mcpServers") {
        Some(Value::Array(servers)) => servers,
        None if !required => return Ok(Vec::new()),
        _ => return Err(RpcFault::invalid_params("mcpServers must be an array")),
    };
    if servers.len() > 256 {
        return Err(RpcFault::invalid_params(
            "mcpServers exceeds its 256-server bound",
        ));
    }
    let servers = servers
        .iter()
        .map(mcp_server)
        .collect::<Result<Vec<_>, _>>()?;
    let mut names = std::collections::BTreeSet::new();
    match servers.iter().find(|server| !names.insert(&server.name)) {
        Some(repeated) => Err(RpcFault::invalid_params(format!(
            "mcpServers names {} more than once",
            repeated.name
        ))),
        None => Ok(servers),
    }
}

fn mcp_server(value: &Value) -> Result<McpRegistration, RpcFault> {
    let fields = value
        .as_object()
        .ok_or_else(|| RpcFault::invalid_params("each MCP server must be an object"))?;
    let name = bounded_string(fields, "name", 1_024)?.to_owned();
    let config = match fields.get("type") {
        None => {
            exact_keys(fields, &["name", "command", "args", "env"])?;
            stdio(fields)?
        }
        Some(Value::String(kind)) if kind == "stdio" => {
            exact_keys(fields, &["type", "name", "command", "args", "env"])?;
            stdio(fields)?
        }
        Some(Value::String(kind)) if kind == "http" => {
            exact_keys(fields, &["type", "name", "url", "headers"])?;
            let url = bounded_string(fields, "url", 4_096)?;
            let parsed = url::Url::parse(url)
                .map_err(|_| RpcFault::invalid_params("MCP HTTP URL is invalid"))?;
            if !matches!(parsed.scheme(), "http" | "https") {
                return Err(RpcFault::invalid_params(
                    "MCP HTTP URL must use HTTP or HTTPS",
                ));
            }
            let headers = name_value_map(fields, "headers")?;
            json!({"type":"remote", "url":parsed.to_string(), "headers":headers, "oauth":false})
        }
        Some(Value::String(kind)) if matches!(kind.as_str(), "sse" | "acp") => {
            return Err(RpcFault::invalid_params(format!(
                "MCP transport {kind} is not supported"
            )))
        }
        _ => return Err(RpcFault::invalid_params("MCP server type is invalid")),
    };
    Ok(McpRegistration { name, config })
}

/// A stdio server: its command line and environment, run locally.
fn stdio(fields: &Map<String, Value>) -> Result<Value, RpcFault> {
    let command = bounded_string(fields, "command", 32_768)?;
    let args = string_pairs(fields, "args", false, 128)?;
    let env = name_value_map(fields, "env")?;
    let mut argv = Vec::with_capacity(args.len().saturating_add(1));
    argv.push(Value::String(command.to_owned()));
    argv.extend(args.into_iter().map(Value::String));
    Ok(json!({"type":"local", "command":argv, "environment":env}))
}

/// Refuse fields outside `allowed`; ACP's `_meta` extension is always allowed.
fn exact_keys(fields: &Map<String, Value>, allowed: &[&str]) -> Result<(), RpcFault> {
    if fields
        .keys()
        .all(|key| key == "_meta" || allowed.contains(&key.as_str()))
    {
        Ok(())
    } else {
        Err(RpcFault::invalid_params(
            "MCP server contains an unknown field",
        ))
    }
}

fn bounded_string<'a>(
    fields: &'a Map<String, Value>,
    key: &'static str,
    maximum: usize,
) -> Result<&'a str, RpcFault> {
    fields
        .get(key)
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty() && value.len() <= maximum)
        .ok_or_else(|| {
            RpcFault::invalid_params(format!(
                "MCP {key} must be a non-empty string within {maximum} bytes"
            ))
        })
}

fn string_pairs(
    fields: &Map<String, Value>,
    key: &'static str,
    optional: bool,
    maximum: usize,
) -> Result<Vec<String>, RpcFault> {
    let Some(value) = fields.get(key) else {
        return if optional {
            Ok(Vec::new())
        } else {
            Err(RpcFault::invalid_params(format!("MCP {key} is required")))
        };
    };
    let rows = value
        .as_array()
        .filter(|rows| rows.len() <= maximum)
        .ok_or_else(|| RpcFault::invalid_params(format!("MCP {key} must be a bounded array")))?;
    rows.iter()
        .map(|value| {
            value
                .as_str()
                .filter(|value| value.len() <= 32_768)
                .map(str::to_owned)
                .ok_or_else(|| RpcFault::invalid_params(format!("MCP {key} entry is invalid")))
        })
        .collect()
}

fn name_value_map(
    fields: &Map<String, Value>,
    key: &'static str,
) -> Result<Map<String, Value>, RpcFault> {
    let rows = fields
        .get(key)
        .and_then(Value::as_array)
        .filter(|rows| rows.len() <= 256)
        .ok_or_else(|| RpcFault::invalid_params(format!("MCP {key} must be a bounded array")))?;
    let mut result = Map::new();
    for row in rows {
        let pair = row
            .as_object()
            .ok_or_else(|| RpcFault::invalid_params(format!("MCP {key} entry is invalid")))?;
        exact_keys(pair, &["name", "value"])?;
        let name = bounded_string(pair, "name", 1_024)?;
        let value = bounded_string(pair, "value", 32_768)?;
        result.insert(name.to_owned(), Value::String(value.to_owned()));
    }
    Ok(result)
}

pub(super) fn object(value: &Value) -> Result<(), RpcFault> {
    if value.is_object() {
        Ok(())
    } else {
        Err(RpcFault::invalid_params("parameters must be an object"))
    }
}

pub(super) fn record(value: &Value) -> Result<&Value, RpcFault> {
    value
        .get("data")
        .filter(|value| value.is_object())
        .ok_or_else(|| RpcFault::internal("ordinary session response is malformed"))
}

pub(super) fn session_cwd(value: &Value) -> Result<String, RpcFault> {
    value
        .get("location")
        .and_then(|location| location.get("directory"))
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| RpcFault::internal("session placement is malformed"))
}

pub(super) fn required_string<'a>(
    value: &'a Value,
    key: &'static str,
) -> Result<&'a str, RpcFault> {
    object(value)?;
    value
        .get(key)
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| RpcFault::invalid_params(format!("{key} must be a non-empty string")))
}

pub(super) fn nullable_string<'a>(
    value: &'a Value,
    key: &'static str,
) -> Result<Option<&'a str>, RpcFault> {
    match value.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) => Ok(Some(value)),
        Some(_) => Err(RpcFault::invalid_params(format!(
            "{key} must be a string or null"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::mcp_servers;
    use serde_json::json;

    #[test]
    fn acp_mcp_servers_translate_both_supported_shapes_and_escape_names() {
        let result = mcp_servers(
            &json!({"mcpServers":[
                {"name":"tools", "command":"runner", "args":["serve"],
                 "env":[{"name":"TOKEN", "value":"private"}]},
                {"type":"http", "name":"docs/api", "url":"https://example.com/mcp",
                 "headers":[{"name":"Authorization", "value":"Bearer private"}]}
            ]}),
            true,
        );
        let Ok(servers) = result else {
            panic!("valid MCP declarations were refused: {result:?}");
        };
        assert_eq!(servers.len(), 2);
        assert_eq!(
            servers[0].config,
            json!({"type":"local", "command":["runner","serve"], "environment":{"TOKEN":"private"}})
        );
        assert_eq!(
            servers[1].config,
            json!({"type":"remote", "url":"https://example.com/mcp", "headers":{"Authorization":"Bearer private"}, "oauth":false})
        );
        assert_eq!(servers[1].name, "docs/api");
    }

    #[test]
    fn typed_stdio_servers_and_meta_fields_are_accepted() {
        let result = mcp_servers(
            &json!({"mcpServers":[
                {"type":"stdio", "name":"tools", "command":"runner", "args":["serve"],
                 "env":[{"name":"TOKEN", "value":"private", "_meta":{}}], "_meta":{"trace":1}},
                {"type":"http", "name":"docs", "url":"https://example.com/mcp",
                 "headers":[{"name":"X", "value":"y", "_meta":{}}], "_meta":{}}
            ]}),
            true,
        );
        let Ok(servers) = result else {
            panic!("ACP MCP declarations with _meta were refused: {result:?}");
        };
        assert_eq!(
            servers[0].config,
            json!({"type":"local", "command":["runner","serve"], "environment":{"TOKEN":"private"}})
        );
        assert_eq!(servers[1].config["headers"], json!({"X":"y"}));
    }

    #[test]
    fn unsupported_or_open_mcp_shapes_are_refused_before_remote_effects() {
        for value in [
            json!({"mcpServers":[
                {"name":"twice", "command":"runner", "args":[], "env":[]},
                {"type":"http", "name":"twice", "url":"https://example.com", "headers":[]}
            ]}),
            json!({"mcpServers":[{"type":"websocket", "name":"odd", "url":"https://example.com"}]}),
            json!({"mcpServers":[{"type":7, "name":"odd", "command":"runner", "args":[], "env":[]}]}),
            json!({"mcpServers":[{"type":"stdio", "name":"local", "args":[], "env":[]}]}),
            json!({"mcpServers":[{"type":"stdio", "name":"local", "command":"runner", "args":[], "env":[], "url":"https://example.com"}]}),
            json!({"mcpServers":[{"type":"stdio", "name":"local", "command":"runner", "args":[], "env":[{"name":"A", "value":"b", "extra":1}]}]}),
            json!({"mcpServers":[{"type":"sse", "name":"legacy", "url":"https://example.com"}]}),
            json!({"mcpServers":[{"type":"http", "name":"open", "url":"https://example.com", "headers":[], "extra":true}]}),
            json!({"mcpServers":[{"name":"local", "command":"runner", "args":[], "env":[], "extra":true}]}),
        ] {
            assert!(mcp_servers(&value, true).is_err());
        }
    }

    #[test]
    fn windows_durable_cwd_matches_separators_case_and_trailing_slashes() {
        use grapt_types::Platform;

        let win = |drive: char, sep: char, rest: &str| format!("{drive}:{sep}{rest}");
        let verbatim = |drive: char, rest: &str| format!("//?/{drive}:/{rest}");
        let canonical = win('D', '/', "work");

        assert!(super::same_durable_cwd_for(
            &canonical,
            &win('D', '\\', "work"),
            Platform::Windows
        ));
        assert!(super::same_durable_cwd_for(
            &canonical,
            &win('d', '\\', "work"),
            Platform::Windows
        ));
        assert!(super::same_durable_cwd_for(
            &canonical,
            &win('D', '\\', "work\\"),
            Platform::Windows
        ));
        assert!(super::same_durable_cwd_for(
            &win('D', '/', ""),
            &win('d', '\\', ""),
            Platform::Windows
        ));
        assert!(super::same_durable_cwd_for(
            &verbatim('D', "project"),
            &win('D', '\\', "project"),
            Platform::Windows
        ));
        assert!(super::same_durable_cwd_for(
            &verbatim('D', ""),
            &win('d', '\\', ""),
            Platform::Windows
        ));
        assert!(super::same_durable_cwd_for(
            "//?/UNC/server/share",
            r"\\server\share\",
            Platform::Windows
        ));
        assert!(super::same_durable_cwd_for(
            "//?/UnC/server/share",
            r"\\server\share\",
            Platform::Windows
        ));
        assert!(!super::same_durable_cwd_for(
            &format!("//?/{}:", 'D'),
            &win('D', '/', ""),
            Platform::Windows
        ));
        assert!(super::same_durable_cwd_for(
            "//server/share",
            r"\\server\share\",
            Platform::Windows
        ));
        assert!(!super::same_durable_cwd_for(
            &canonical,
            &win('D', '/', "other"),
            Platform::Windows
        ));
    }

    #[test]
    fn posix_durable_cwd_preserves_backslashes_and_case() {
        use grapt_types::Platform;

        assert!(super::same_durable_cwd_for(
            "/tmp/a/b",
            "/tmp/a/b",
            Platform::Posix
        ));
        assert!(super::same_durable_cwd_for(
            "/tmp/a/b",
            "/tmp/a/b/",
            Platform::Posix
        ));
        assert!(!super::same_durable_cwd_for(
            "/tmp/a/b",
            r"/tmp/a\b",
            Platform::Posix
        ));
        assert!(!super::same_durable_cwd_for(
            "/tmp/a",
            "/tmp/A",
            Platform::Posix
        ));
        assert!(!super::same_durable_cwd_for(
            "/tmp/a",
            "/tmp/b",
            Platform::Posix
        ));
    }

    #[test]
    fn same_durable_cwd_canonicalizes_equivalent_paths_on_disk(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let scratch = crate::testfs::ScratchDir::new("acp-cwd-canon")?;
        let real = scratch.join("real");
        let other = scratch.join("other");
        std::fs::create_dir(&real)?;
        std::fs::create_dir(&other)?;
        let dotted = real.join(".");
        assert!(super::same_durable_cwd(
            real.to_str().ok_or("utf-8 real path")?,
            dotted.to_str().ok_or("utf-8 dotted path")?,
        ));
        assert!(!super::same_durable_cwd(
            real.to_str().ok_or("utf-8 real path")?,
            other.to_str().ok_or("utf-8 other path")?,
        ));
        #[cfg(unix)]
        {
            let link = scratch.join("link");
            std::os::unix::fs::symlink(&real, &link)?;
            assert!(super::same_durable_cwd(
                real.to_str().ok_or("utf-8 real path")?,
                link.to_str().ok_or("utf-8 link path")?,
            ));
        }
        Ok(())
    }
}
