# A plain Rust program

Published at https://www.larabug.com/docs/rust/plain-rust.

Without Laravel Rust, the crate reports errors and panics from any Rust program, and compiles no web framework. Add it without features:

```toml
[dependencies]
larabug = "0.2"
```

Start it once, at the top of `main`:

```rust
fn main() {
    let _larabug = larabug::Config::from_env().map(larabug::init);

    if let Err(error) = std::fs::read_to_string("settings.toml") {
        larabug::report(&error);
    }
}
```

`Config::from_env` reads `LB_DSN`, and `APP_ENV` and `LB_RELEASE` when they are set. Panics are reported too. Keep the guard that `init` returns for as long as the program runs. Dropping it waits up to two seconds for reports still in the queue. [`examples/plain.rs`](https://github.com/LaraBug/larabug-rust/blob/main/examples/plain.rs) is a complete program.

To have LaraBug check the program's dependencies for known vulnerabilities, build its `Cargo.lock` into the binary:

```rust
let _larabug = larabug::Config::from_env().map(|mut config| {
    config.cargo_lock = Some(larabug::cargo_lock!());
    larabug::init(config)
});
```

`Config::cve_scan` decides whether they are sent, as `LB_CVE_ENABLED` does in a Laravel Rust application. [Dependencies](dependencies.md) says when and what.

Telemetry needs Laravel Rust, so a plain program sends errors, panics and dependencies only. The [API documentation](https://docs.rs/larabug) describes every field of `Config`. [Release builds](installation.md#release-builds), [what it does to your application](installation.md#what-it-does-to-your-application) and [privacy](privacy.md) apply here as well.
