use super::*;
use std::net::Ipv4Addr;

type TestResult = Result<(), Box<dyn std::error::Error>>;

async fn callback(binding: Binding) -> Result<LoopbackCallback, Box<dyn std::error::Error>> {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
    LoopbackCallback::new(
        listener,
        "/callback",
        Zeroizing::new("nonce".into()),
        binding,
    )
    .ok_or_else(|| "callback refused its listener".into())
}

fn code(callback: &LoopbackCallback, target: &str) -> Option<String> {
    match callback.accept(target) {
        Ok(Some(code)) => Some(code.to_string()),
        _ => None,
    }
}

#[tokio::test]
async fn query_binding_admits_only_its_state_on_its_path() -> TestResult {
    let callback = callback(Binding::Query).await?;
    assert_eq!(
        code(&callback, "/callback?code=c&state=nonce").as_deref(),
        Some("c")
    );
    for target in [
        "/callback?code=c&state=forged",
        "/callback?code=c",
        "/other?code=c&state=nonce",
        "/callback/nonce?code=c",
        "/callback?code=c&code=d&state=nonce",
        "/callback?code=c&state=nonce&state=nonce",
    ] {
        assert_eq!(callback.accept(target), Ok(None), "{target}");
    }
    // A refusal without this authorization's state is someone else's.
    assert_eq!(callback.accept("/callback?error=access_denied"), Ok(None));
    assert_eq!(
        callback.accept("/callback?error=access_denied&state=nonce"),
        Err(CallbackError::Refused)
    );
    Ok(())
}

#[tokio::test]
async fn path_binding_admits_only_its_nonce_segment() -> TestResult {
    let callback = callback(Binding::Path).await?;
    assert_eq!(
        code(&callback, "/callback/nonce?code=c").as_deref(),
        Some("c")
    );
    for target in [
        "/callback/forged?code=c",
        "/callback?code=c&state=nonce",
        "/callback/?code=c",
        "/callback/nonce/extra?code=c",
        "/callbacknonce?code=c",
        "/callback/nonce?code=c&code=d",
    ] {
        assert_eq!(callback.accept(target), Ok(None), "{target}");
    }
    assert_eq!(
        callback.accept("/callback/forged?error=access_denied"),
        Ok(None)
    );
    assert_eq!(
        callback.accept("/callback/nonce?error=access_denied"),
        Err(CallbackError::Refused)
    );
    Ok(())
}

#[tokio::test]
async fn a_request_naming_another_host_is_refused_and_the_wait_continues() -> TestResult {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let callback = callback(Binding::Path).await?;
    let host = format!("127.0.0.1:{}", callback.port);
    let send = |host_header: String| {
        let host = host.clone();
        async move {
            let mut socket = TcpStream::connect(&host).await?;
            let request =
                format!("GET /callback/nonce?code=c HTTP/1.1\r\nHost: {host_header}\r\n\r\n");
            socket.write_all(request.as_bytes()).await?;
            let mut answer = String::new();
            socket.read_to_string(&mut answer).await?;
            Ok::<_, std::io::Error>(answer)
        }
    };
    let browser = async {
        let foreign = send(format!("localhost:{}", callback.port)).await?;
        let own = send(host.clone()).await?;
        Ok::<_, std::io::Error>((foreign, own))
    };
    let (answers, code) = tokio::join!(browser, callback.code(Duration::from_secs(30)));
    let (foreign, own) = answers?;
    assert!(foreign.starts_with("HTTP/1.1 400"));
    assert!(foreign.contains("Content-Type: text/html; charset=utf-8"));
    assert!(foreign.contains("Referrer-Policy: no-referrer"));
    assert!(foreign.contains("aria-label=\"grapt\""));
    assert!(!foreign.contains("<script"));
    assert!(own.starts_with("HTTP/1.1 200"));
    assert!(own.contains("Content-Type: text/html; charset=utf-8"));
    assert!(own.contains("Authorization complete"));
    assert!(own.contains("aria-label=\"grapt\""));
    assert!(!own.contains("<script"));
    assert_eq!(code.map(|code| code.to_string()), Ok("c".to_owned()));
    Ok(())
}
