use super::*;
use grapt_types::CompactionTrigger;

fn every_capacity() -> [(Bound, Unit, &'static str); 11] {
    let request_context = "conversation exceeds bounded request context; compaction required";
    let retained_history = "summary and retained history exceed the request bound";
    [
        (Bound::Conversation, Unit::Bytes, request_context),
        (Bound::Conversation, Unit::ImageBytes, request_context),
        (Bound::Conversation, Unit::Images, request_context),
        (Bound::Conversation, Unit::Items, request_context),
        (
            Bound::ResponseGroups,
            Unit::Items,
            "response groups exceed the request item bound",
        ),
        (Bound::SummaryAndRetained, Unit::Bytes, retained_history),
        (
            Bound::SummaryAndRetained,
            Unit::ImageBytes,
            retained_history,
        ),
        (Bound::SummaryAndRetained, Unit::Images, retained_history),
        (Bound::SummaryAndRetained, Unit::Items, retained_history),
        (Bound::CapturedMail, Unit::Items, request_context),
        (Bound::CapturedMail, Unit::Bytes, request_context),
    ]
}

#[test]
fn every_capacity_reads_exactly_as_its_old_refusal_and_asks_for_structural_compaction() {
    for (bound, unit, text) in every_capacity() {
        let error = ContextError::capacity(bound, unit, 513, 512);
        assert_eq!(error.to_string(), text, "{bound:?}/{unit:?}");
        assert_eq!(
            error.compaction_trigger(),
            Some(CompactionTrigger::StructuralBound),
            "{bound:?}/{unit:?}"
        );
        assert_eq!(
            error.capacity_bound(),
            Some(Capacity {
                bound,
                unit,
                observed: 513,
                limit: 512
            })
        );
        assert_eq!(String::from(error), text, "{bound:?}/{unit:?}");
    }
}

#[test]
fn a_failure_never_compacts_even_when_it_spells_a_capacity_refusal() {
    for (_, _, text) in every_capacity() {
        for error in [
            ContextError::from(text),
            ContextError::from(text.to_owned()),
        ] {
            assert!(matches!(&error, ContextError::Failed(detail) if detail == text));
            assert_eq!(error.compaction_trigger(), None, "{text}");
            assert_eq!(error.capacity_bound(), None, "{text}");
        }
    }
    let unreadable = ContextError::from("conversation user history is unreadable: disk I/O error");
    assert_eq!(unreadable.compaction_trigger(), None);
    assert_eq!(
        String::from(unreadable),
        "conversation user history is unreadable: disk I/O error"
    );
}

#[test]
fn captured_mail_keeps_its_unit_and_its_failures() {
    use grapt_session::inbox::operation_mail::PresentedRowsError;
    let rows = ContextError::from(PresentedRowsError::Rows { limit: 128 });
    assert_eq!(
        rows.capacity_bound(),
        Some(Capacity {
            bound: Bound::CapturedMail,
            unit: Unit::Items,
            observed: 129,
            limit: 128
        })
    );
    let bytes = ContextError::from(PresentedRowsError::SourceBytes {
        charge: 700,
        remaining: 600,
    });
    assert_eq!(
        bytes.capacity_bound(),
        Some(Capacity {
            bound: Bound::CapturedMail,
            unit: Unit::Bytes,
            observed: 700,
            limit: 600
        })
    );
    for error in [
        PresentedRowsError::Rows { limit: 128 },
        PresentedRowsError::SourceBytes {
            charge: 700,
            remaining: 600,
        },
    ] {
        assert_eq!(
            error.to_string(),
            "conversation exceeds bounded request context; compaction required"
        );
    }
    let failed = ContextError::from(PresentedRowsError::Failed(
        grapt_session::inbox::operation_mail::OperationMailError::Unsupported(
            "unknown agent mail capture version",
        ),
    ));
    assert_eq!(failed.compaction_trigger(), None);
    assert_eq!(failed.to_string(), "unknown agent mail capture version");
    assert!(std::error::Error::source(&failed).is_some_and(|source| {
        source.is::<grapt_session::inbox::operation_mail::OperationMailError>()
    }));
}

#[test]
fn push_context_enforces_max_request_images_independently_of_bytes() -> Result<(), String> {
    use grapt_provider::{CodexToolText, ImageDetail, ImageMedia, InputImage, InputImages};
    let image = InputImage::try_new(ImageMedia::Png, "YWJj".into(), ImageDetail::High, 8, 6)
        .map_err(|e| e.to_string())?;
    let mut rows = Vec::new();
    let mut bytes = ContextBytes::default();
    for seq in 0..MAX_REQUEST_IMAGES {
        let item = CodexInputItem::ImageUser {
            text: CodexToolText::try_new("img".into()).map_err(|e| e.to_string())?,
            images: InputImages::try_new(vec![image.clone()]).map_err(|e| e.to_string())?,
        };
        push_context(&mut rows, &mut bytes, seq as u64, item).map_err(|e| e.to_string())?;
    }
    assert_eq!(bytes.image_count, MAX_REQUEST_IMAGES);
    let overflow = CodexInputItem::ImageUser {
        text: CodexToolText::try_new("img".into()).map_err(|e| e.to_string())?,
        images: InputImages::try_new(vec![image]).map_err(|e| e.to_string())?,
    };
    let err = push_context(&mut rows, &mut bytes, MAX_REQUEST_IMAGES as u64, overflow)
        .err()
        .ok_or("expected image count overflow")?;
    assert_eq!(
        err.compaction_trigger(),
        Some(CompactionTrigger::StructuralBound)
    );
    assert_eq!(
        err.capacity_bound(),
        Some(Capacity {
            bound: Bound::Conversation,
            unit: Unit::Images,
            observed: (MAX_REQUEST_IMAGES + 1) as u64,
            limit: MAX_REQUEST_IMAGES as u64,
        })
    );
    Ok(())
}
