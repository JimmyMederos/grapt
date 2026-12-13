//! Shared AWS `config`/`credentials` files and the credential chain a profile names.
//!
//! Parsing follows the shared-file format: an optional UTF-8 byte order mark,
//! `#`/`;` comment lines at any indentation, `[profile name]` sections in
//! `config`, bare `[name]` sections in `credentials`, continuation lines
//! indented deeper than the property they extend, case-insensitive keys, and
//! `credentials` values overriding `config` values for the same profile.
use std::collections::BTreeMap;

type Properties = BTreeMap<String, String>;

#[derive(Debug, Default)]
pub(crate) struct Profiles {
    profiles: BTreeMap<String, Properties>,
    sso_sessions: BTreeMap<String, Properties>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FileKind {
    Config,
    Credentials,
}

/// Where the first credentials in a chain come from.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Base {
    Environment,
    InstanceMetadata,
    Container,
    Static(StaticKey),
    WebIdentity {
        role_arn: String,
        token_file: String,
        session_name: Option<String>,
    },
    Sso(Sso),
}

#[derive(PartialEq, Eq)]
pub(crate) struct StaticKey {
    pub(crate) access_key_id: String,
    pub(crate) secret_access_key: String,
    pub(crate) session_token: Option<String>,
}

impl std::fmt::Debug for StaticKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StaticKey").finish_non_exhaustive()
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Sso {
    pub(crate) session_name: Option<String>,
    pub(crate) region: String,
    pub(crate) start_url: String,
    pub(crate) account_id: String,
    pub(crate) role_name: String,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Role {
    pub(crate) arn: String,
    pub(crate) external_id: Option<String>,
    pub(crate) session_name: Option<String>,
}

/// Base credentials, then each role to assume in order.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Chain {
    pub(crate) base: Base,
    pub(crate) roles: Vec<Role>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ChainError {
    /// Nothing here to load: no profiles, an absent profile, or a profile
    /// with no credential settings. Another source may still apply.
    NotConfigured,
    /// The profile is present but cannot be used as written, including
    /// `credential_process` and `login_session`, which are not supported.
    Invalid,
}

impl Profiles {
    pub(crate) fn parse(config: &str, credentials: &str) -> Result<Self, ChainError> {
        let mut profiles = Self::default();
        profiles.merge(config, FileKind::Config)?;
        profiles.merge(credentials, FileKind::Credentials)?;
        Ok(profiles)
    }

    fn merge(&mut self, text: &str, kind: FileKind) -> Result<(), ChainError> {
        let sections = parse_sections(text)?;
        let prefixed_default = sections
            .iter()
            .any(|(name, _)| split_section(name) == (Some("profile"), "default"));
        for (name, properties) in sections {
            let (prefix, suffix) = split_section(&name);
            let target = match (kind, prefix) {
                (FileKind::Config, None) if suffix == "default" && !prefixed_default => {
                    self.profiles.entry(suffix.to_owned())
                }
                (FileKind::Config, Some("profile")) if identifier(suffix) => {
                    self.profiles.entry(suffix.to_owned())
                }
                (FileKind::Config, Some("sso-session")) if identifier(suffix) => {
                    self.sso_sessions.entry(suffix.to_owned())
                }
                // Other prefixed sections (`services`, ...) carry no credentials.
                (FileKind::Credentials, None) if identifier(suffix) => {
                    self.profiles.entry(suffix.to_owned())
                }
                _ => continue,
            };
            target.or_default().extend(properties);
        }
        Ok(())
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.profiles.is_empty()
    }

    fn profile(&self, name: &str) -> Option<&Properties> {
        self.profiles.get(name)
    }

    /// Resolve `selected` to base credentials and the roles layered on them.
    pub(crate) fn chain(&self, selected: &str) -> Result<Chain, ChainError> {
        if self.is_empty() || (selected == "default" && self.profile("default").is_none()) {
            return Err(ChainError::NotConfigured);
        }
        let mut name = selected;
        let mut visited: Vec<&str> = Vec::new();
        let mut roles = Vec::new();
        // Past the selected profile, a `source_profile` that is absent or holds
        // nothing usable is a broken chain, never a cue to try ambient sources.
        let broken = |error, hops: usize| if hops > 0 { ChainError::Invalid } else { error };
        let base = loop {
            let profile = self
                .profile(name)
                .ok_or_else(|| broken(ChainError::NotConfigured, visited.len()))?;
            if visited.contains(&name) {
                return Err(ChainError::Invalid);
            }
            visited.push(name);
            if visited.len() > 1 {
                if let Ok(key) = static_key(profile) {
                    break Base::Static(key);
                }
            }
            let role = (!profile.contains_key("web_identity_token_file"))
                .then(|| profile.get("role_arn"))
                .flatten();
            let Some(arn) = role else {
                break self
                    .base(profile)
                    .map_err(|error| broken(error, visited.len() - 1))?;
            };
            roles.push(Role {
                arn: arn.clone(),
                external_id: profile.get("external_id").cloned(),
                session_name: profile.get("role_session_name").cloned(),
            });
            match (
                profile.get("source_profile"),
                profile.get("credential_source"),
            ) {
                (Some(source), None) if source != name => name = source,
                (Some(_), None) | (None, Some(_)) => {
                    break self
                        .base(profile)
                        .map_err(|error| broken(error, visited.len() - 1))?
                }
                (Some(_), Some(_)) | (None, None) => return Err(ChainError::Invalid),
            }
        };
        roles.reverse();
        Ok(Chain { base, roles })
    }

    fn base(&self, profile: &Properties) -> Result<Base, ChainError> {
        if let Some(source) = profile.get("credential_source") {
            return match source.as_str() {
                "Environment" => Ok(Base::Environment),
                "Ec2InstanceMetadata" => Ok(Base::InstanceMetadata),
                "EcsContainer" => Ok(Base::Container),
                _ => Err(ChainError::Invalid),
            };
        }
        match (
            profile.get("role_arn"),
            profile.get("web_identity_token_file"),
        ) {
            (Some(role_arn), Some(token_file)) => {
                return Ok(Base::WebIdentity {
                    role_arn: role_arn.clone(),
                    token_file: token_file.clone(),
                    session_name: profile.get("role_session_name").cloned(),
                })
            }
            (None, Some(_)) => return Err(ChainError::Invalid),
            (_, None) => {}
        }
        if let Some(sso) = self.sso(profile)? {
            return Ok(Base::Sso(sso));
        }
        if profile.contains_key("login_session") || profile.contains_key("credential_process") {
            return Err(ChainError::Invalid);
        }
        static_key(profile).map(Base::Static)
    }

    fn sso(&self, profile: &Properties) -> Result<Option<Sso>, ChainError> {
        const KEYS: [&str; 5] = [
            "sso_account_id",
            "sso_region",
            "sso_role_name",
            "sso_start_url",
            "sso_session",
        ];
        if !KEYS.iter().any(|key| profile.contains_key(*key)) {
            return Ok(None);
        }
        let mut region = profile.get("sso_region");
        let mut start_url = profile.get("sso_start_url");
        let session_name = profile.get("sso_session");
        if let Some(session_name) = session_name {
            if region.is_some() || start_url.is_some() {
                return Err(ChainError::Invalid);
            }
            let session = self
                .sso_sessions
                .get(session_name)
                .ok_or(ChainError::Invalid)?;
            region = session.get("sso_region");
            start_url = session.get("sso_start_url");
        }
        let (account_id, role_name) =
            match (profile.get("sso_account_id"), profile.get("sso_role_name")) {
                (Some(account_id), Some(role_name)) => (account_id, role_name),
                // A token-only profile names no role, so it holds no credentials.
                (None, None) => {
                    region.ok_or(ChainError::Invalid)?;
                    start_url.ok_or(ChainError::Invalid)?;
                    return Err(ChainError::NotConfigured);
                }
                (Some(_), None) | (None, Some(_)) => return Err(ChainError::Invalid),
            };
        Ok(Some(Sso {
            session_name: session_name.cloned(),
            region: region.ok_or(ChainError::Invalid)?.clone(),
            start_url: start_url.ok_or(ChainError::Invalid)?.clone(),
            account_id: account_id.clone(),
            role_name: role_name.clone(),
        }))
    }
}

fn static_key(profile: &Properties) -> Result<StaticKey, ChainError> {
    let access_key_id = profile.get("aws_access_key_id");
    let secret_access_key = profile.get("aws_secret_access_key");
    let session_token = profile.get("aws_session_token");
    match (access_key_id, secret_access_key) {
        (Some(access_key_id), Some(secret_access_key)) => Ok(StaticKey {
            access_key_id: access_key_id.clone(),
            secret_access_key: secret_access_key.clone(),
            session_token: session_token.cloned(),
        }),
        (None, None) if session_token.is_none() => Err(ChainError::NotConfigured),
        _ => Err(ChainError::Invalid),
    }
}

/// `[prefix name]` or `[name]`, whitespace-separated.
fn split_section(name: &str) -> (Option<&str>, &str) {
    let name = name.trim_matches(WHITESPACE);
    match name.split_once(WHITESPACE) {
        Some((prefix, suffix)) => (Some(prefix.trim()), suffix.trim()),
        None => (None, name),
    }
}

fn identifier(name: &str) -> bool {
    !name.is_empty()
        && name.chars().all(|character| {
            character.is_ascii_alphanumeric()
                || matches!(character, '_' | '-' | '/' | '.' | '%' | '@' | ':' | '+')
        })
}

const WHITESPACE: [char; 2] = [' ', '\t'];
const COMMENT: [char; 2] = ['#', ';'];

/// Sections in file order, each with its properties. A malformed line makes
/// the whole file unusable rather than silently dropping part of a profile.
fn parse_sections(text: &str) -> Result<Vec<(String, Properties)>, ChainError> {
    let mut sections: Vec<(String, Properties)> = Vec::new();
    let mut current: Option<usize> = None;
    // The property continuation lines extend, and the indentation of its line.
    let mut property: Option<(String, usize)> = None;
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    for line in text.lines() {
        let trimmed = line.trim_matches(WHITESPACE);
        if trimmed.is_empty() || trimmed.starts_with(COMMENT) {
            continue;
        }
        let indent = line.len() - line.trim_start_matches(WHITESPACE).len();
        let continues = property
            .as_ref()
            .is_some_and(|(_, opened)| indent > *opened);
        if !continues && trimmed.starts_with('[') {
            let name = strip_comment(line, false)
                .strip_prefix('[')
                .and_then(|rest| rest.strip_suffix(']'))
                .ok_or(ChainError::Invalid)?;
            let index = match sections.iter().position(|(existing, _)| existing == name) {
                Some(index) => index,
                None => {
                    sections.push((name.to_owned(), Properties::new()));
                    sections.len() - 1
                }
            };
            current = Some(index);
            property = None;
            continue;
        }
        let properties = current
            .and_then(|index| sections.get_mut(index))
            .map(|(_, properties)| properties)
            .ok_or(ChainError::Invalid)?;
        if continues {
            let value = property
                .as_ref()
                .and_then(|(name, _)| properties.get_mut(name))
                .ok_or(ChainError::Invalid)?;
            value.push('\n');
            value.push_str(trimmed);
            continue;
        }
        let (key, value) = strip_comment(line, true)
            .split_once('=')
            .ok_or(ChainError::Invalid)?;
        let key = key.trim_matches(WHITESPACE).to_ascii_lowercase();
        if key.is_empty() {
            return Err(ChainError::Invalid);
        }
        properties.insert(key.clone(), value.trim_matches(WHITESPACE).to_owned());
        property = Some((key, indent));
    }
    Ok(sections)
}

/// Drop a trailing comment. In property lines a comment must follow whitespace,
/// so `#` and `;` inside values such as secrets survive.
fn strip_comment(line: &str, needs_whitespace: bool) -> &str {
    let line = line.trim_matches(WHITESPACE);
    let mut previous_whitespace = false;
    for (index, character) in line.char_indices() {
        if COMMENT.contains(&character) && (previous_whitespace || !needs_whitespace) {
            return line.get(..index).unwrap_or(line).trim_matches(WHITESPACE);
        }
        previous_whitespace = character.is_whitespace();
    }
    line
}

#[cfg(test)]
#[path = "profile_tests.rs"]
mod tests;
