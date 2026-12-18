//! Which Windows profile objects count as private, over the owner and DACL
//! the native adapter reads. ACEs count as the managed file-security classes
//! count them: one that grants nothing, or an inherit-only ACE on a file,
//! never applies. An allow ACE whose principal cannot be read is foreign.
use se_windows_ipc_client::{AccessEntry, ObjectSecurity, Principal};

const OBJECT_INHERIT: u8 = 0x01;
const CONTAINER_INHERIT: u8 = 0x02;
const INHERIT_ONLY: u8 = 0x08;
const INHERITED: u8 = 0x10;
/// Object and container inheritance, no-propagate, inherit-only, inherited.
const INHERITANCE: u8 = 0x1F;
/// `FILE_ALL_ACCESS`, the full-control file right.
const FULL_CONTROL: u32 = 0x001F_01FF;
/// Write data, append, write extended attributes and attributes, delete,
/// change permissions and take ownership, and the generic rights holding them.
const CHANGE: u32 = 0x0000_0116 | 0x0001_0000 | 0x000C_0000 | 0x4000_0000 | 0x1000_0000;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Grant {
    Allow,
    Deny,
    Other,
}

fn grant(ace: &AccessEntry) -> Grant {
    match ace.ace_type {
        // Plain, compound, object and callback (object) allows.
        0 | 4 | 5 | 9 | 11 => Grant::Allow,
        1 | 6 | 10 | 12 => Grant::Deny,
        _ => Grant::Other,
    }
}

/// The ACEs that apply to this object.
fn effective(aces: &[AccessEntry], directory: bool) -> impl Iterator<Item = &AccessEntry> {
    aces.iter()
        .filter(move |ace| ace.mask != 0 && (directory || ace.flags & INHERIT_ONLY == 0))
}

/// Owned by the current user, with a protected DACL holding one explicit
/// full-control grant to that user; for a directory, a grant every new file
/// and directory inherits.
pub(super) fn private(security: &ObjectSecurity, directory: bool) -> bool {
    let Some(dacl) = &security.dacl else {
        return false;
    };
    let mut aces = effective(dacl, directory);
    let (Some(ace), None) = (aces.next(), aces.next()) else {
        return false;
    };
    let inheritance = if directory {
        ace.flags & INHERITANCE == OBJECT_INHERIT | CONTAINER_INHERIT
    } else {
        ace.flags & INHERITED == 0
    };
    security.owner_is_user
        && security.protected
        && grant(ace) == Grant::Allow
        && ace.principal == Principal::User
        && ace.mask == FULL_CONTROL
        && inheritance
}

/// Whether a file grants another principal any right to change it or, when
/// `any`, any access at all.
pub(super) fn foreign_grant(security: &ObjectSecurity, any: bool) -> bool {
    let Some(dacl) = &security.dacl else {
        return true;
    };
    effective(dacl, false).any(|ace| {
        grant(ace) == Grant::Allow
            && match ace.principal {
                Principal::User => false,
                Principal::Other => any || ace.mask & CHANGE != 0,
                Principal::Unattributed => true,
            }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use Principal::{Other, Unattributed, User};

    const READ: u32 = 0x0012_0089;
    const BOTH: u8 = OBJECT_INHERIT | CONTAINER_INHERIT;
    const FULL: (u8, u8, u32, Principal) = (0, 0, FULL_CONTROL, User);

    /// A protected, user-owned object with these (type, flags, mask, principal) ACEs.
    fn object(aces: &[(u8, u8, u32, Principal)]) -> ObjectSecurity {
        let dacl = aces
            .iter()
            .map(|&(ace_type, flags, mask, principal)| AccessEntry {
                ace_type,
                flags,
                mask,
                principal,
            });
        ObjectSecurity {
            owner_is_user: true,
            owner_is_token_owner: false,
            protected: true,
            dacl: Some(dacl.collect()),
        }
    }

    #[test]
    fn a_private_object_has_one_protected_explicit_full_user_grant() {
        let inheritable = (0, BOTH, FULL_CONTROL, User);
        assert!(private(&object(&[FULL]), false) && !private(&object(&[FULL]), true));
        assert!(private(&object(&[inheritable]), true));
        // Ignored: a grant of nothing, and an inherit-only ACE on a file.
        assert!(private(
            &object(&[FULL, (0, 0, 0, Other), (0, 0x0B, READ, Other)]),
            false
        ));
        for aces in [
            &[(0, INHERITED, FULL_CONTROL, User)][..],
            &[(0, 0, READ, User)],
            &[(0, 0, FULL_CONTROL, Other)],
            &[(1, 0, FULL_CONTROL, User)],
            &[FULL, (1, 0, READ, Other)],
            &[FULL, (2, 0, READ, Other)],
            &[],
        ] {
            assert!(!private(&object(aces), false), "{aces:?}");
        }
        for flags in [OBJECT_INHERIT, BOTH | 0x04, BOTH | INHERITED] {
            assert!(!private(&object(&[(0, flags, FULL_CONTROL, User)]), true));
        }
        assert!(!private(
            &object(&[inheritable, (0, 0x0B, READ, Other)]),
            true
        ));
        let mut changed = object(&[FULL]);
        changed.protected = false;
        assert!(!private(&changed, false));
        changed.owner_is_user = false;
        changed.protected = true;
        assert!(!private(&changed, false));
        changed.dacl = None;
        assert!(!private(&changed, true) && foreign_grant(&changed, false));
    }

    #[test]
    fn foreign_grants_count_change_rights_or_any_access_when_asked() {
        let read = object(&[FULL, (0, INHERITED, READ, Other)]);
        assert!(!foreign_grant(&read, false) && foreign_grant(&read, true));
        for mask in [
            0x2,
            0x4,
            0x10,
            0x100,
            0x1_0000,
            0x4_0000,
            0x8_0000,
            1 << 30,
            1 << 28,
        ] {
            assert!(foreign_grant(&object(&[FULL, (9, 0, mask, Other)]), false));
        }
        for unknown in [(5, 0, READ, Unattributed), (0, 0, READ, Unattributed)] {
            assert!(foreign_grant(&object(&[FULL, unknown]), false));
        }
        for harmless in [
            (1, 0, FULL_CONTROL, Other),
            (2, 0, FULL_CONTROL, Other),
            (0, INHERIT_ONLY, FULL_CONTROL, Other),
            (0, 0, 0, Other),
        ] {
            assert!(!foreign_grant(&object(&[FULL, harmless]), true));
        }
    }
}
