# LaraBug for Rust

The LaraBug SDK for Rust applications, with first class support for [Laravel Rust](https://laravel.com/rust). It reports errors and panics to [LaraBug](https://www.larabug.com) as issues, and later the requests, queries, jobs and scheduled tasks around them.

This repository is private while the SDK is being built. Nothing here is published to crates.io yet, and the API will change.

## Status

A spike. Errors and panics reach LaraBug through the endpoint the PHP SDK uses, from a plain Rust program and from Laravel Rust. `SPIKE.md` says what works, what the server still lacks for Rust, and what a first release will take.

## Laravel Rust

Add the crate with the `laravel` feature, register the provider in `src/app.rs`, and set `LB_DSN` in `.env`:

```rust
Application::configure()
    .with_providers(|providers| {
        providers.add(larabug::laravel::LaraBugServiceProvider);
    })
```

```ini
LB_DSN=https://login-key:project-key@www.larabug.com/api/log
LB_ENVIRONMENTS=production
```

Every failure the framework reports then arrives in LaraBug: a `5xx` from a handler, a panic, a failed job, a failed scheduled task, and anything passed to `laravel::report`. `sample/` is a small application that does each of them.

## A plain Rust program

```rust
let _larabug = larabug::Config::from_env().map(larabug::init);

if let Err(error) = std::fs::read_to_string("settings.toml") {
    larabug::report(&error);
}
```

Panics are reported too. Keep the guard `init` returns for as long as the program runs; dropping it waits up to two seconds for reports still in the queue. `examples/plain.rs` is a complete program.

A release build has no debug info by default, and then a report has no file or line for anything but a panic. Add this to the application's `Cargo.toml` to keep them, at about 13 % more binary:

```toml
[profile.release]
debug = "line-tables-only"
```

The core needs Rust 1.88. The `laravel` feature needs Rust 1.99, like Laravel Rust.

## Tests

Tests run on the Forgejo mirror at git.intil.li, not on GitHub Actions. Every push to GitHub syncs the mirror, the workflow in `.forgejo/workflows` runs there, and the result is reported back to the commit on GitHub as a status.

To run them locally:

```
cargo fmt --all --check
cargo clippy --all-targets -- -D warnings
cargo clippy --all-targets --all-features -- -D warnings
cargo test
cargo test --all-features
```

## License

MIT, like the PHP SDK. See `LICENSE`.
