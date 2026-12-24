//! Exercise the production Basic-authenticated HTTP host, not a bare router.

use base64::Engine as _;
use grapt_store::EventStore;
use serde_json::json;

use crate::application::session_config::tests::ingress::call;

type TestResult = Result<(), Box<dyn std::error::Error>>;

struct Root(std::path::PathBuf);
impl Drop for Root {
    fn drop(&mut self) {
        let _removed = std::fs::remove_dir_all(&self.0);
    }
}

#[tokio::test]
async fn inline_images_cross_authenticated_ingress_without_widening_ordinary_requests() -> TestResult
{
    let root =
        Root(std::env::temp_dir().join(format!("grapt-image-ingress-{}", std::process::id())));
    std::fs::create_dir(&root.0)?;
    let (application, _driver) = crate::application::test_provider::open(
        &root.0,
        EventStore::open_in_memory()?,
        &crate::production::tests::projection_target()?,
        crate::application::event_hub()?,
        crate::plugin_runtime::PluginRuntime::empty(),
    )?;
    let seed = grapt_session::SessionSeed::new(
        grapt_types::ProjectId::new("prj_image_ingress").ok_or("project")?,
        root.0.to_str().ok_or("directory")?,
        "image ingress",
    )?;
    let session = application.create_session_record(&seed)?;
    // Deterministic, poorly compressible pixels make a real PNG larger than the ordinary limit.
    let mut state = 1_u32;
    let pixels = ::image::RgbImage::from_fn(192, 192, |_, _| {
        let mut rgb = [0; 3];
        for channel in &mut rgb {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            *channel = state as u8;
        }
        ::image::Rgb(rgb)
    });
    let mut png = std::io::Cursor::new(Vec::new());
    ::image::DynamicImage::ImageRgb8(pixels).write_to(&mut png, ::image::ImageFormat::Png)?;
    let body = json!({"id":"msg_ingress_image", "text":"describe", "resume":false,
        "files":[{"uri":format!("data:image/png;base64,{}", base64::engine::general_purpose::STANDARD.encode(png.into_inner()))}]}).to_string();
    assert!(body.len() > 64 * 1024);
    let response = call(
        &application,
        "POST",
        &format!("/api/session/{session}/prompt"),
        &body,
    )
    .await?;
    assert!(
        response.starts_with(b"HTTP/1.1 200"),
        "image prompt was refused: {}",
        String::from_utf8_lossy(&response)
    );
    {
        let owner = session.clone();
        let pending = application
            .inbox_gateway()
            .exclusive(move |inbox| inbox.pending_inputs(&owner))
            .await??;
        assert_eq!(pending.len(), 1);
        let refs = grapt_session::inbox::user_image_references(pending[0].metadata.as_ref())?;
        assert_eq!(refs.len(), 1, "HTTP admission lost pixels");
    }
    let ordinary = json!({"text":"x".repeat(65536)}).to_string();
    let response = call(
        &application,
        "POST",
        &format!("/api/session/{session}/prompt"),
        &ordinary,
    )
    .await?;
    assert!(
        response.starts_with(b"HTTP/1.1 400"),
        "oversized text prompt was admitted"
    );
    let response = call(&application, "POST", "/api/session", &ordinary).await?;
    assert!(
        response.starts_with(b"HTTP/1.1 413"),
        "ordinary ingress limit changed"
    );
    let owner = session.clone();
    let pending = application
        .inbox_gateway()
        .exclusive(move |inbox| inbox.pending_inputs(&owner))
        .await??;
    assert_eq!(pending.len(), 1);
    Ok(())
}
