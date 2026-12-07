//! SQLite JSON expressions report malformed stored data through the query error.

pub(crate) fn is_malformed(error: &rusqlite::Error) -> bool {
    matches!(error, rusqlite::Error::SqliteFailure(_, Some(detail)) if detail == "malformed JSON")
}
