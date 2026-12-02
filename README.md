# LaraBug for Rust

The LaraBug SDK for Rust applications, with first class support for [Laravel Rust](https://laravel.com/rust). It reports errors and panics to [LaraBug](https://www.larabug.com) as issues, and later the requests, queries, jobs and scheduled tasks around them.

This repository is private while the SDK is being built. Nothing here is published to crates.io yet, and the API will change.

## Status

1. `Dsn` parses the same DSN the PHP SDK uses (`LB_DSN`), so one project key works for both.
2. Everything else is the work of the spike: capturing an error and a panic, sending them without blocking the application, and the provider for Laravel Rust.

## Tests

Tests run on the Forgejo mirror at git.intil.li, not on GitHub Actions. Every push to GitHub syncs the mirror, the workflow in `.forgejo/workflows` runs there, and the result is reported back to the commit on GitHub as a status.

To run them locally:

```
cargo fmt --all --check
cargo clippy --all-targets --all-features -- -D warnings
cargo test --all-features
```

## License

MIT, like the PHP SDK. See `LICENSE`.
