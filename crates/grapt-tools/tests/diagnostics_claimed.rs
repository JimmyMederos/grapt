//! A record already written to stderr fixes the destination for good.
#[test]
fn a_first_record_refuses_a_later_file() -> Result<(), Box<dyn std::error::Error>> {
    grapt_tools::diagnostics::write_record(b"claimed\n")?;
    let directory = tempfile::tempdir()?;
    let file = std::fs::File::create(directory.path().join("server.log"))?;
    let refused = grapt_tools::diagnostics::install_file(file);
    assert!(refused.is_err_and(|error| error.kind() == std::io::ErrorKind::AlreadyExists));
    Ok(())
}
