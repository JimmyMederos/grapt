//! Safe refusal details: fixed operations and numeric facts, never exception text.
use std::io;

#[derive(Debug)]
struct ProtectionRefusal {
    code: &'static str,
    windows: WindowsFailure,
}
impl std::fmt::Display for ProtectionRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "operation={}", self.code)?;
        self.windows.fmt(f)?;
        Ok(())
    }
}
impl std::error::Error for ProtectionRefusal {}

/// A fixed diagnostic code; never includes operating-system exception text.
pub fn failure_code(error: &io::Error) -> &'static str {
    if super::bus_refusal(error).is_some() {
        return "bus-address";
    }
    refusal(error).map_or("io", |refusal| refusal.code)
}

/// Redacted protection details suitable for user-facing storage refusals.
/// Missing observations remain unavailable, rather than implying a loaded profile.
pub fn failure_diagnostic(error: &io::Error) -> String {
    if let Some(bus) = super::bus_refusal(error) {
        // Fixed text with its own repair step, never the variable's value.
        format!("{:?} ({})", error.kind(), bus.guidance())
    } else if let Some(refusal) = refusal(error) {
        format!("{:?} ({refusal})", error.kind())
    } else {
        format!("{:?} (operation=io)", error.kind())
    }
}

fn refusal(error: &io::Error) -> Option<&ProtectionRefusal> {
    error.get_ref().and_then(|inner| inner.downcast_ref())
}

#[derive(Debug, Default)]
pub(super) struct WindowsFailure {
    win32_code: Option<u16>,
    code_source: Option<CodeSource>,
    profile_loaded: Option<bool>,
}

#[derive(Debug)]
#[cfg_attr(
    not(any(windows, test)),
    expect(dead_code, reason = "only Windows refusals carry a native code")
)]
enum CodeSource {
    Native,
    Hresult,
}

impl WindowsFailure {
    /// A failed native call's code, labelled by its form: a Win32 code as
    /// itself, a Win32-derived HRESULT by its Win32 code, and any other value
    /// as unavailable. `profile_loaded` is the user's hive observation.
    #[cfg(any(windows, test))]
    pub(super) fn observed(os_code: Option<i32>, profile_loaded: Option<bool>) -> Self {
        let code = os_code.map(i32::cast_unsigned);
        let (win32_code, code_source) = match code.map(|code| (code, u16::try_from(code))) {
            Some((_, Ok(code))) => (Some(code), Some(CodeSource::Native)),
            Some((code, Err(_))) if code & 0xFFFF_0000 == 0x8007_0000 => {
                (u16::try_from(code & 0xFFFF).ok(), Some(CodeSource::Hresult))
            }
            _ => (None, None),
        };
        Self {
            win32_code,
            code_source,
            profile_loaded,
        }
    }
}

impl std::fmt::Display for WindowsFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match (&self.code_source, self.win32_code) {
            (Some(source), Some(code)) => {
                let source = match source {
                    CodeSource::Native => "native",
                    CodeSource::Hresult => "HRESULT",
                };
                write!(f, ", win32={code} ({source})")?;
            }
            _ => f.write_str(", win32=unavailable")?,
        }
        let profile = match self.profile_loaded {
            Some(true) => "loaded",
            Some(false) => "unloaded",
            None => "unavailable",
        };
        write!(f, ", user-profile-hive={profile}")
    }
}

#[cfg(any(windows, test))]
pub(super) fn windows_refusal(code: &str, windows: WindowsFailure) -> io::Error {
    if windows.win32_code.is_some() != windows.code_source.is_some() {
        return io::Error::other("inconsistent Windows protection diagnostic");
    }
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        ProtectionRefusal {
            code: refusal_code(code),
            windows,
        },
    )
}

/// A refusal with `code` and no Windows facts, for tests of its reporting.
#[cfg(test)]
pub(crate) fn test_refusal(code: &str) -> io::Error {
    windows_refusal(code, WindowsFailure::default())
}

#[cfg(any(windows, test))]
fn refusal_code(code: &str) -> &'static str {
    match code {
        "request" => "request",
        "seal" => "seal",
        "open" => "open",
        "type" => "type",
        "owner" => "owner",
        "foreign-write" => "foreign-write",
        "verification" => "verification",
        "acl-read" => "acl-read",
        "acl-write" => "acl-write",
        "operation" => "operation",
        _ => "child-failed",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_refusals_keep_the_code_its_numeric_form_and_profile_state() {
        let hresult = 0x8007_0005_u32.cast_signed();
        for (code, profile, detail) in [
            (
                Some(5),
                Some(true),
                "win32=5 (native), user-profile-hive=loaded",
            ),
            (
                Some(hresult),
                Some(false),
                "win32=5 (HRESULT), user-profile-hive=unloaded",
            ),
            (
                Some(0x8009_000B_u32.cast_signed()),
                None,
                "win32=unavailable, user-profile-hive=unavailable",
            ),
            (
                Some(-1),
                Some(false),
                "win32=unavailable, user-profile-hive=unloaded",
            ),
            (
                None,
                Some(true),
                "win32=unavailable, user-profile-hive=loaded",
            ),
        ] {
            let error = windows_refusal("acl-write", WindowsFailure::observed(code, profile));
            assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
            assert_eq!(failure_code(&error), "acl-write");
            assert!(failure_diagnostic(&error).contains(&format!("operation=acl-write, {detail}")));
        }
        const PRIVATE: &str = "C:/private/account SYNTHETIC_CREDENTIAL_NOT_VALID";
        let ordinary = io::Error::new(io::ErrorKind::PermissionDenied, PRIVATE);
        assert_eq!(failure_code(&ordinary), "io");
        let untrusted = windows_refusal(PRIVATE, WindowsFailure::observed(Some(5), None));
        assert_eq!(failure_code(&untrusted), "child-failed");
        for text in [
            failure_diagnostic(&ordinary),
            untrusted.to_string(),
            format!("{untrusted:?}"),
            failure_diagnostic(&untrusted),
        ] {
            assert!(!text.contains("SYNTHETIC_CREDENTIAL_NOT_VALID"));
        }
    }
}
