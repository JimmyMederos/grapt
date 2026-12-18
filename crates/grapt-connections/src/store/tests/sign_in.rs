//! The store's own record of each ChatGPT sign-in: written only by the store,
//! bound to one account and credential version, never read from a listing.
use super::*;
use grapt_login::vault::{
    ApiDestination, DestinationBinding, OAuthRefreshDestination, VaultSecret,
};
use grapt_types::{AccountId, CredentialVersion, Timestamp};

const ISSUER: &str = "https://issuer.example";

/// A migrated profile whose one connection is signed in to ChatGPT as
/// `account` under credential `version`, holding `listing`. Nothing records
/// the sign-in: a profile from before the store kept its own record.
fn signed_in(
    store: &mut Store,
    account: &str,
    version: &str,
    listing: &[u8],
) -> Result<Connection, Box<dyn std::error::Error>> {
    let mut records = match store.load()? {
        Some(records) => records,
        None => store.migrate(&legacy("openai-responses", None))?,
    };
    let binding = DestinationBinding::oauth(
        ApiDestination::parse("https://api.example/v1")?,
        OAuthRefreshDestination::parse(ISSUER)?,
    );
    let connection = records.connections[0].id.clone();
    let (credential, discovery) =
        next_key_files(&connection, records.connections.first(), version)?;
    let selected = &mut records.connections[0];
    selected.method = AuthMethod::OauthDevice;
    selected.family = Family::ChatgptCodex;
    selected.account = AccountId::new(account).ok_or("account")?;
    selected.credential_version = CredentialVersion::new(version).ok_or("version")?;
    selected.oauth_file = Some(format!(
        "{}.oauth.json",
        credential.trim_end_matches(".credential")
    ));
    selected.credential_file = credential;
    selected.discovery_file = discovery;
    selected.credential_format = CredentialFormat::VaultedOAuth {
        binding: binding.clone(),
    };
    let tokens = grapt_login::chatgpt::Tokens {
        access: format!("access-{account}"),
        refresh: format!("refresh-{account}"),
        account: account.into(),
        expires_at: Timestamp::from_millis(100_000),
    };
    store.install_oauth_with(
        &records,
        &connection,
        VaultSecret::oauth(tokens)?,
        &binding,
        ISSUER,
        listing,
        Timestamp::from_millis(1),
        || Ok(()),
    )?;
    Ok(records.connections[0].clone())
}

fn recorded(profile: &Profile, connection: &Connection) -> Option<SignIn> {
    SignIns::read(&profile.0).current(
        &connection.id,
        &connection.account,
        &connection.credential_version,
    )
}

fn stored(profile: &Profile, connection: &Connection) -> serde_json::Value {
    std::fs::read(profile.0.join(&connection.discovery_file))
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

/// What a build before the store kept its own record could have left as a
/// connection's listing: the server's document, stored verbatim, claiming a
/// retired model and a sign-in start of its own.
const FORGED: &[u8] =
    br#"{"models":[{"slug":"first"}],"grapt_retired_models":["forged"],"grapt_signed_in_at_ms":0}"#;

#[test]
fn a_listing_on_disk_never_supplies_retired_models_or_a_sign_in_start(
) -> Result<(), Box<dyn std::error::Error>> {
    let profile = Profile::new("sign-in-forged")?;
    let mut store = Store::open(&profile.0)?;
    let connection = signed_in(&mut store, "account-a", "oauth-a", FORGED)?;
    // Installing strips both fields; nothing is recorded before publication.
    for field in LOCAL_LISTING_FIELDS {
        assert!(stored(&profile, &connection).get(field).is_none());
    }
    assert_eq!(recorded(&profile, &connection), None);

    // The pre-upgrade listing, as an earlier build left it. A refresh neither
    // keeps its claims nor starts a record from them: with no record of this
    // sign-in, no model is ever retired and no start is ever known.
    std::fs::write(profile.0.join(&connection.discovery_file), FORGED)?;
    store.refresh_oauth_listing(&connection, br#"{"models":[{"slug":"second"}]}"#)?;
    for field in LOCAL_LISTING_FIELDS {
        assert!(stored(&profile, &connection).get(field).is_none());
    }
    assert_eq!(recorded(&profile, &connection), None);
    assert!(!profile.0.join(SIGN_INS).exists());

    // Once the store records this sign-in, a refresh retires only what the
    // previous listing's own rows offered, never what a listing claims, and
    // the recorded start is never replaced by a listing's.
    store.record_sign_in(&connection.id, Timestamp::from_millis(500))?;
    std::fs::write(profile.0.join(&connection.discovery_file), FORGED)?;
    store.refresh_oauth_listing(&connection, br#"{"models":[{"slug":"second"}]}"#)?;
    let sign_in = recorded(&profile, &connection).ok_or("recorded sign-in")?;
    assert_eq!(sign_in.signed_in_at_ms, 500);
    assert_eq!(
        sign_in.retired.into_iter().collect::<Vec<_>>(),
        vec!["first".to_owned()]
    );
    for field in LOCAL_LISTING_FIELDS {
        assert!(stored(&profile, &connection).get(field).is_none());
    }
    Ok(())
}

#[test]
fn a_new_sign_in_retires_nothing_and_another_accounts_record_is_never_read(
) -> Result<(), Box<dyn std::error::Error>> {
    let profile = Profile::new("sign-in-accounts")?;
    let mut store = Store::open(&profile.0)?;
    let first = br#"{"models":[{"slug":"first"},{"slug":"second"}]}"#;
    let account_a = signed_in(&mut store, "account-a", "oauth-a", first)?;
    store.record_sign_in(&account_a.id, Timestamp::from_millis(100))?;
    store.refresh_oauth_listing(&account_a, br#"{"models":[{"slug":"second"}]}"#)?;
    // A model the listing offers again is no longer retired.
    store.refresh_oauth_listing(&account_a, br#"{"models":[{"slug":"first"}]}"#)?;
    let sign_in = recorded(&profile, &account_a).ok_or("account A's record")?;
    assert_eq!(
        sign_in.retired.into_iter().collect::<Vec<_>>(),
        vec!["second".to_owned()]
    );

    // The same connection signed in to account B: until the store records
    // B's sign-in, A's record is not B's, and B's record starts empty.
    let account_b = signed_in(&mut store, "account-b", "oauth-b", first)?;
    assert_eq!(account_b.id, account_a.id);
    assert_eq!(recorded(&profile, &account_b), None);
    store.record_sign_in(&account_b.id, Timestamp::from_millis(200))?;
    let sign_in = recorded(&profile, &account_b).ok_or("account B's record")?;
    assert_eq!(sign_in.signed_in_at_ms, 200);
    assert!(sign_in.retired.is_empty());
    assert_eq!(recorded(&profile, &account_a), None);

    // Forgetting a sign-in leaves no record, and forgetting twice is harmless.
    store.forget_sign_in(&account_b.id)?;
    assert_eq!(recorded(&profile, &account_b), None);
    store.forget_sign_in(&account_b.id)?;
    Ok(())
}

#[test]
fn sign_in_record_never_overwrites_an_owned_discovery_listing_or_erases_on_read_error(
) -> Result<(), Box<dyn std::error::Error>> {
    let profile = Profile::new("sign-in-guard")?;
    let mut store = Store::open(&profile.0)?;
    let first = br#"{"models":[{"slug":"first"},{"slug":"second"}]}"#;
    let account_a = signed_in(&mut store, "account-a", "oauth-a", first)?;
    store.record_sign_in(&account_a.id, Timestamp::from_millis(100))?;

    // A malformed sign-in record must fail mutations instead of wiping existing entries.
    let broken = br#"{"schema":"wrong","connections":{}}"#;
    grapt_login::profile_security::replace_private_file(&profile.0, SIGN_INS, broken)?;
    assert!(store
        .record_sign_in(&account_a.id, Timestamp::from_millis(200))
        .is_err());
    assert!(store
        .refresh_oauth_listing(&account_a, br#"{"models":[{"slug":"second"}]}"#)
        .is_err());
    assert!(store.forget_sign_in(&account_a.id).is_err());
    assert_eq!(std::fs::read(profile.0.join(SIGN_INS))?, broken);

    // If a legacy connection owns `connection-sign-ins.json` (any ASCII case),
    // sign-in mutations refuse to overwrite it and forget_sign_in leaves it untouched.
    let legacy_listing = br#"{"models":[{"slug":"legacy-only"}]}"#;
    grapt_login::profile_security::replace_private_file(&profile.0, SIGN_INS, legacy_listing)?;
    let mut raw: serde_json::Value =
        serde_json::from_slice(&std::fs::read(profile.0.join("connections.json"))?)?;
    raw["connections"][0]["discovery_file"] = "Connection-Sign-Ins.json".into();
    grapt_login::profile_security::replace_private_file(
        &profile.0,
        "connections.json",
        &serde_json::to_vec(&raw)?,
    )?;
    assert!(store
        .record_sign_in(&account_a.id, Timestamp::from_millis(300))
        .is_err());
    store.forget_sign_in(&account_a.id)?;
    assert_eq!(std::fs::read(profile.0.join(SIGN_INS))?, legacy_listing);
    Ok(())
}
