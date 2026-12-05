use super::*;
use crate::vault::CredentialView;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

type TestResult = Result<(), Box<dyn std::error::Error>>;

/// An exchange route that records each request and answers with `reply`.
async fn exchange(
    reply: &'static str,
) -> std::io::Result<(String, tokio::task::JoinHandle<std::io::Result<String>>)> {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
    let url = format!("http://{}/api/v1/auth/keys", listener.local_addr()?);
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await?;
        let mut request = Vec::new();
        let mut chunk = [0; 4096];
        // Read the head, then the JSON body the head announces.
        while !request.ends_with(b"}") && request.len() < 16 * 1024 {
            let count = socket.read(&mut chunk).await?;
            if count == 0 {
                break;
            }
            request.extend_from_slice(&chunk[..count]);
        }
        socket.write_all(reply.as_bytes()).await?;
        Ok(String::from_utf8_lossy(&request).into_owned())
    });
    Ok((url, server))
}

const ALLOWANCE: Duration = Duration::from_secs(30);

async fn flow(exchange: String) -> Result<BrowserKeySignIn, Box<dyn std::error::Error>> {
    let client = crate::https_client::bounded(false).map_err(|_| "client unavailable")?;
    let nonce = Secret::new([9; 32]);
    Ok(BrowserKeySignIn::new(AUTHORIZATION, exchange, client, Secret::new([7; 32]), nonce).await?)
}

/// The callback's `host:port` and path, as the browser's redirect names them.
fn callback(flow: &BrowserKeySignIn) -> Result<(String, String), &'static str> {
    let redirect = flow.callback.redirect();
    let rest = redirect.strip_prefix("http://").ok_or("redirect scheme")?;
    let (host, path) = rest.split_once('/').ok_or("redirect path")?;
    Ok((host.to_owned(), format!("/{path}")))
}

/// The browser's redirect to `target` on the callback's host.
async fn redirect(host: &str, target: &str) -> std::io::Result<String> {
    let mut socket = tokio::net::TcpStream::connect(host).await?;
    let request = format!("GET {target} HTTP/1.1\r\nHost: {host}\r\n\r\n");
    socket.write_all(request.as_bytes()).await?;
    let mut answer = String::new();
    socket.read_to_string(&mut answer).await?;
    Ok(answer)
}

#[tokio::test]
async fn authorization_binds_the_s256_challenge_and_nonce_bearing_loopback_callback() -> TestResult
{
    let flow = flow(EXCHANGE.into()).await?;
    let url = reqwest::Url::parse(flow.authorization_url().expose())?;
    let parameter = |name: &str| {
        url.query_pairs()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.into_owned())
            .ok_or("authorization parameter absent")
    };
    assert_eq!(parameter("code_challenge_method")?, "S256");
    assert_eq!(
        parameter("code_challenge")?,
        "3Ev4DHdHPRMPoN6GukAY_pi7IUAF5qWJHRK6kURvnoE"
    );
    assert_eq!(parameter("callback_url")?, flow.callback.redirect());
    assert!(parameter("callback_url")?.ends_with(&format!("/callback/{}", flow.callback.state())));
    assert!(!format!("{flow:?}").contains(flow.exchange.verifier.as_str()));
    Ok(())
}

#[tokio::test]
async fn approved_callback_exchanges_its_code_for_a_vault_key() -> TestResult {
    let (url, server) = exchange(
        "HTTP/1.1 200 OK\r\nContent-Length: 26\r\nConnection: close\r\n\r\n{\"key\":\"sk-or-v1-fixture\"}",
    )
    .await?;
    let flow = flow(url).await?;
    let (host, path) = callback(&flow)?;
    let verifier = flow.exchange.verifier.to_string();
    let browser = async {
        let forged = redirect(&host, "/callback/forged?code=fixture-code").await?;
        assert!(forged.starts_with("HTTP/1.1 400"));
        redirect(&host, &format!("{path}?code=fixture-code")).await
    };
    let (answer, approved) = tokio::join!(browser, flow.approved(ALLOWANCE));
    assert!(answer?.starts_with("HTTP/1.1 200"));
    let secret = approved?.exchange().await?;
    let CredentialView::ApiKey(key) = secret.expose() else {
        return Err("exchanged credential is not an API key".into());
    };
    assert_eq!(key, "sk-or-v1-fixture");
    let request = server.await??;
    assert!(request.starts_with("POST /api/v1/auth/keys "));
    assert!(request.contains("\"code\":\"fixture-code\""));
    assert!(request.contains(&format!("\"code_verifier\":\"{verifier}\"")));
    Ok(())
}

#[tokio::test]
async fn a_refused_code_exchange_is_reported_and_stores_nothing() -> TestResult {
    let (url, server) =
        exchange("HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
            .await?;
    let flow = flow(url).await?;
    let (host, path) = callback(&flow)?;
    let target = format!("{path}?code=fixture-code");
    let (answer, approved) = tokio::join!(redirect(&host, &target), flow.approved(ALLOWANCE));
    assert!(answer?.starts_with("HTTP/1.1 200"));
    let outcome = approved?.exchange().await;
    assert!(matches!(outcome, Err(KeySignInError::Refused(403))));
    assert!(!KeySignInError::Refused(403).may_have_issued_key());
    server.await??;
    Ok(())
}

#[tokio::test]
async fn a_denial_on_the_nonce_path_ends_the_sign_in_at_once() -> TestResult {
    let flow = flow(EXCHANGE.into()).await?;
    let (host, path) = callback(&flow)?;
    let target = format!("{path}?error=access_denied");
    let (answer, approved) = tokio::join!(redirect(&host, &target), flow.approved(ALLOWANCE));
    assert!(answer?.starts_with("HTTP/1.1 400"));
    assert!(matches!(approved, Err(KeySignInError::Declined)));
    Ok(())
}
