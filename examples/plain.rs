//! The SDK in a plain Rust program, without any web framework.
//!
//! ```text
//! LB_DSN=http://login-key:project-key@127.0.0.1:8765/api/log cargo run --example plain
//! ```
//!
//! Reports an error with its cause, then panics on a worker thread. The guard
//! in `main` waits for both reports before the program exits.

use std::thread;

fn main() {
    let Some(config) = larabug::Config::from_env() else {
        eprintln!("Set LB_DSN to a LaraBug DSN to run this example.");
        return;
    };

    let _larabug = larabug::init(config);

    if let Err(error) = load_settings("settings.toml") {
        larabug::report(&error);
    }

    let worker = thread::Builder::new()
        .name("importer".to_string())
        .spawn(|| import_rows(&[]))
        .expect("the thread starts");
    let _ = worker.join();
}

#[derive(Debug)]
struct SettingsError(std::io::Error);

impl std::fmt::Display for SettingsError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("the settings can't be loaded")
    }
}

impl std::error::Error for SettingsError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.0)
    }
}

fn load_settings(path: &str) -> Result<String, SettingsError> {
    std::fs::read_to_string(path).map_err(SettingsError)
}

fn import_rows(rows: &[u32]) -> u32 {
    rows[3]
}
