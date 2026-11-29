//! Shared byte bounds for CLI arguments.
use crate::command_error::CommandError;

pub(super) fn check_len(
    argument: &'static str,
    value: &str,
    maximum: usize,
) -> Result<(), CommandError> {
    if value.len() > maximum {
        return Err(CommandError::ArgumentTooLong {
            argument,
            maximum,
            found: value.len(),
        });
    }
    Ok(())
}
