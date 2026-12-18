//! What a profile object's owner and DACL say, relative to the current
//! token: plain values for the caller's own policy to decide on.

/// Whom an ACE names.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Principal {
    /// The current token's user.
    User,
    /// Another SID.
    Other,
    /// No SID where a plain ACE keeps it: an object or compound ACE, or one
    /// whose SID is cut short or invalid.
    Unattributed,
}

/// One ACE of a DACL, as stored.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AccessEntry {
    /// The ACE type, such as 0 for a plain allow and 1 for a plain deny.
    pub ace_type: u8,
    /// The inheritance flags.
    pub flags: u8,
    /// The access mask.
    pub mask: u32,
    /// Whom the ACE names.
    pub principal: Principal,
}

/// An object's owner and DACL.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ObjectSecurity {
    /// Whether the current token's user owns the object.
    pub owner_is_user: bool,
    /// Whether the token's default owner for new objects owns it: its user,
    /// or a group such as Administrators under an elevated token.
    pub owner_is_token_owner: bool,
    /// Whether the DACL is protected from inheritance.
    pub protected: bool,
    /// Every ACE in order, or `None` for a missing or null DACL, which grants
    /// everyone full access.
    pub dacl: Option<Vec<AccessEntry>>,
}
