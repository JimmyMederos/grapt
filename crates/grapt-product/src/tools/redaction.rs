//! Redaction of private values before any failure text leaves a tool: the
//! inherited secret environment, a call's own credentials, and labelled or
//! token-shaped values are masked, and a protection that cannot be built
//! withholds the text instead of passing it through.

pub(super) fn protection(
    credentials: &[String],
) -> Result<grapt_extensions::mcp::stderr_tail::Tail, &'static str> {
    let mut protection = grapt_extensions::mcp::stderr_tail::Tail::default();
    let mut bytes = 0usize;
    for (index, (name, value)) in std::env::vars_os().enumerate() {
        bytes = bytes.saturating_add(name.len()).saturating_add(value.len());
        if index >= 1024 || bytes > 256 * 1024 {
            return Err("[diagnostic withheld: environment bound]");
        }
        if name
            .to_str()
            .is_some_and(|name| crate::shell_environment::secret_name(name, credentials))
        {
            let Some(value) = value.to_str() else {
                return Err("[diagnostic withheld: private value encoding]");
            };
            protection.protect(value);
        }
    }
    Ok(protection)
}

pub(super) fn sanitise(text: &str, private: &[&str]) -> String {
    let mut protection = protection(&[]);
    if let Ok(tail) = &mut protection {
        for value in private {
            tail.protect(value);
        }
    }
    redact_with(text, &protection, true)
}

pub(super) fn redact(
    text: &str,
    protection: &Result<grapt_extensions::mcp::stderr_tail::Tail, &'static str>,
) -> String {
    redact_with(text, protection, false)
}

/// Mask a helper's report and keep all of it: its bound is the caller's.
/// `credentials` names the variables this workspace reads its keys from.
pub(crate) fn redact_report(text: &str, credentials: &[String]) -> String {
    redact_whole(text, protection(credentials))
}

pub(super) fn redact_whole(
    text: &str,
    protection: Result<grapt_extensions::mcp::stderr_tail::Tail, &'static str>,
) -> String {
    redact(text, &protection.map(|tail| tail.keeping(usize::MAX)))
}

pub(super) fn redact_with(
    text: &str,
    protection: &Result<grapt_extensions::mcp::stderr_tail::Tail, &'static str>,
    prefix: bool,
) -> String {
    let protection = match protection {
        Ok(protection) => protection,
        Err(reason) => return (*reason).to_owned(),
    };
    // Mask unknown but labelled/token-shaped credentials too. Each input is
    // already limited by the tool adapter; replacement precedes tail eviction.
    let mut safe = text.to_owned();
    for pattern in [
        r#"(?i)\b[a-z0-9_-]*(?:authorization|api[_-]?key|token|password|secret|credential|cookie)[a-z0-9_-]*[\s"']*[:=][\s"']*[^\r\n,}\]]+"#,
        r"(?i)\b(?:bearer|basic)\s+[^\s\r\n,}\]]+",
        r"(?i)\b(?:sk-|sk_|ghp_|github_pat_|xox[baprs]-)[a-z0-9_\\-]+",
        r"://[^/\s:@]+:[^/@\s]+@",
    ] {
        let Ok(pattern) = regex::Regex::new(pattern) else {
            return "[diagnostic withheld: redaction unavailable]".into();
        };
        safe = pattern.replace_all(&safe, "[private]").into_owned();
    }
    if prefix {
        protection.sanitise_prefix(&safe)
    } else {
        protection.sanitise_lines(&safe)
    }
}
