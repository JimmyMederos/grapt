//! Native Windows short names for path-authority regressions; tests only.
use std::path::Path;

/// The native regression measures a real short basename, without changing volume policy.
pub fn short_alias(target: &Path) -> Result<Option<std::path::PathBuf>, String> {
    let text = target.to_str().ok_or("short-name target is not UTF-8")?;
    let ordinary = text.strip_prefix(r"\\?\").unwrap_or(text);
    let command = format!("for %I in (\"{ordinary}\") do @echo %~sI");
    use std::os::windows::process::CommandExt;
    let output = std::process::Command::new(
        std::env::var_os("ComSpec").ok_or("native cmd location unavailable")?,
    )
    .args(["/D", "/C"])
    .raw_arg(&command)
    .output()
    .map_err(|e| e.to_string())?;
    if !output.status.success() || output.stdout.len() > 8192 {
        return Err("native full-file short-name lookup did not complete".into());
    }
    let short = String::from_utf8(output.stdout).map_err(|e| e.to_string())?;
    let short = std::path::PathBuf::from(short.trim());
    let name = |path: &Path| {
        path.file_name()
            .and_then(|name| name.to_str())
            .map(str::to_owned)
            .ok_or("native short name has no filename")
    };
    if name(&short)?.eq_ignore_ascii_case(&name(target)?) {
        eprintln!("SEC-WIN-PREFIX short-file: not measured; file has no alternate short basename");
        return Ok(None);
    }
    assert_eq!(
        same_file::Handle::from_path(&short).map_err(|e| e.to_string())?,
        same_file::Handle::from_path(target).map_err(|e| e.to_string())?,
        "short alias changed object"
    );
    Ok(Some(short))
}
