//! The LaraBug suite for Rust: a Laravel Rust application that fires scenarios
//! at a LaraBug install and checks what arrived.
//!
//! Everything the suite can fire is listed in one place, `scenarios.rs`. The
//! commands `suite:list` and `suite:run` read that list.

mod app;
mod config;
mod console;
pub mod http;
pub mod jobs;
mod readback;
mod runner;
pub mod scenarios;

pub use app::configure;
