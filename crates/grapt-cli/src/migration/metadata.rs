//! The same bounded YAML grammar used by the native Markdown catalog.
use crate::migration::MigrationError;
use yaml_rust2::{
    parser::{Event, Parser},
    Yaml, YamlLoader,
};

fn mapping(text: &str) -> Result<Option<Yaml>, MigrationError> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut lines = text.split_inclusive('\n');
    let first = lines.next().unwrap_or("");
    if first.trim_end_matches(['\r', '\n']) != "---" {
        return Ok(None);
    }
    let start = first.len();
    let mut end = start;
    let mut boundary = None;
    for line in lines {
        if line.trim_end_matches(['\r', '\n']) == "---" {
            boundary = Some(end);
            break;
        }
        end += line.len();
        if end - start > 32 * 1024 {
            return Err(MigrationError::RuleFrontmatterTooLarge);
        }
    }
    let raw = &text[start..boundary.ok_or(MigrationError::MissingRuleFrontmatterDelimiter)?];
    if raw.trim().is_empty() {
        return Ok(None);
    }
    let mut parser = Parser::new_from_str(raw);
    let mut depth = 0usize;
    let mut ended = false;
    for _ in 0..2048 {
        match parser
            .next_token()
            .map_err(MigrationError::RuleFrontmatterMalformed)?
            .0
        {
            Event::StreamEnd => {
                ended = true;
                break;
            }
            Event::Alias(_) => return Err(MigrationError::UnsupportedRuleFrontmatterAlias),
            Event::MappingStart(_, _) | Event::SequenceStart(_, _) => {
                depth += 1;
                if depth > 16 {
                    return Err(MigrationError::RuleFrontmatterExceedsDepth);
                }
            }
            Event::MappingEnd | Event::SequenceEnd => {
                depth = depth
                    .checked_sub(1)
                    .ok_or(MigrationError::InvalidRuleFrontmatterDepth)?;
            }
            _ => {}
        }
    }
    if !ended {
        return Err(MigrationError::RuleFrontmatterExceedsParserEvents);
    }
    let mut documents = YamlLoader::load_from_str(raw)
        .map_err(MigrationError::RuleFrontmatterMalformedRepeatsKey)?;
    if documents.len() != 1 {
        return Err(MigrationError::ExpectedSingleRuleFrontmatterMapping);
    }
    let metadata = documents
        .pop()
        .ok_or(MigrationError::RuleFrontmatterMappingAbsent)?;
    if metadata.as_hash().is_none() {
        return Err(MigrationError::ExpectedRuleFrontmatterMapping);
    }
    Ok(Some(metadata))
}

pub(super) fn agent_name(text: &str) -> Result<String, MigrationError> {
    let metadata = mapping(text)?.ok_or(MigrationError::ClaudeAgentFrontmatterMissing)?;
    let name = metadata["name"]
        .as_str()
        .ok_or(MigrationError::ClaudeAgentNameMissing)?;
    if name.is_empty() || name.len() > 128 || name.chars().any(char::is_control) {
        return Err(MigrationError::InvalidClaudeAgentName);
    }
    Ok(name.to_owned())
}

pub(super) fn scoped(text: &str) -> Result<bool, MigrationError> {
    let Some(metadata) = mapping(text)? else {
        return Ok(false);
    };
    let patterns = match (&metadata["paths"], &metadata["globs"]) {
        (Yaml::BadValue, Yaml::BadValue) => return Ok(false),
        (patterns, Yaml::BadValue) | (Yaml::BadValue, patterns) => patterns,
        _ => return Err(MigrationError::ConflictingRulePathsAndGlobs),
    };
    let patterns = match patterns {
        Yaml::String(pattern) => vec![pattern.as_str()],
        Yaml::Array(patterns) => patterns
            .iter()
            .map(|pattern| {
                pattern
                    .as_str()
                    .ok_or(MigrationError::RulePatternsNotStrings)
            })
            .collect::<Result<Vec<_>, _>>()?,
        _ => return Err(MigrationError::InvalidRulePaths),
    };
    if patterns.is_empty()
        || patterns.len() > 64
        || patterns.iter().any(|pattern| {
            pattern.is_empty()
                || pattern.len() > 1024
                || pattern.starts_with(['/', '!', '~'])
                || pattern.contains(['\\', ':', '\0'])
                || pattern.split('/').any(|part| part == "..")
        })
    {
        return Err(MigrationError::InvalidRulePatterns);
    }
    for pattern in patterns {
        globset::GlobBuilder::new(pattern)
            .literal_separator(true)
            .backslash_escape(false)
            .build()
            .map_err(MigrationError::RuleGlobMalformed)?;
    }
    Ok(true)
}
