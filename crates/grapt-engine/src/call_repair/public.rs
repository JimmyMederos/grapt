//! Validate historical hints against the same closed names used to compose
//! them. Unknown calls have no reserved identity, so never accept a free-form
//! suffix, even on a local, pre-permission failure.
use super::{ToolSchemas, MAX_LISTED};
use crate::tool_lens::{diagnostic_spellings, refusal};

impl ToolSchemas {
    pub fn is_public_refusal(&self, tool: &str, detail: &str) -> bool {
        let known = |name: &str| {
            self.builtin_names.iter().any(|builtin| {
                diagnostic_spellings(builtin)
                    .iter()
                    .any(|(wire, _)| *wire == name)
            })
        };
        if matches!(
            detail,
            "tool preparation failed: provider requested an unknown tool"
                | "requested tool is not available in this tool surface"
        ) {
            return true;
        }
        if let Some(names) = detail
            .strip_prefix("provider requested an unknown tool (did you mean ")
            .and_then(|text| text.strip_suffix("?)"))
        {
            return quoted_list(names, MAX_LISTED, known);
        }
        if let Some(names) = detail.strip_prefix(
            "requested tool is not available in this tool surface; advertised tools: ",
        ) {
            return quoted_list(names, 16, known);
        }
        let Some(fields) = self.builtin(tool).or_else(|| self.repeat_only(tool)) else {
            return false;
        };
        if matches!(detail, "tool input is invalid: a parameter is repeated"
            | "tool input is invalid: conflicting alias and canonical parameters; pass only the advertised parameter name"
            | "tool input exceeds the product size bound after decoding") {
            return true;
        }
        if matches!(
            (tool, detail),
            ("read", refusal::START_LINE | refusal::END_LINE)
                | ("write", refusal::WRITE_OBJECT | refusal::OVERWRITE)
                | ("shell", refusal::WAIT)
                | (_, refusal::ENCODING)
        ) {
            return true;
        }
        let Some((parts, signature)) = detail
            .strip_prefix("tool input is invalid: ")
            .and_then(|text| text.rsplit_once("; "))
        else {
            return false;
        };
        let Some((display, parameters)) = signature.split_once(" takes: ") else {
            return false;
        };
        diagnostic_spellings(tool).iter().any(|(wire, renames)| {
            let parameter = |name: &str| {
                renames.iter().any(|(_, alias)| name == *alias)
                    || fields.kinds.contains_key(name)
                    || (*wire == "write_file" && name == "Overwrite")
            };
            display == *wire
                && parameters.split(", ").all(parameter)
                && parts.split("; ").all(|part| valid_part(part, parameter))
        })
    }
}

fn quoted_list(list: &str, limit: usize, known: impl Fn(&str) -> bool) -> bool {
    list.strip_prefix('`')
        .and_then(|s| s.strip_suffix('`'))
        .is_some_and(|names| {
            names
                .split("`, `")
                .enumerate()
                .all(|(i, name)| i < limit && known(name))
        })
}

fn valid_part(part: &str, parameter: impl Fn(&str) -> bool) -> bool {
    if part == "a parameter is repeated" {
        return true;
    }
    if let Some(name) = part
        .strip_prefix("missing required parameter `")
        .and_then(|s| s.strip_suffix('`'))
    {
        return parameter(name);
    }
    let Some((count, rest)) = part.split_once(" unknown parameter") else {
        return false;
    };
    let Ok(count) = count.parse::<std::num::NonZeroU32>() else {
        return false;
    };
    let Some(rest) = rest.strip_prefix(if count.get() == 1 { "" } else { "s" }) else {
        return false;
    };
    rest.is_empty()
        || rest
            .strip_prefix(" (did you mean ")
            .and_then(|s| s.strip_suffix("?)"))
            .is_some_and(|names| quoted_list(names, MAX_LISTED, parameter))
}
