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

async fn flow(exchange: String) -> Result<BrowserKeySignIn, Box<dyn std::error::Error>> {
    let client = crate::chatgpt::bounded_client(false)?;
    let state = Secret::new([9; 32]);
    Ok(BrowserKeySignIn::new(AUTHORIZATION, exchange, client, Secret::new([7; 32]), state).await?)
}

/// The callback's `host:port`, as the browser's redirect names it.
fn callback_host(flow: &BrowserKeySignIn) -> String {
    flow.callback
        .redirect()
        .trim_start_matches("http://")
        .trim_end_matches("/callback")
        .to_owned()
}

/// The browser's redirect to the callback, with this `state` and a code.
async fn redirect(host: &str, state: &str) -> std::io::Result<String> {
    let mut socket = tokio::net::TcpStream::connect(host).await?;
    let request =
        format!("GET /callback?code=fixture-code&state={state} HTTP/1.1\r\nHost: {host}\r\n\r\n");
    socket.write_all(request.as_bytes()).await?;
    let mut answer = String::new();
    socket.read_to_string(&mut answer).await?;
    Ok(answer)
}

#[tokio::test]
async fn authorization_binds_the_s256_challenge_state_and_loopback_callback() -> TestResult {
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
    assert_eq!(parameter("state")?, flow.callback.state());
    assert!(parameter("callback_url")?.starts_with("http://127.0.0.1:"));
    assert!(!format!("{flow:?}").contains(flow.verifier.as_str()));
    Ok(())
}

#[tokio::test]
async fn approved_callback_exchanges_its_code_for_a_vault_key() -> TestResult {
    let (url, server) = exchange(
        "HTTP/1.1 200 OK\r\nContent-Length: 26\r\nConnection: close\r\n\r\n{\"key\":\"sk-or-v1-fixture\"}",
    )
    .await?;
    let flow = flow(url).await?;
    let (host, state) = (callback_host(&flow), flow.callback.state().to_owned());
    let verifier = flow.verifier.to_string();
    let browser = async {
        assert!(redirect(&host, "forged").await?.starts_with("HTTP/1.1 400"));
        redirect(&host, &state).await
    };
    let (answer, secret) = tokio::join!(browser, flow.wait());
    assert!(answer?.starts_with("HTTP/1.1 200"));
    let secret = secret?;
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
    let (host, state) = (callback_host(&flow), flow.callback.state().to_owned());
    let (answer, outcome) = tokio::join!(redirect(&host, &state), flow.wait());
    assert!(answer?.starts_with("HTTP/1.1 200"));
    assert!(matches!(outcome, Err(KeySignInError::Refused(403))));
    server.await??;
    Ok(())
}
