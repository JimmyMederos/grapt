//! Package the pinned themes and grammars before runtime.
//! The grammars ship as one syntax set: syntect already compresses each
//! grammar's contexts inside the dump and expands only the ones a fence
//! uses, so one set carries every shared dependency exactly once.
use std::{error::Error, fs, path::PathBuf};

const MAX_THEME_BYTES: u64 = 2 * 1024 * 1024;
const MAX_GRAMMAR_BYTES: u64 = 2 * 1024 * 1024;

fn main() -> Result<(), Box<dyn Error>> {
    println!("cargo:rerun-if-changed=build.rs");
    let out = PathBuf::from(std::env::var_os("OUT_DIR").ok_or("Missing OUT_DIR")?);
    let mut themes = syntect::highlighting::ThemeSet::load_defaults();
    for (name, file) in [
        ("InspiredGitHub", "theme-light.bin"),
        ("base16-ocean.dark", "theme-dark.bin"),
    ] {
        let theme = themes
            .themes
            .remove(name)
            .ok_or("Missing active syntax theme")?;
        let selected = syntect::highlighting::ThemeSet {
            themes: [(name.to_owned(), theme)].into_iter().collect(),
        };
        syntect::dumps::dump_to_uncompressed_file(&selected, out.join(file))?;
        if fs::metadata(out.join(file))?.len() > MAX_THEME_BYTES {
            return Err("Theme payload exceeds bound".into());
        }
    }
    let grammars = two_face::syntax::extra_newlines();
    if grammars.syntaxes().len() > 1024 {
        return Err("Grammar count exceeds bound".into());
    }
    if grammars.find_syntax_plain_text().name != "Plain Text" {
        return Err("Missing plain grammar".into());
    }
    syntect::dumps::dump_to_uncompressed_file(&grammars, out.join("grammars.bin"))?;
    if fs::metadata(out.join("grammars.bin"))?.len() > MAX_GRAMMAR_BYTES {
        return Err("Grammar payload exceeds bound".into());
    }
    Ok(())
}
