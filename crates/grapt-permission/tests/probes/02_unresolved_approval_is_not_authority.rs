// A caller-authored action string cannot stand in for a resolved capability.
use grapt_types::CapabilityId;

fn main() {
    // An action string is not a capability.
    let _capability: CapabilityId = "fs.read";
}
