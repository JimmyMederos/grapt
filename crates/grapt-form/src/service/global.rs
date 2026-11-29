//! Global form lifecycle methods on [`FormService`].

use grapt_store::{AggregateId, EventStore, GovernedTransaction, HeldWriters};
use grapt_types::{EventId, FormId};
use serde_json::{json, Value};

use super::{FormError, FormProjector, FormService};
use crate::global::GlobalFormBinding;

fn bound_payload(value: &Value) -> Result<(), FormError> {
    struct Size(usize);
    impl std::io::Write for Size {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            // Leave room for the typed owner and event coordinates.
            if bytes.len() > (240 * 1024usize).saturating_sub(self.0) {
                return Err(std::io::Error::other("global form payload byte bound"));
            }
            self.0 += bytes.len();
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    serde_json::to_writer(Size(0), value)
        .map_err(|_| FormError::Global("global form payload byte bound".into()))
}

impl FormService {
    pub fn catch_up_global_on(
        store: &mut EventStore,
        id: &FormId,
    ) -> Result<grapt_store::CaughtUp, FormError> {
        store
            .catch_up(&AggregateId::Form(id.clone()), &mut FormProjector)
            .map_err(FormError::Store)
    }
    pub fn answer_global_on(
        store: &mut EventStore,
        event: &EventId,
        id: &FormId,
        binding: &GlobalFormBinding,
        answer: &Value,
        created_ms: i64,
    ) -> Result<grapt_types::CasOutcome, FormError> {
        bound_payload(answer)?;
        let outcome = Self::settle_on(
            store,
            event,
            id,
            "form.replied",
            |_| json!({"answer":answer}),
            created_ms,
            Some(binding),
        )?;
        if matches!(
            outcome,
            grapt_types::CasOutcome::Applied | grapt_types::CasOutcome::AlreadyTerminal
        ) {
            store.release_held_writer(&AggregateId::Form(id.clone()));
        }
        Ok(outcome)
    }

    pub fn cancel_global_on(
        store: &mut EventStore,
        event: &EventId,
        id: &FormId,
        binding: &GlobalFormBinding,
        created_ms: i64,
    ) -> Result<grapt_types::CasOutcome, FormError> {
        let outcome = Self::settle_on(
            store,
            event,
            id,
            "form.cancelled",
            |_| json!({}),
            created_ms,
            Some(binding),
        )?;
        if matches!(
            outcome,
            grapt_types::CasOutcome::Applied | grapt_types::CasOutcome::AlreadyTerminal
        ) {
            store.release_held_writer(&AggregateId::Form(id.clone()));
        }
        Ok(outcome)
    }

    /// Check before electing a new global aggregate. Creation checks again in its transaction.
    pub fn check_global_capacity(store: &EventStore) -> Result<(), FormError> {
        check_capacity(store.connection())
    }

    /// The caller elects the form aggregate before asking. Append never elects.
    pub fn create_global_on(
        store: &mut EventStore,
        event: &EventId,
        id: &FormId,
        binding: &GlobalFormBinding,
        info: &Value,
        created_ms: i64,
    ) -> Result<(), FormError> {
        bound_payload(info)?;
        let validated = GlobalFormBinding::decode(&binding.wire()).map_err(FormError::Global)?;
        if &validated != binding {
            return Err(FormError::Global(
                "global form binding changed during validation".into(),
            ));
        }
        let held = store.held_writers();
        let tx = store.governed_transaction()?;
        check_capacity(&tx)?;
        let data = json!({"formID":id.as_str(), "owner":binding.wire(), "form":info});
        Self::append_global(&tx, &held, id, event, "form.created", &data, created_ms)?;
        tx.commit()?.discard();
        Ok(())
    }

    pub(crate) fn append_global(
        tx: &GovernedTransaction<'_>,
        held: &HeldWriters,
        form: &FormId,
        event: &EventId,
        kind: &str,
        data: &Value,
        created_ms: i64,
    ) -> Result<(), FormError> {
        let aggregate = AggregateId::Form(form.clone());
        EventStore::append_within(
            tx,
            grapt_store::AppendInput {
                id: event,
                writer: held.token(&aggregate)?,
                aggregate,
                kind_name: kind,
                version: grapt_types::EventVersion::new(2).ok_or(FormError::Version)?,
                created_ms,
                data,
            },
            &mut [&mut FormProjector],
        )?;
        Ok(())
    }
}

fn check_capacity(connection: &rusqlite::Connection) -> Result<(), FormError> {
    let pending: i64 = connection.query_row(
        "SELECT COUNT(*) FROM (SELECT 1 FROM form_request WHERE status IN ('pending','suspended') LIMIT 128)",
        [], |row| row.get(0),
    )?;
    if pending >= 128 {
        return Err(FormError::Global("pending form bound reached".into()));
    }
    Ok(())
}
