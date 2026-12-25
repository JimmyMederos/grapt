//! An accepted opener retains its version's API key across bounded slot reuse.
use super::*;
use grapt_connections::store::{self as cs, Connections, Store};
use grapt_login::vault::{ApiDestination, DestinationBinding, VaultSecret};
use grapt_provider::{self as gp, AttemptFragment, HttpsProxy};
use grapt_types as gt;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

fn spawn_key_observer(
    ln: tokio::net::TcpListener,
) -> tokio::task::JoinHandle<std::io::Result<Vec<String>>> {
    tokio::spawn(async move {
        let mut observed = Vec::new();
        for _ in 0..2 {
            let (mut s, _) = ln.accept().await?;
            let mut wire = Vec::new();
            let head = loop {
                let mut chunk = [0; 1024];
                let n = s.read(&mut chunk).await?;
                if n == 0 || wire.len() + n > 64 * 1024 {
                    return Err(std::io::Error::other("bound"));
                }
                wire.extend_from_slice(&chunk[..n]);
                let t = String::from_utf8_lossy(&wire);
                if let Some((h, b)) = t.split_once("\r\n\r\n") {
                    let cl = |l: &str| {
                        l.to_ascii_lowercase()
                            .strip_prefix("content-length: ")?
                            .parse()
                            .ok()
                    };
                    if b.len() >= h.lines().find_map(cl).unwrap_or(0) {
                        break h.to_owned();
                    }
                }
            };
            let a = head.lines().find_map(|l| {
                l.strip_prefix("authorization: ")
                    .or_else(|| l.strip_prefix("Authorization: "))
            });
            observed.push(a.ok_or_else(|| std::io::Error::other("auth"))?.to_owned());
            let b = "data: {\"type\":\"response.output_text.delta\",\"delta\":\"ok\"}\n\ndata: {\"type\":\"response.completed\",\"response\":{\"usage\":{\"input_tokens\":1,\"output_tokens\":1,\"total_tokens\":2}}}\n\n";
            let r = format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{b}", b.len());
            s.write_all(r.as_bytes()).await?;
        }
        Ok(observed)
    })
}

struct KeySlot {
    profile: PathBuf,
    provider: ProviderId,
    base: String,
    binding: DestinationBinding,
    records: Connections,
}

impl Drop for KeySlot {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.profile);
    }
}

impl KeySlot {
    fn new(tag: &str, base: String) -> TestResult<Self> {
        let profile = std::env::temp_dir().join(format!("grapt-{tag}-{}", std::process::id()));
        std::fs::create_dir(&profile)?;
        grapt_login::profile_security::protect_directory(&profile)?;
        grapt_login::profile_security::isolate_test_keystore()?;
        let cfg = br#"{"store":{"authority":"open-ready"},"product":{"build":"retained-key"}}"#;
        std::fs::write(profile.join("grapt.jsonc"), cfg)?;
        std::fs::write(
            profile.join("model-catalog.json"),
            grapt_connections::catalog::bundled()?,
        )?;
        let provider = ProviderId::new("openai").ok_or("p")?;
        let model = gt::ModelId::new("gpt-5.6").ok_or("m")?;
        let binding = DestinationBinding::key(ApiDestination::parse(&base)?);
        let default_model = Some(cs::DefaultModel {
            provider: provider.clone(),
            model,
            variant: None,
        });
        let records = Connections {
            connections: Vec::new(),
            default_model,
        };
        Ok(Self {
            profile,
            provider,
            base,
            binding,
            records,
        })
    }

    fn install(
        &mut self,
        i: i64,
        https_proxy: Option<&HttpsProxy>,
    ) -> TestResult<(
        ResolvedModelTarget,
        ResolvedModelTarget,
        BTreeMap<ProviderId, Arc<AttemptOpener>>,
    )> {
        let (cred_f, disc_f) = cs::next_key_files(
            &self.provider,
            self.records.connections.first(),
            "retained-fixture",
        )?;
        self.records.connections = vec![cs::Connection {
            id: self.provider.clone(),
            catalog_provider: self.provider.clone(),
            family: cs::Family::OpenaiResponses,
            method: cs::AuthMethod::Key,
            label: "Fixture".into(),
            endpoint: Some(self.base.clone()),
            watsonx_project: None,
            account: gt::AccountId::new("fixture").ok_or("a")?,
            route: gt::ModelRouteId::new("responses").ok_or("r")?,
            credential_version: gt::CredentialVersion::new(format!("key-version-{i}"))
                .ok_or("v")?,
            policy_version: gt::PolicyVersion::new("fixture-policy").ok_or("p")?,
            credential_file: cred_f,
            credential_format: cs::CredentialFormat::Vault {
                binding: self.binding.clone(),
            },
            discovery_file: disc_f,
            oauth_file: None,
        }];
        let mut store = Store::open(&self.profile)?;
        let sec = VaultSecret::api_key(format!("fixture-key-{i}").into())?;
        let clock = Arc::new(SystemClock);
        let (dispatch, _) = gp::DispatchObserver::bounded(clock.clone());
        let cap = std::num::NonZeroUsize::new(1).ok_or("c")?;
        let s = Duration::from_secs(5);
        let limits = ProductionProviderLimits {
            connect: s,
            response_head: s,
            active_attempts: cap,
            child_attempts: cap,
        };
        let endpoint = LiveEndpoint::Production(gp::EndpointConfig::new());
        let (g, c) = store.install_key_with(
            &self.records,
            &self.provider,
            sec,
            &self.binding,
            br#"{"data":[{"id":"gpt-5.6"}]}"#,
            gt::Timestamp::from_millis(i),
            || {
                let raw = grapt_platform::PreparedProviderInputs::prepare_pending_connections(
                    &self.profile,
                    &self.records,
                );
                let parts = raw
                    .and_then(|x| x.into_components().map_err(Into::into))
                    .map_err(std::io::Error::other)?;
                let removed = parts.targets.issue().map_err(std::io::Error::other)?;
                let opening = Opening {
                    targets: &parts.targets,
                    endpoint: &endpoint,
                    limits,
                    dispatch: dispatch.clone(),
                    error_text: gp::ProviderErrorText::disabled(),
                    https_proxy,
                    clock: clock.clone(),
                    ephemeral: false,
                };
                let sec = parts.secondary_credentials.into_parts().0;
                let (t, ops) = open(&opening, parts.credential, sec, &mut Default::default())
                    .map_err(std::io::Error::other)?;
                Ok((t, removed, ops))
            },
        )?;
        assert!(c.durability_error.is_none() && c.cleanup_error.is_none());
        Ok(g)
    }
}

fn responses_request(
    target: ResolvedModelTarget,
) -> TestResult<(gp::PhysicalAttemptAuthoritySnapshot, gp::ProviderRequest)> {
    let mut b = gp::PhysicalAttemptAuthoritySnapshot::builder();
    b.model(target)?;
    let auth = b.build()?;
    let req = gp::ProviderRequest::OpenAiResponses(gp::OpenAiResponsesRequest {
        model: auth.model().model_ref().clone(),
        input: Vec::new(),
        prompt_cache_key: None,
        max_output_tokens: None,
        tools: Vec::new(),
        web_search: None,
        tool_choice: None,
    });
    Ok((auth, req))
}

async fn open_frags(
    op: &AttemptOpener,
    target: ResolvedModelTarget,
    id: &str,
) -> TestResult<Vec<AttemptFragment>> {
    let (auth, req) = responses_request(target)?;
    let att = gt::PhysicalAttemptId::new(id).ok_or("att")?;
    let (_, mut rd) = op
        .open(att, auth, req)
        .map_err(|e| format!("{e:?}"))?
        .into_parts();
    let mut out = Vec::new();
    while let Some(f) = tokio::time::timeout(Duration::from_secs(10), rd.next_fragment()).await? {
        out.push(f);
    }
    Ok(out)
}

#[tokio::test]
async fn retained_openers_keep_their_key_and_version_after_three_connection_installs() -> TestResult
{
    let ln = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let base = format!("http://{}", ln.local_addr()?);
    let server = spawn_key_observer(ln);
    let mut slot = KeySlot::new("retained-key", base)?;
    let mut gens = Vec::new();
    for i in 1..=3 {
        gens.push(slot.install(i, None)?);
    }
    let mut retained = Vec::new();
    for (i, (target, removed, ops)) in gens.into_iter().enumerate().filter(|(i, _)| *i != 1) {
        assert_eq!(
            target.credential_version().as_str(),
            format!("key-version-{}", i + 1)
        );
        let frags = open_frags(
            ops.get(&slot.provider).ok_or("op")?,
            target,
            &format!("pat_retained_{i}"),
        )
        .await?;
        let ok = |f: &AttemptFragment| {
            matches!(
                f,
                AttemptFragment::ProviderTerminal {
                    finish: gp::FinishReason::Stop,
                    ..
                }
            )
        };
        assert!(frags.iter().any(ok));
        retained.push((removed, ops));
    }
    let got = tokio::time::timeout(Duration::from_secs(10), server).await???;
    assert_eq!(got, ["Bearer fixture-key-1", "Bearer fixture-key-3"]);
    Store::open(&slot.profile)?.save(&Connections {
        connections: Vec::new(),
        default_model: None,
    })?;
    for (i, (target, ops)) in retained.into_iter().enumerate() {
        let (auth, req) = responses_request(target)?;
        let att = gt::PhysicalAttemptId::new(format!("pat_removed_{i}")).ok_or("att")?;
        let res = ops.get(&slot.provider).ok_or("op")?.open(att, auth, req);
        assert!(matches!(
            res,
            Err(gp::AttemptOpenRefusal::Credential(
                gp::CredentialError::Revoked
            ))
        ));
    }
    for c in [
        "connect-retained-fixture-a.credential",
        "connect-retained-fixture-b.credential",
    ] {
        assert!(slot.profile.join(c).exists());
    }
    Ok(())
}

#[tokio::test]
async fn configured_https_proxy_wires_through_providers_open_to_connect() -> TestResult {
    let ln = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = ln.local_addr()?;
    let (tx, rx) = tokio::sync::oneshot::channel();
    tokio::spawn(async move {
        if let Ok((mut s, _)) = ln.accept().await {
            let mut buf = [0_u8; 2048];
            let n = s.read(&mut buf).await.unwrap_or(0);
            let _ = tx.send(String::from_utf8_lossy(&buf[..n]).into_owned());
            let _ = s
                .write_all(b"HTTP/1.1 407 Auth\r\nContent-Length: 0\r\n\r\n")
                .await;
        }
    });
    let mut slot = KeySlot::new("proxy-wiring", "https://provider.test/v1".into())?;
    let dir = slot.profile.join("proxy-env");
    std::fs::create_dir_all(dir.join("service"))?;
    let cfg = format!(r#"{{"https_proxy":"http://u1:pw9@{addr}"}}"#);
    std::fs::write(dir.join("service/grapt.json"), cfg)?;
    let env = grapt_extensions::CatalogEnvironment::isolated(&dir);
    let docs = grapt_extensions::documents_in_for_key(&env, "https_proxy")?;
    let proxy = crate::https_proxy::from_documents(&docs)?.ok_or("proxy")?;
    let (target, _, ops) = slot.install(1, Some(&proxy))?;
    let frags = open_frags(
        ops.get(&slot.provider).ok_or("op")?,
        target,
        "pat_proxy_wire",
    )
    .await?;
    let dbg = format!("{frags:?}");
    let is_hint = |f: &AttemptFragment| matches!(f, AttemptFragment::ProviderFailure { message, .. } if message.contains("through the configured HTTPS proxy"));
    let head = tokio::time::timeout(Duration::from_secs(5), rx).await??;
    assert!(
        frags.iter().any(is_hint) && !dbg.contains("pw9") && !dbg.contains("u1"),
        "{dbg}"
    );
    assert!(head.starts_with("CONNECT provider.test:443 HTTP/1.1") && head.contains("dTE6cHc5"));
    Ok(())
}
