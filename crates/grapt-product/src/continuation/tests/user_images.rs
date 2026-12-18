//! The actual durable continuation reconstructs user pixels after restart.
use super::*;
use base64::Engine as _;
use grapt_session::inbox::{AdmitRequest, PromoteScope};
/// Capture a small PNG as the user's image and return its immutable reference.
fn capture_user_png(fixture: &Fixture) -> Result<grapt_types::ArtifactRef, String> {
    let mut png = Cursor::new(Vec::new());
    ::image::DynamicImage::new_rgb8(8, 6)
        .write_to(&mut png, ::image::ImageFormat::Png)
        .map_err(|e| e.to_string())?;
    let receipt =
        crate::tools::image::prepare_input(png.into_inner()).map_err(|error| error.to_string())?;
    let captured = fixture
        .artifacts()?
        .capture(
            Cursor::new(receipt),
            CaptureBound::new(1024 * 1024, 8192).ok_or("bound")?,
            ArtifactKind::CapturedOutput,
            Sensitivity::SecretBearing,
        )
        .map_err(|e| e.to_string())?;
    Ok(captured.reference().clone())
}

/// Admit the image-bearing user input and promote it at idle.
fn admit_and_promote_user_image(
    fixture: &Fixture,
    images: &[grapt_types::ArtifactRef],
) -> Result<(), String> {
    let event: EventId = "evt_user_image"
        .parse()
        .map_err(|e: grapt_types::IdError| e.to_string())?;
    let promoted: EventId = "evt_user_image_promoted"
        .parse()
        .map_err(|e: grapt_types::IdError| e.to_string())?;
    let (session, input, images) = (
        fixture.session.clone(),
        fixture.input.clone(),
        images.to_vec(),
    );
    fixture.on_writer(move |inbox| {
        inbox
            .admit_with_images(
                AdmitRequest {
                    event_id: &event,
                    session: &session,
                    input: &input,
                    text: "describe image",
                    delivery: grapt_types::DeliveryMode::Queue,
                    resume: false,
                    created_ms: 1,
                },
                &images,
            )
            .map_err(|e| e.to_string())?;
        inbox
            .promote_next(
                &session,
                PromoteScope::InputAtIdle,
                &mut || promoted.clone(),
                2,
            )
            .map_err(|e| e.to_string())
    })??;
    Ok(())
}

/// Decode the user pixels the provider continuation carries.
fn pixels(input: &[CodexInputItem]) -> Result<Vec<u8>, String> {
    let image = input
        .iter()
        .find_map(|item| {
            if let CodexInputItem::ImageUser { text, images } = item {
                assert_eq!(text.as_str(), "describe image");
                images.items().first()
            } else {
                None
            }
        })
        .ok_or("actual provider continuation has no user pixels")?;
    assert_eq!(image.dimensions(), (8, 6));
    base64::engine::general_purpose::STANDARD
        .decode(image.encoded())
        .map_err(|e| e.to_string())
}

#[test]
fn user_pixels_survive_admission_promotion_and_restart_and_missing_pixels_refuse(
) -> Result<(), String> {
    let mut fixture = Fixture::new("user-images")?;
    let images = [capture_user_png(&fixture)?];
    admit_and_promote_user_image(&fixture, &images)?;
    let before = fixture
        .continuation(fixture.input.clone())?
        .request_input("describe image", false)?;
    assert!(!before
        .iter()
        .any(|item| matches!(item, CodexInputItem::AssistantResponseStart)));
    let original = pixels(&before)?;
    let later: MessageId = "msg_image_retention_next".parse().map_err(|_| "later")?;
    let retained = {
        let (artifacts, session, later) = (
            Arc::clone(fixture.artifacts()?),
            fixture.session.clone(),
            later.clone(),
        );
        fixture.on_writer(move |inbox| {
            super::super::retained_users::prefix(
                inbox,
                &artifacts,
                &super::super::ProductContinuationHost,
                (&session, &later),
                grapt_types::EventSeq::new(1_000_000),
                true,
                super::super::retained_users::RetainedBudget::for_window(None, true),
            )
        })??
    };
    assert_eq!(
        retained, before,
        "retention changed original text or pixels"
    );
    fixture.close();
    let reopened = fixture.reopen(fixture.input.clone())?;
    assert_eq!(
        pixels(&reopened.request_input("describe image", false)?)?,
        original
    );
    // Only this private fixture's captured object is removed: an immutable
    // reference with missing pixels must fail rather than become text-only.
    let id = images[0].id().as_str();
    std::fs::remove_file(
        fixture
            .artifact_root
            .join("objects")
            .join(&id[..2])
            .join(id),
    )
    .map_err(|e| e.to_string())?;
    assert!(reopened.request_input("describe image", false).is_err());
    let (artifacts, session) = (Arc::clone(&reopened.artifacts), fixture.session.clone());
    assert!(
        super::super::test_support::on_test_writer(reopened.test_gateway(), move |inbox| {
            super::super::retained_users::prefix(
                inbox,
                &artifacts,
                &super::super::ProductContinuationHost,
                (&session, &later),
                grapt_types::EventSeq::new(1_000_000),
                true,
                super::super::retained_users::RetainedBudget::for_window(None, true),
            )
        })?
        .is_err(),
        "retention silently downgraded missing pixels to text"
    );
    Ok(())
}
