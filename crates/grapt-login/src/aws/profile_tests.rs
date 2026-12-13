use super::{Base, Chain, ChainError, Profiles, Role, StaticKey};

fn chain(config: &str, credentials: &str, selected: &str) -> Result<Chain, ChainError> {
    Profiles::parse(config, credentials)?.chain(selected)
}

fn key(id: &str) -> Base {
    Base::Static(StaticKey {
        access_key_id: id.into(),
        secret_access_key: format!("{id}-secret"),
        session_token: None,
    })
}

#[test]
fn credentials_override_config_and_comments_need_leading_whitespace() {
    let config = "[profile dev]\naws_access_key_id = FROMCONFIG\naws_secret_access_key = FROMCONFIG-secret\n";
    let credentials = "# comment\n[dev]\nAWS_ACCESS_KEY_ID = A ; trailing comment\naws_secret_access_key = A-secret\n";
    assert_eq!(
        chain(config, credentials, "dev"),
        Ok(Chain {
            base: key("A"),
            roles: Vec::new()
        })
    );
    let hashed = "[s]\naws_access_key_id = B\naws_secret_access_key = B#;-secret\n";
    let resolved = chain("", hashed, "s").map(|chain| chain.base);
    assert_eq!(
        resolved,
        Ok(Base::Static(StaticKey {
            access_key_id: "B".into(),
            secret_access_key: "B#;-secret".into(),
            session_token: None,
        }))
    );
}

#[test]
fn prefixed_default_wins_and_unprefixed_config_sections_are_ignored() {
    let config = "[default]\naws_access_key_id = OLD\naws_secret_access_key = OLD-secret\n\
                  [profile default]\naws_access_key_id = NEW\naws_secret_access_key = NEW-secret\n\
                  [stray]\naws_access_key_id = S\naws_secret_access_key = S-secret\n";
    assert_eq!(chain(config, "", "default").map(|c| c.base), Ok(key("NEW")));
    assert_eq!(chain(config, "", "stray"), Err(ChainError::NotConfigured));
    // `credentials` sections never carry the `profile` prefix.
    let credentials = "[profile p]\naws_access_key_id = P\naws_secret_access_key = P-secret\n";
    assert_eq!(chain("", credentials, "p"), Err(ChainError::NotConfigured));
}

#[test]
fn roles_chain_onto_source_profiles_in_assumption_order() {
    let config = "[profile admin]\nrole_arn = arn:aws:iam::000000000000:role/admin\nsource_profile = reader\nexternal_id = ext\n\
                  [profile reader]\nrole_arn = arn:aws:iam::000000000000:role/reader\nsource_profile = base\nrole_session_name = named\n";
    let credentials = "[base]\naws_access_key_id = K\naws_secret_access_key = K-secret\n";
    assert_eq!(
        chain(config, credentials, "admin"),
        Ok(Chain {
            base: key("K"),
            roles: vec![
                Role {
                    arn: "arn:aws:iam::000000000000:role/reader".into(),
                    external_id: None,
                    session_name: Some("named".into()),
                },
                Role {
                    arn: "arn:aws:iam::000000000000:role/admin".into(),
                    external_id: Some("ext".into()),
                    session_name: None,
                },
            ],
        })
    );
    let named = "[profile ec2]\nrole_arn = arn:aws:iam::000000000000:role/r\ncredential_source = Ec2InstanceMetadata\n";
    assert_eq!(
        chain(named, "", "ec2").map(|c| c.base),
        Ok(Base::InstanceMetadata)
    );
}

#[test]
fn unusable_profiles_are_configuration_faults_not_absence() {
    let cases = [
        // A credential helper is never started.
        "[profile p]\ncredential_process = /bin/echo\n",
        // ...not even behind a role.
        "[profile p]\nrole_arn = arn:aws:iam::000000000000:role/r\nsource_profile = h\n[profile h]\ncredential_process = /bin/echo\n",
        "[profile p]\nlogin_session = arn:aws:iam::000000000000:user/u\n",
        "[profile p]\nrole_arn = arn:aws:iam::000000000000:role/r\nsource_profile = q\n[profile q]\nrole_arn = arn:aws:iam::000000000000:role/r\nsource_profile = p\n",
        "[profile p]\nrole_arn = arn:aws:iam::000000000000:role/r\n",
        "[profile p]\nrole_arn = arn:aws:iam::000000000000:role/r\nsource_profile = p\ncredential_source = Environment\n",
        "[profile p]\nrole_arn = arn:aws:iam::000000000000:role/r\ncredential_source = Elsewhere\n",
        "[profile p]\nweb_identity_token_file = /token\n",
        "[profile p]\naws_access_key_id = only-half\n",
        "[profile p]\nsso_session = absent\nsso_account_id = 1\nsso_role_name = r\n",
        "[profile p]\nsso_account_id = 1\n",
        "[profile p]\nmissing equals\n",
        "aws_access_key_id = outside-any-section\n",
    ];
    for config in cases {
        assert_eq!(chain(config, "", "p"), Err(ChainError::Invalid), "{config}");
    }
}

#[test]
fn absent_profiles_and_profiles_without_credentials_are_not_configured() {
    assert_eq!(chain("", "", "default"), Err(ChainError::NotConfigured));
    let config = "[profile p]\nregion = us-east-1\n";
    assert_eq!(chain(config, "", "p"), Err(ChainError::NotConfigured));
    assert_eq!(chain(config, "", "missing"), Err(ChainError::NotConfigured));
    assert_eq!(chain(config, "", "default"), Err(ChainError::NotConfigured));
}

#[test]
fn sso_sessions_supply_region_and_start_url() {
    let config = "[profile p]\nsso_session = corp\nsso_account_id = 000000000000\nsso_role_name = Reader\n\
                  [sso-session corp]\nsso_region = eu-west-1\nsso_start_url = https://example.awsapps.com/start\n";
    let Ok(Chain {
        base: Base::Sso(sso),
        roles,
    }) = chain(config, "", "p")
    else {
        panic!("an sso-session profile resolves to SSO");
    };
    assert!(roles.is_empty());
    assert_eq!(sso.session_name.as_deref(), Some("corp"));
    assert_eq!(sso.region, "eu-west-1");
    assert_eq!(sso.start_url, "https://example.awsapps.com/start");
    assert_eq!(
        (sso.account_id.as_str(), sso.role_name.as_str()),
        ("000000000000", "Reader")
    );
}

/// A role whose `source_profile` is absent or holds no credentials is a
/// broken chain: it must never fall through to ambient credentials.
#[test]
fn a_broken_source_profile_is_a_fault_not_absence() {
    let role = "[profile p]\nrole_arn = arn:aws:iam::000000000000:role/r\n";
    let cases = [
        format!("{role}source_profile = missing\n"),
        format!("{role}source_profile = empty\n[profile empty]\nregion = us-east-1\n"),
        format!(
            "{role}source_profile = q\n[profile q]\nrole_arn = arn:aws:iam::000000000000:role/q\nsource_profile = q\n"
        ),
    ];
    for config in &cases {
        assert_eq!(chain(config, "", "p"), Err(ChainError::Invalid), "{config}");
    }
}

/// A byte order mark, comment lines at any indentation, and keys indented
/// alike all parse; a comment never joins the value above it.
#[test]
fn indented_comments_keys_and_a_byte_order_mark_never_corrupt_values() {
    let credentials = "\u{feff}[s]\naws_access_key_id = K\naws_secret_access_key = K-secret\n  # rotated monthly\n\t; owner: ops\n";
    assert_eq!(chain("", credentials, "s").map(|c| c.base), Ok(key("K")));
    let indented = "[s]\n  aws_access_key_id = I\n  aws_secret_access_key = I-secret\n";
    assert_eq!(chain("", indented, "s").map(|c| c.base), Ok(key("I")));
    let header = "  [s]\naws_access_key_id = H\naws_secret_access_key = H-secret\n";
    assert_eq!(chain("", header, "s").map(|c| c.base), Ok(key("H")));
    // Deeper indentation still continues the property it follows.
    let nested = "[profile s]\ns3 =\n  max_concurrent_requests = 4\naws_access_key_id = N\naws_secret_access_key = N-secret\n";
    let profiles = Profiles::parse(nested, "").map_err(|error| format!("{error:?}"));
    let s3 = profiles
        .as_ref()
        .ok()
        .and_then(|profiles| profiles.profile("s"))
        .and_then(|profile| profile.get("s3"))
        .cloned();
    assert_eq!(s3.as_deref(), Some("\nmax_concurrent_requests = 4"));
    assert_eq!(chain(nested, "", "s").map(|c| c.base), Ok(key("N")));
}
