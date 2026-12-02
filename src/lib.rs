//! The LaraBug SDK for Rust.
//!
//! Only the DSN lives here so far: the address and the two keys an
//! application reports with, in the same form the PHP SDK reads from `LB_DSN`.

mod dsn;

pub use dsn::{Dsn, DsnError};
