//! A failed oversized input never blocks later short inputs, through the
//! shipped process: under a 58K window a 16,006-byte input fails, and short
//! follow-ups reach the provider without it, after a manual compact and after
//! a restart, with the omitted input named and kept in durable history.
use super::*;

impl Journey {
    fn constrained(label: &str, scripts: Vec<Script>) -> Self {
        let root = root(label);
        prepare(&root, 120_000);
        prepare_model_inventory(&root, 58_000);
        set_compaction(&root, serde_json::json!({"server_side":false}));
        let provider = ProviderFixture::start(scripts);
        let mut child = spawn(&root, provider.address);
        let address = await_ready(&root, &mut child);
        let session = create(address);
        Self {
            root,
            provider,
            child,
            address,
            session,
        }
    }

    /// A fresh process counts each request itself: the fixture reports 11
    /// input tokens a call, so a confirmed prefix would admit anything.
    fn restart(&mut self) {
        self.child.stop_after_witness(&self.root);
        self.child = spawn(&self.root, self.provider.address);
        self.address = await_ready(&self.root, &mut self.child);
    }

    /// The oversized input fails; every later request names it, never
    /// resends it, and the store keeps it whole.
    fn fails_large(&self) -> String {
        let large = "q".repeat(16_006);
        self.prompt("msg_fir_large", &large);
        manual_compaction::assert_carried(
            &self.root,
            "msg_fir_large",
            "session.execution.failed.1",
        );
        permission_residuals::wait_session_idle(self.address, &self.session);
        large
    }

    fn assert_named(&self, large: &str, from: usize) {
        for body in &locked(&self.provider.bodies)[from..] {
            assert!(!body.contains(&large[..1024]), "resent");
            assert!(
                body.contains("msg_fir_large") && body.contains("is omitted from this request")
            );
        }
        let db = rusqlite::Connection::open(self.root.join("database.sqlite3"));
        let kept = db.and_then(|db| {
            db.query_row(
                "SELECT COUNT(*) FROM event WHERE instr(data, ?1) > 0",
                [large],
                |row| row.get::<_, i64>(0),
            )
        });
        assert!(kept.is_ok_and(|kept| kept > 0), "input lost");
    }
}

#[test]
fn fir_short_follow_ups_after_a_failed_oversized_input_reach_the_provider() {
    let _journey = process_journey_custody();
    let answers = ["a", "b", OBJECTIVE, "c", OBJECTIVE, "d", "e"];
    let mut journey = Journey::constrained(
        "fir-history",
        answers.into_iter().map(Script::SuccessText).collect(),
    );
    journey.succeeds("msg_fir_one", &"t".repeat(600));
    journey.succeeds("msg_fir_two", &"k".repeat(600));
    journey.restart();
    let large = journey.fails_large();
    journey.succeeds("msg_fir_follow", "a short follow-up");
    let path = format!("/api/session/{}/compact", journey.session);
    json(journey.address, "POST", &path, "{}");
    journey.succeeds("msg_fir_compacted", "a follow-up after compact");
    journey.restart();
    journey.succeeds("msg_fir_restarted", "a follow-up after restart");
    // The oversized input's own summary call is the third request.
    journey.assert_named(&large, 3);
    let calls = journey.provider.calls.load(Ordering::SeqCst);
    journey.finish(calls, 2);
}

/// No assistant content precedes the failure: the provider refuses the
/// Session's first input for its size.
#[test]
fn fir_a_short_input_after_a_failed_first_input_reaches_the_provider() {
    let _journey = process_journey_custody();
    let refused = Script::Refused {
        status: 400,
        body: r#"{"error":{"code":"context_length_exceeded","message":"too long","type":"invalid_request_error"}}"#,
    };
    let journey = Journey::constrained(
        "fir-no-assistant",
        vec![refused, Script::SuccessText("answered")],
    );
    let large = journey.fails_large();
    journey.succeeds("msg_fir_follow", "a short follow-up");
    journey.assert_named(&large, 1);
    journey.finish(2, 0);
}
