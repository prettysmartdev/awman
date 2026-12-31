//! Recognising a full disk, and saying so in one fixed way.
//!
//! The operating system says "No space left on device", the standard library
//! "no storage space" and SQLite "database or disk is full". A user who has to
//! act on it gets [`NO_SPACE_LEFT`] for each of them.

use std::error::Error;
use std::io;

/// The text every message about a full disk contains.
pub const NO_SPACE_LEFT: &str = "no space left on device";

/// Whether `error`, or anything that caused it, is a full disk.
pub fn is_storage_full(error: &(dyn Error + 'static)) -> bool {
    let mut next = Some(error);
    while let Some(error) = next {
        if let Some(error) = error.downcast_ref::<io::Error>() {
            // `source` skips the error that an `io::Error` directly wraps.
            if io_is_full(error)
                || error
                    .get_ref()
                    .is_some_and(|inner| is_storage_full(inner as &(dyn Error + 'static)))
            {
                return true;
            }
        }
        if error
            .downcast_ref::<rusqlite::Error>()
            .is_some_and(sqlite_is_full)
            || error
                .downcast_ref::<serde_json::Error>()
                .is_some_and(|e| e.io_error_kind() == Some(io::ErrorKind::StorageFull))
        {
            return true;
        }
        next = error.source();
    }
    false
}

/// Whether an error that is only available as text names a full disk.
pub fn text_says_storage_full(text: &str) -> bool {
    text.to_ascii_lowercase().contains(NO_SPACE_LEFT)
}

/// `error` as text; a full disk always reads [`NO_SPACE_LEFT`].
pub(crate) fn io_text(error: &io::Error) -> String {
    describe(error, is_storage_full(error))
}

/// As [`io_text`], for SQLite.
pub(crate) fn sqlite_text(error: &rusqlite::Error) -> String {
    describe(error, sqlite_is_full(error))
}

fn io_is_full(error: &io::Error) -> bool {
    error.kind() == io::ErrorKind::StorageFull
}

fn sqlite_is_full(error: &rusqlite::Error) -> bool {
    error.sqlite_error_code() == Some(rusqlite::ErrorCode::DiskFull)
}

fn describe(error: &dyn std::fmt::Display, full: bool) -> String {
    let text = error.to_string();
    if full && !text_says_storage_full(&text) {
        format!("{NO_SPACE_LEFT} ({text})")
    } else {
        text
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::data::error::DataError;

    fn sqlite_full() -> rusqlite::Error {
        rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_FULL),
            Some("database or disk is full".into()),
        )
    }

    #[test]
    fn every_kind_of_full_disk_is_recognised_and_named() {
        let kind_only = || io::Error::from(io::ErrorKind::StorageFull);
        for error in [
            DataError::io("/state/run.json", kind_only()),
            DataError::io("/state/run.json", io::Error::other(kind_only())),
            DataError::from(sqlite_full()),
            #[cfg(unix)]
            DataError::io("/state/run.json", io::Error::from_raw_os_error(28)),
        ] {
            assert!(is_storage_full(&error), "{error:?}");
        }
        for error in [
            DataError::io("/state/run.json", kind_only()),
            DataError::io("/state/run.json", io::Error::other(kind_only())),
            DataError::from(sqlite_full()),
        ] {
            assert!(error.to_string().contains(NO_SPACE_LEFT), "{error}");
        }
        // The cause stays readable beside the fixed text.
        assert!(sqlite_text(&sqlite_full()).contains("database or disk is full"));
    }

    #[test]
    fn other_failures_are_not_reported_as_a_full_disk() {
        let error = DataError::io(
            "/state/run.json",
            io::Error::from(io::ErrorKind::PermissionDenied),
        );
        assert!(!is_storage_full(&error));
        assert!(!text_says_storage_full(&error.to_string()));
        let busy = DataError::from(rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_BUSY),
            None,
        ));
        assert!(!is_storage_full(&busy));
        assert!(!text_says_storage_full(&busy.to_string()));
    }
}
