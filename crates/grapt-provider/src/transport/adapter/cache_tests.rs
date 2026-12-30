use crate::transport::fixtures::{adapter, compat_request, drain, input, serve, sse, user};

use crate::{ProviderRequest, RequestDelta};
use grapt_types::usage::CacheUsageFields as Fields;
use std::sync::Arc;

type TestResult = Result<(), Box<dyn std::error::Error + Send + Sync>>;

#[tokio::test]
async fn compatible_wire_separates_usage_shape_affinity_and_long_input() -> TestResult {
    let (observer, samples) =
        crate::DispatchObserver::bounded(Arc::new(crate::test_clock::FixedClock(0)));
    let adapter = adapter(2).with_dispatch(observer);
    let session = "ses_wire".parse()?;
    let (host, header) = crate::transport::gateway_headers::SESSION_GATEWAY;
    let mut prior = None;
    for (i, (affinity, count, expected)) in [
        ("one", 540, RequestDelta::FirstObservation),
        ("one", 540, RequestDelta::Identical),
        ("two", 540, RequestDelta::RoutingChanged),
        ("two", 560, RequestDelta::AppendOnly),
        ("two", 580, RequestDelta::InputChanged { index: 512 }),
    ]
    .into_iter()
    .enumerate()
    {
        let usage = if i == 0 {
            r#"{"choices":[],"usage":{"prompt_tokens":4,"prompt_cache_hit_tokens":0,"prompt_cache_miss_tokens":4,"cache_creation_input_tokens":0,"cache_read_input_tokens":0}}"#
        } else {
            r#"{"choices":[],"usage":{"prompt_tokens":4,"prompt_tokens_details":{"cached_tokens":0,"cache_write_tokens":0}}}"#
        };
        let fixture = serve(
            200,
            &[],
            vec![
                sse(&[r#"{"choices":[{"delta":{"content":"answer"},"finish_reason":"stop"}]}"#]),
                sse(&[usage, "[DONE]"]),
            ],
        )
        .await;
        let ProviderRequest::OpenAiCompatible(mut chat) = compat_request() else {
            return Err("fixture route".into());
        };
        chat.routing_session = Some(crate::PromptCacheKey::try_new(affinity.to_owned())?);
        chat.prompt_cache = crate::CompatiblePromptCache::AnthropicBreakpoints;
        chat.messages = (0..count)
            .map(|n| user(if i == 4 && n == 535 { "edit" } else { "item" }).into())
            .collect();
        let family = crate::request::ProtocolFamily::OpenAiCompatible;
        let mut attempt = input(
            &format!("att_wire_{i}"),
            &fixture.base,
            family,
            ProviderRequest::OpenAiCompatible(chat),
        );
        attempt.endpoint = crate::route::EndpointConfig::new()
            .with_configured_profile(format!("https://{host}/v1"))
            .resolve(family)?
            .bind(
                family,
                grapt_types::ModelRouteId::new("route_fixture").ok_or("route")?,
            );
        let mut staged = adapter.stage_reserved(attempt, None, Some(&session), false)?;
        // Stage against the real allowlist, then redirect only the socket
        // destination. No test exception to production header eligibility.
        let (client, request) = staged.request.build_split();
        let mut request = request?;
        *request.url_mut() = fixture.base.parse()?;
        staged.request = reqwest::RequestBuilder::from_parts(client, request);
        let _ = drain(staged.send(None, &mut None, &mut false, &mut false).await).await;
        assert!(fixture
            .head
            .lock()
            .map_err(|_| "head")?
            .contains(&format!("{header}: {affinity}")));
        let sample = samples.try_next()?;
        let usage = &sample.usage.last().ok_or("usage")?.1;
        let bits = if i == 0 {
            Fields::PROMPT_CACHE_HIT
                | Fields::PROMPT_CACHE_MISS
                | Fields::CACHE_CREATION_INPUT
                | Fields::CACHE_READ_INPUT
        } else {
            Fields::DETAILS_CACHED | Fields::DETAILS_CACHE_WRITE
        };
        assert_eq!(usage.cache_fields().ok_or("fields")?.bits(), bits);
        assert_eq!(usage.cache_read().value(), (i > 0).then_some(0));
        let fp = sample.request.ok_or("request")?;
        if let Some(old) = &prior {
            assert_eq!(fp.compare(old), expected);
            assert_eq!(fp.cache_control_changed(old), i >= 3);
            let cmp = fp
                .durable()
                .ok_or("current")?
                .compare(&old.durable().ok_or("old")?);
            assert!(cmp.complete);
            assert_eq!(cmp.cache_control_changed, Some(i >= 3));
            assert_eq!(cmp.changed_components.contains(&"routing"), i == 2);
            assert_eq!(cmp.changed_components.contains(&"input"), i == 4);
        }
        prior = Some(fp);
    }
    Ok(())
}
