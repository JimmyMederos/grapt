use std::error::Error;
use std::fmt;
use std::ops::Deref;
use std::sync::Arc;

/// A cause shared by observations of the same attempt or drain failure.
#[derive(Debug)]
pub struct SharedError<E: ?Sized>(Arc<E>);

impl<E> From<E> for SharedError<E> {
    fn from(error: E) -> Self {
        Self(Arc::new(error))
    }
}

impl SharedError<dyn Error + Send + Sync> {
    pub(crate) fn erased(error: impl Error + Send + Sync + 'static) -> Self {
        Self(Arc::new(error))
    }
}

impl<E: ?Sized> Clone for SharedError<E> {
    fn clone(&self) -> Self {
        Self(Arc::clone(&self.0))
    }
}

// thiserror dereferences to the concrete cause exposed through Error::source.
impl<E: ?Sized> Deref for SharedError<E> {
    type Target = E;

    fn deref(&self) -> &E {
        &self.0
    }
}

impl<E: fmt::Display + ?Sized> fmt::Display for SharedError<E> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self.0.as_ref(), formatter)
    }
}

impl<E: fmt::Display + ?Sized> PartialEq for SharedError<E> {
    fn eq(&self, other: &Self) -> bool {
        self.to_string() == other.to_string()
    }
}

impl<E: fmt::Display + ?Sized> Eq for SharedError<E> {}
