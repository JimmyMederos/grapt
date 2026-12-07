//! Transport identities. Law: live notification is
//! bounded advisory state, never a projection source.

crate::id::opaque_id! { RequestId }
crate::id::opaque_id! { Cursor }
crate::id::opaque_id! { SubscriptionId }

crate::id::opaque_id! {
    /// The answering client's identity, as recorded in a settlement receipt.
    ///
    /// The transport authenticates the client. This identifier can also be
    /// constructed from text for storage and replay.
    AuthenticatedClientId
}

crate::id::opaque_id! {
    /// A single-use nonce bound into one decision reply.
    ///
    /// Law: the first valid answer wins; an exact duplicate reconciles against
    /// the same `{PermissionId, principal, client, request, nonce}` tuple while
    /// a conflicting duplicate refuses.
    ///
    /// Inert in exactly the same sense as [`AuthenticatedClientId`]: publicly
    /// constructible, and load-bearing only once a sealed authority has bound it
    /// into a decision it privately carries.
    DecisionNonce
}
