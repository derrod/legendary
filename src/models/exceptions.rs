//! Error types for the legendary models layer.
//!
//! Port of legendary/models/exceptions.py.
//!
//! Deviations: none - direct thiserror port of Python's
//! InvalidCredentialsError(Exception).

use thiserror::Error;

/// Raised when the Epic account credentials are invalid or rejected by the
/// OAuth / login flow.
///
/// Direct port of Python's InvalidCredentialsError(Exception).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Error)]
#[error("invalid credentials")]
pub struct InvalidCredentialsError;
