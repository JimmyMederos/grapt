//! Change one MCP declaration while retaining other values and JSONC comments.
use grapt_config::{ConfigValue, Spanned};
use serde_json::Value;

use crate::{bounds, CatalogError, DOCUMENT_BYTES};

/// Why an MCP declaration edit refused; the document on disk is unchanged.
#[derive(Debug, thiserror::Error)]
pub enum EditError {
    #[error("{0}")]
    Bounds(#[from] CatalogError),
    #[error("{0}")]
    Decode(#[from] grapt_config::JsoncError),
    #[error("MCP configuration is not UTF-8")]
    NotUtf8,
    #[error("MCP {0} cannot be encoded")]
    Encode(&'static str),
    #[error("MCP configuration exceeds its document bound")]
    DocumentBound,
    #[error("MCP project approvals must be an object")]
    ApprovalsShape,
    #[error("MCP project approvals exceed their project/server bounds")]
    ApprovalsBound,
    #[error("MCP declaration does not exist in user config")]
    MissingDeclaration,
    #[error("MCP declaration must be an object")]
    DeclarationShape,
    #[error("MCP catalog exceeds 256 servers")]
    CatalogBound,
    #[error("MCP configuration path must be an object")]
    PathShape,
    #[error("MCP configuration edit has no key")]
    EmptyPath,
}

fn decode(bytes: &[u8]) -> Result<Spanned<ConfigValue>, EditError> {
    Ok(grapt_config::decode(bytes, bounds()?)?)
}

pub fn approval(
    bytes: &[u8],
    location: &str,
    name: &str,
    value: Option<&Value>,
) -> Result<Vec<u8>, EditError> {
    let document = decode(bytes)?;
    let mut output = String::from_utf8(bytes.to_vec()).map_err(|_| EditError::NotUtf8)?;
    let encoded = value
        .map(serde_json::to_string)
        .transpose()
        .map_err(|_| EditError::Encode("approval"))?;
    change(
        &mut output,
        &document,
        &["mcpProjectApprovals", location, name],
        encoded.as_deref(),
    )?;
    if output.len() > DOCUMENT_BYTES {
        return Err(EditError::DocumentBound);
    }
    let updated = decode(output.as_bytes())?;
    if let Some(projects) = updated.value().get("mcpProjectApprovals") {
        let projects = projects
            .value()
            .as_object()
            .ok_or(EditError::ApprovalsShape)?;
        if projects.len() > 256
            || projects.iter().any(|(_, servers)| {
                servers
                    .value()
                    .as_object()
                    .is_none_or(|servers| servers.len() > 256)
            })
        {
            return Err(EditError::ApprovalsBound);
        }
    }
    Ok(output.into_bytes())
}

pub fn enabled(bytes: &[u8], name: &str, enabled: bool) -> Result<Vec<u8>, EditError> {
    let document = decode(bytes)?;
    let mcp = document
        .value()
        .get("mcp")
        .ok_or(EditError::MissingDeclaration)?;
    let flat = mcp.value().get("servers").is_none() && mcp.value().get("timeout").is_none();
    let servers = if flat {
        mcp
    } else {
        mcp.value()
            .get("servers")
            .ok_or(EditError::MissingDeclaration)?
    };
    let declaration = servers
        .value()
        .get(name)
        .ok_or(EditError::MissingDeclaration)?;
    if declaration.value().as_object().is_none() {
        return Err(EditError::DeclarationShape);
    }
    let legacy = declaration.value().get("enabled").is_some();
    let mut path = if flat {
        vec!["mcp", name]
    } else {
        vec!["mcp", "servers", name]
    };
    path.push("disabled");
    let mut output = String::from_utf8(bytes.to_vec()).map_err(|_| EditError::NotUtf8)?;
    change(
        &mut output,
        &document,
        &path,
        Some(if enabled { "false" } else { "true" }),
    )?;
    if legacy {
        let document = decode(output.as_bytes())?;
        path.pop();
        path.push("enabled");
        change(
            &mut output,
            &document,
            &path,
            Some(if enabled { "true" } else { "false" }),
        )?;
    }
    if output.len() > DOCUMENT_BYTES {
        return Err(EditError::DocumentBound);
    }
    Ok(output.into_bytes())
}

pub fn server(bytes: &[u8], name: &str, replacement: Option<&Value>) -> Result<Vec<u8>, EditError> {
    let document = decode(bytes)?;
    let mcp = document.value().get("mcp");
    // Keep the legacy flat map readable; new documents use the documented shape.
    let flat = mcp.is_some_and(|value| {
        value.value().get("servers").is_none() && value.value().get("timeout").is_none()
    });
    let path = if flat {
        vec!["mcp", name]
    } else {
        vec!["mcp", "servers", name]
    };
    let replacement = replacement
        .map(serde_json::to_string_pretty)
        .transpose()
        .map_err(|_| EditError::Encode("declaration"))?;
    let mut output = String::from_utf8(bytes.to_vec()).map_err(|_| EditError::NotUtf8)?;
    change(&mut output, &document, &path, replacement.as_deref())?;
    if output.len() > DOCUMENT_BYTES {
        return Err(EditError::DocumentBound);
    }
    let updated = decode(output.as_bytes())?;
    if let Some(mcp) = updated.value().get("mcp") {
        let servers = if flat {
            Some(mcp)
        } else {
            mcp.value().get("servers")
        };
        if servers
            .and_then(|value| value.value().as_object())
            .is_some_and(|servers| servers.len() > 256)
        {
            return Err(EditError::CatalogBound);
        }
    }
    Ok(output.into_bytes())
}

pub fn change(
    text: &mut String,
    object: &Spanned<ConfigValue>,
    path: &[&str],
    replacement: Option<&str>,
) -> Result<(), EditError> {
    let members = object.value().as_object().ok_or(EditError::PathShape)?;
    let Some((key, remaining)) = path.split_first() else {
        return Err(EditError::EmptyPath);
    };
    let index = members
        .iter()
        .position(|(name, _)| name.value().as_str() == *key);
    match index {
        Some(index) if !remaining.is_empty() => {
            change(text, &members[index].1, remaining, replacement)
        }
        Some(index) => {
            let (name, value) = &members[index];
            if let Some(replacement) = replacement {
                text.replace_range(value.span().start()..value.span().end(), replacement);
            } else {
                let end = members
                    .get(index + 1)
                    .map_or(object.span().end() - 1, |(key, _)| key.span().start());
                let after = comma(text, value.span().end(), end);
                let before = if after.is_none() && index > 0 {
                    comma(text, members[index - 1].1.span().end(), name.span().start())
                } else {
                    None
                };
                // Remove a trailing/following separator first so the value's
                // original byte offsets remain valid. Comments are left intact.
                if let Some(comma) = after {
                    text.remove(comma);
                }
                text.replace_range(name.span().start()..value.span().end(), "");
                if let Some(comma) = before {
                    text.remove(comma);
                }
            }
            Ok(())
        }
        None => {
            let Some(mut value) = replacement.map(str::to_owned) else {
                return Ok(());
            };
            for key in remaining.iter().rev() {
                value = format!("{{{}:{value}}}", encode_key(key)?);
            }
            let close = object.span().end() - 1;
            text.insert_str(close, &format!("\n  {}: {value}\n", encode_key(key)?));
            if let Some((_, last)) = members.last() {
                if comma(text, last.span().end(), close).is_none() {
                    text.insert(last.span().end(), ',');
                }
            }
            Ok(())
        }
    }
}

fn encode_key(key: &str) -> Result<String, EditError> {
    serde_json::to_string(key).map_err(|_| EditError::Encode("configuration key"))
}

/// Only trivia separates a parsed value from the next key/closing brace.
fn comma(text: &str, mut index: usize, end: usize) -> Option<usize> {
    let bytes = text.as_bytes();
    while index < end {
        match bytes.get(index..index + 2) {
            Some(b"//") => {
                index += 2;
                while index < end && bytes[index] != b'\n' {
                    index += 1;
                }
            }
            Some(b"/*") => {
                index += 2;
                while index + 1 < end && &bytes[index..index + 2] != b"*/" {
                    index += 1;
                }
                index += 2;
            }
            _ if bytes[index] == b',' => return Some(index),
            _ => index += 1,
        }
    }
    None
}
