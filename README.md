<a href="https://www.larabug.com" target="_blank"><img width="150" src="https://raw.githubusercontent.com/LaraBug/larabug-rust/main/.github/assets/logo.png" alt="LaraBug"></a>

# LaraBug Rust SDK

Official Rust SDK for [larabug.com](https://www.larabug.com), with first class support for [Laravel Rust](https://laravel.com/rust).

[![Software License](https://img.shields.io/crates/l/larabug)](https://github.com/LaraBug/larabug-rust/blob/main/LICENSE)
[![Latest Version on crates.io](https://img.shields.io/crates/v/larabug)](https://crates.io/crates/larabug)
[![Tests](https://img.shields.io/github/checks-status/LaraBug/larabug-rust/main?label=tests)](https://github.com/LaraBug/larabug-rust/commits/main)
[![Total Downloads](https://img.shields.io/crates/d/larabug)](https://crates.io/crates/larabug)
[![Documentation](https://img.shields.io/docsrs/larabug)](https://docs.rs/larabug)

It reports to LaraBug:

- **Errors and panics**, as issues, with the request, job, scheduled task or command they came from.
- **Telemetry** for Laravel Rust: requests with their queries, cache calls, outgoing requests and mail, queue jobs, commands, scheduled tasks and logs. On by default, as in the PHP SDK.
- **Your dependencies**, from the `Cargo.lock` built into your binary, so LaraBug can check them for known vulnerabilities.

## Quick start

Add the crate with its `laravel` feature to your `Cargo.toml`:

```toml
[dependencies]
larabug = { version = "0.3", features = ["laravel"] }
```

Set the DSN of your LaraBug application in `.env`. It is the same DSN the PHP SDK uses:

```ini
LB_DSN=https://login-key:project-key@www.larabug.com/api/log
```

Register the provider in `src/app.rs`:

```rust
Application::configure()
    .with_providers(|providers| {
        providers.add(larabug::laravel::LaraBugServiceProvider);
    })
```

Then send a test report. The command says whether LaraBug accepted it, or why not:

```
laravel larabug:test
```

It reports in `production` only, until you list other environments in `LB_ENVIRONMENTS`.

## A plain Rust program

Without Laravel Rust, add `larabug = "0.3"` and start it at the top of `main`. Errors you pass to `report` and panics are sent. Keep the guard that `init` returns for as long as the program runs:

```rust
fn main() {
    let _larabug = larabug::Config::from_env().map(larabug::init);

    if let Err(error) = std::fs::read_to_string("settings.toml") {
        larabug::report(&error);
    }
}
```

## Documentation

Everything else is in the documentation on larabug.com:

- [Installation](https://www.larabug.com/docs/rust/installation): the user, panics, release builds and what the SDK does to your application.
- [Configuration](https://www.larabug.com/docs/rust/configuration): every setting with its default.
- [Telemetry](https://www.larabug.com/docs/rust/telemetry): settings, sampling, linking errors to requests and jobs, and what it costs.
- [Dependencies](https://www.larabug.com/docs/rust/dependencies): building the lockfile in, and when it is sent.
- [A plain Rust program](https://www.larabug.com/docs/rust/plain-rust)
- [Privacy](https://www.larabug.com/docs/rust/privacy): what is masked before anything leaves your application.

The API is documented on [docs.rs](https://docs.rs/larabug), and [`CHANGELOG.md`](https://github.com/LaraBug/larabug-rust/blob/main/CHANGELOG.md) lists what each version does.

## Related

- [LaraBug Laravel SDK](https://github.com/LaraBug/LaraBug). The SDK for PHP and Laravel.
- [LaraBug JavaScript SDK](https://github.com/LaraBug/larabug-js). Frontend error tracking for vanilla JavaScript, React, Vue 3, and Inertia.js.

## Laravel Rust versions

Cargo treats each 0.x version of `laravel-rust` as a different crate, so each minor version of `larabug` works with one minor version of Laravel Rust, the newest when it was released:

| Laravel Rust | larabug |
| --- | --- |
| 0.4 | 0.3 |
| 0.2 and 0.3 | none, upgrade the framework to 0.4 |
| 0.1 | 0.2 |

## Cargo features

| Feature | What it adds |
| --- | --- |
| `laravel` | The service provider for Laravel Rust 0.4, with telemetry. Needs Rust 1.99, like the framework. |
| `platform-certs` | Checks certificates against the operating system's store instead of the built in list. For a self hosted LaraBug with a certificate from your own authority. |
| `telemetry` | Telemetry for Laravel Rust, through the framework's OpenTelemetry support. `laravel` turns it on, and it turns on `laravel`. |

Without features the crate needs Rust 1.88, and compiles no web framework.

## Contributing

Please see [CONTRIBUTING](https://github.com/LaraBug/larabug-rust/blob/main/.github/CONTRIBUTING.md) for details.

Tests run on the Forgejo mirror at git.intil.li, not on GitHub Actions. Every push to GitHub syncs the mirror, the workflow in `.forgejo/workflows` runs there, and the result is reported back to the commit on GitHub as a status. To run them locally:

```
cargo fmt --all --check
cargo clippy --all-targets -- -D warnings
cargo clippy --all-targets --all-features -- -D warnings
cargo test
cargo test --all-features
```

## Security

If you discover a security problem, please do not open a public issue. Report it to the contact in LaraBug's [security.txt](https://www.larabug.com/.well-known/security.txt) instead.

## License

The LaraBug Rust SDK is open source software licensed under the [MIT license](https://opensource.org/licenses/MIT).
