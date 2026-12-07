//! A peer that declares a body and stalls cannot hold its connection.
use super::*;

async fn buffered_route(body: String) -> String {
    format!("read {}", body.len())
}

fn upload_service(limits: &ApiHostLimits) -> AuthenticatedApiService {
    let mut builder = ApiRouterBuilder::new(admitted(MaxRouterModules::try_new(4), "modules"));
    let path = admitted(RoutePath::try_new("/upload"), "route path");
    admitted(
        builder.register(RouteMethod::Post, path, buffered_route),
        "route registration",
    );
    AuthenticatedApiService::new(
        builder.seal(),
        Arc::new(boundary()),
        limits.max_request_body_bytes,
    )
}

fn upload(declared: usize, sent: &[u8]) -> Vec<u8> {
    let mut request = format!(
        "POST /upload HTTP/1.1\r\nHost: witness\r\nAuthorization: Basic YWxwaGE6emVwaHly\r\nContent-Length: {declared}\r\n\r\n"
    )
    .into_bytes();
    request.extend_from_slice(sent);
    request
}

#[tokio::test(start_paused = true)]
async fn a_stalled_request_body_is_ended_once_its_allowance_is_exhausted() {
    let allowance = Duration::from_secs(30);
    let limits = limits_with(64, 8192, allowance);
    let host = start(upload_service(&limits), limits).await;
    let address = host.ready().observed_address();

    let mut control = RawConnection::open(address).await;
    control.send(&upload(4, b"full")).await;
    assert_eq!(control.read_status().await, Some(200));

    let mut stalled = RawConnection::open(address).await;
    stalled.send(&upload(100, b"only ten..")).await;
    for _ in 0..16 {
        tokio::task::yield_now().await;
    }
    tokio::time::advance(allowance + Duration::from_secs(1)).await;
    // Under a paused clock this timeout fires only when nothing else can
    // progress: it detects the hang of a body read with no deadline.
    match tokio::time::timeout(Duration::from_secs(600), stalled.read_status()).await {
        Ok(None) => {}
        Ok(Some(status)) => assert_ne!(status, 200, "a stalled body must not be served"),
        Err(_) => panic!("a stalled request body held its connection past its allowance"),
    }
    drop((control, stalled));
    let _ = host.stop().await;
}
