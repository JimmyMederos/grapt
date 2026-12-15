//! Complete, bounded public history for file export, independent of the reading window.
use super::prepared::{Accepted, Done, PreparedCall, Route, Step};
use super::session_export::{Reading, SessionExport};
use super::*;
use grapt_api::wire::{decode_page, SessionMessagesResponseDto};
use std::collections::BTreeSet;

const MAX_EXPORT_BYTES: usize = 64 * 1024 * 1024;
const MAX_EXPORT_ROWS: usize = 100_000;
const MAX_EXPORT_PAGES: usize = 2_000;

impl<C: Connection> Client<C> {
    /// Read every page of the selected Session's history as prepared steps,
    /// before anything exportable is returned. This does not move the
    /// selected session, live projection or reading window. Settles as
    /// [`Done::Exported`].
    pub fn prepare_export(&mut self) -> Result<PreparedCall, ClientError> {
        let session = self.selected.clone().ok_or(ClientError::NoSelection)?;
        self.export_page(Reading {
            export: SessionExport {
                session,
                data: Vec::new(),
            },
            cursor: None,
            cursors: BTreeSet::new(),
            ids: BTreeSet::new(),
            bytes_read: 0,
            pages: 0,
        })
    }

    /// Fold one page in: the next page's read, or the complete history.
    pub(super) fn accept_export(
        &mut self,
        mut reading: Reading,
        answer: Result<Vec<u8>, ClientError>,
    ) -> Result<Accepted, ClientError> {
        let bytes = answer?;
        if self.selected.as_ref() != Some(&reading.export.session) {
            return Err(refused(
                "the Session changed during the export; no file written",
            ));
        }
        reading.bytes_read = reading
            .bytes_read
            .checked_add(bytes.len())
            .filter(|bytes| *bytes <= MAX_EXPORT_BYTES)
            .ok_or_else(|| refused("history exceeds the 64 MiB export read bound"))?;
        let page: SessionMessagesResponseDto =
            decode_page(&bytes, crate::wire::limits()?).map_err(crate::wire::WireError::from)?;
        let rows = page.data().get().as_slice();
        if rows.len() > 200
            || reading.export.data.len().saturating_add(rows.len()) > MAX_EXPORT_ROWS
        {
            return Err(refused("history exceeds the export row bound"));
        }
        let next = page
            .cursor()
            .get()
            .next()
            .as_value()
            .map(|value| value.as_str().to_owned());
        if next.is_some() && rows.is_empty() {
            return Err(refused("empty history page still offers a continuation"));
        }
        for row in rows {
            if !reading.ids.insert(crate::wire::row_id(row)) {
                return Err(refused(
                    "history repeats a message; export would be incomplete",
                ));
            }
        }
        reading.export.data.extend_from_slice(rows);
        let Some(next) = next else {
            return Ok(Accepted::Done(Done::Exported(Box::new(reading.export))));
        };
        if next.is_empty() || !reading.cursors.insert(next.clone()) {
            return Err(refused("history cursor cycle or empty cursor"));
        }
        reading.cursor = Some(next);
        self.export_page(reading).map(Accepted::Next)
    }

    /// The read of the export's next page, within the page bound.
    fn export_page(&mut self, mut reading: Reading) -> Result<PreparedCall, ClientError> {
        if reading.pages >= self.bounds.max_message_pages.min(MAX_EXPORT_PAGES) {
            return Err(refused(
                "history exceeds the export page bound; no file written",
            ));
        }
        reading.pages += 1;
        let session = reading.export.session.clone();
        let cursor = reading.cursor.clone();
        let route = Route {
            page: Some(Page::Window {
                cursor: cursor.as_deref(),
                descending: false,
            }),
            ..Route::new(
                Operation::Session(SessionOperation::MessageList),
                Some(&session),
            )
        };
        self.prepare_call(Step::Export(Box::new(reading)), route)
    }
}

fn refused(reason: &str) -> ClientError {
    crate::wire::WireError::Invalid {
        what: "session export",
        value: reason.into(),
    }
    .into()
}
