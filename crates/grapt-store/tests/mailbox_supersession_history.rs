//! Consumed supersession history must not prevent reading new mail.
use crate::mailbox_text_integrity::message;
use grapt_store::EventStore;
use grapt_types::{MailboxCursor, SeatRecipientId};

type Result<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

#[test]
fn consumed_supersession_history_keeps_new_mail_readable() -> Result {
    let mut store = EventStore::open_in_memory()?;
    let recipient = SeatRecipientId::new("seat-reader").ok_or("recipient")?;
    for index in 0..1_001 {
        let target = message(&format!("msg-target-{index}"), None)?;
        let replacement = message(
            &format!("msg-replacement-{index}"),
            Some(target.id().as_str()),
        )?;
        store.admit_mailbox_message(&recipient, &target)?;
        store.admit_mailbox_message(&recipient, &replacement)?;
        store.consume_mailbox_message(&recipient, target.id())?;
        store.consume_mailbox_message(&recipient, replacement.id())?;
    }
    let live = message("msg-live", None)?;
    store.admit_mailbox_message(&recipient, &live)?;
    let page = store.read_actionable_mailbox(&recipient, MailboxCursor::START, 1);
    assert!(page.is_ok(), "consumed history blocked new mail: {page:?}");
    let page = page?;
    assert_eq!(page.body_bytes, live.body().as_str().len());
    assert!(page.next_after.is_none(), "only the new message remains");
    Ok(())
}
