//! A Laravel Rust application that fails in every way LaraBug should hear
//! about: a request that returns an error, a request that panics, a queued job
//! that fails, and a scheduled task that fails.

mod app;
mod console;
pub mod http;
pub mod jobs;

pub use app::configure;
