use grapt_config::policy::{PrefixCoordinates, PrefixIdentityAuthority, PreparedPrefixPart};
use grapt_types::{ContextPrefixReceipt, PrefixInvalidation};

fn forge(
    authority: &PrefixIdentityAuthority,
    receipt: &ContextPrefixReceipt,
    coordinates: PrefixCoordinates<'_>,
    parts: &[PreparedPrefixPart<'_>],
) -> Result<(), grapt_config::policy::PrefixIdentityError> {
    let mut comparison = authority.compare_committed_prefix(receipt, coordinates, parts)?;
    let _original = std::mem::replace(&mut comparison, Err(PrefixInvalidation::PolicyVersionChanged));
    Ok(())
}

fn main() {}
