//! Package the pinned grammars before runtime.
//! The grammars ship as one syntax set: syntect already compresses each
//! grammar's contexts inside the dump and expands only the ones a fence
//! uses, so one set carries every shared dependency exactly once.
use std::{error::Error, fs, path::PathBuf};

const MAX_GRAMMAR_COUNT: usize = 1024;
const MAX_GRAMMAR_BYTES: u64 = 2 * 1024 * 1024;
const REQUIRED_SYNTAX_TOKENS: &[&str] = &["rs", "py", "js", "ts", "json", "sh", "md"];

fn main() -> Result<(), Box<dyn Error>> {
    println!("cargo:rerun-if-changed=build.rs");
    let out = PathBuf::from(std::env::var_os("OUT_DIR").ok_or("Missing OUT_DIR")?);
    let grammars = two_face::syntax::extra_newlines();
    if grammars.syntaxes().len() > MAX_GRAMMAR_COUNT {
        return Err("Grammar count exceeds bound".into());
    }
    if grammars.find_syntax_plain_text().name != "Plain Text" {
        return Err("Missing plain grammar".into());
    }
    for token in REQUIRED_SYNTAX_TOKENS {
        if grammars.find_syntax_by_token(token).is_none() {
            return Err(format!("Missing required bundled syntax token: {token}").into());
        }
    }
    let destination = out.join("grammars.bin");
    syntect::dumps::dump_to_uncompressed_file(&grammars, &destination)?;
    let size = fs::metadata(&destination)?.len();
    if size == 0 {
        return Err("Grammar payload is empty".into());
    }
    if size > MAX_GRAMMAR_BYTES {
        return Err("Grammar payload exceeds bound".into());
    }
    Ok(())
}
