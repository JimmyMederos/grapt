//! Compress the bundled public model catalog before it is embedded. The JSON
//! under `src/catalog/` stays the reviewed source; the image carries its
//! gzip form and `catalog::bundled` restores the exact bytes on demand.
use std::{error::Error, fs, io::Write, path::PathBuf};

const CATALOG: &str = "src/catalog/models.dev-2026-11-03.json";
const MAX_CATALOG_BYTES: usize = 16 * 1024 * 1024;

fn main() -> Result<(), Box<dyn Error>> {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed={CATALOG}");
    let out = PathBuf::from(std::env::var_os("OUT_DIR").ok_or("Missing OUT_DIR")?);
    let catalog = fs::read(CATALOG)?;
    if catalog.len() > MAX_CATALOG_BYTES {
        return Err("bundled model catalog exceeds its byte bound".into());
    }
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::best());
    encoder.write_all(&catalog)?;
    fs::write(out.join("models.dev.json.gz"), encoder.finish()?)?;
    Ok(())
}
