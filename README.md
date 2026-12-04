# LaraBug for Rust

The LaraBug SDK for Rust applications, with first class support for [Laravel Rust](https://laravel.com/rust). It reports errors and panics to [LaraBug](https://www.larabug.com) as issues.

This is a beta. It reports errors, and sends your dependencies so LaraBug can check them for known vulnerabilities. Requests, queries, jobs and scheduled tasks as telemetry come later. `CHANGELOG.md` lists what each version does.

While it is in beta, LaraBug accepts reports from this SDK only for accounts that have Rust enabled. For any other account `larabug:test` says so, and nothing is stored.

## Laravel Rust

Add the crate with its `laravel` feature:

```
cargo add larabug --features laravel
```

Register the provider in `src/app.rs`:

```rust
Application::configure()
    .with_providers(|providers| {
        providers.add(larabug::laravel::LaraBugServiceProvider);
    })
```

Set the DSN of your LaraBug application in `.env`. It is the same DSN the PHP SDK uses:

```ini
LB_DSN=https://login-key:project-key@www.larabug.com/api/log
```

Then check the setup. The command sends a test report and says whether LaraBug accepted it, or why not:

```
laravel larabug:test
```

From then on every failure the framework reports arrives in LaraBug: an error a handler returns with a `5xx` status, a panic, a queued job that failed for good, a scheduled task or a command that failed, and anything passed to `laravel::report`. Each says what it came from: the request with its URL, route and headers, the job with its queue and attempt, the task, or the command.

### Settings

| Variable | What it sets | Default |
| --- | --- | --- |
| `LB_DSN` | Where to report. Nothing is reported without it. | none |
| `LB_ENVIRONMENTS` | The environments (`APP_ENV`) to report in, comma separated. | `production` |
| `LB_RELEASE` | Your application's version, shown with each report. | none |
| `LB_CAPTURE_PANICS` | Whether the SDK installs its panic hook. | `true` |
| `LB_CVE_ENABLED` | Whether your dependencies are sent. `false` never, `true` from any build. See [Dependencies](#dependencies). | release builds outside `local` |

Like the PHP SDK, it only reports in the environments you list. To see reports from your own machine, add `local` to `LB_ENVIRONMENTS`.

To keep an error type out of LaraBug, use the framework's own `errors.dont_report::<E>()`.

### The user

Laravel Rust does not tell a package who is signed in. Add the user to the context in a middleware of your `web` group, and the SDK sends it with each report:

```rust
#[middleware]
pub async fn identify_user(auth: Auth<User>, request: Request, next: Next) -> laravel::Result<Response> {
    if let Some(user) = auth.user().await? {
        laravel::context::add("user", serde_json::json!({ "id": user.id, "email": user.email }));
    }

    Ok(next.run(request).await)
}
```

Other values you add with `laravel::context::add` arrive under the report's custom context.

### Panics

Laravel Rust catches a panic in a handler, a job or a task and reports it as an error, but by then the stack of where it happened is gone. So the SDK installs a panic hook that reports the panic with its stack, and skips the copy the framework reports a moment later. With `LB_CAPTURE_PANICS=false` the hook is not installed, and a panic arrives with its file and line only.

## A plain Rust program

```
cargo add larabug
```

```rust
fn main() {
    let _larabug = larabug::Config::from_env().map(larabug::init);

    if let Err(error) = std::fs::read_to_string("settings.toml") {
        larabug::report(&error);
    }
}
```

`Config::from_env` reads `LB_DSN`, and `APP_ENV` and `LB_RELEASE` when they are set. Panics are reported too. Keep the guard that `init` returns for as long as the program runs. Dropping it waits up to two seconds for reports still in the queue. `examples/plain.rs` is a complete program.

## Dependencies

LaraBug checks your dependencies for known vulnerabilities, as it does for Composer and npm. A deployed Rust application is one binary, and the `Cargo.lock` it was built from is usually not on the server. So you build the lockfile into the binary, and the SDK sends what is in it.

With Laravel Rust, in `src/app.rs`:

```rust
Application::configure()
    .with_providers(|providers| {
        providers.add(larabug::laravel::LaraBugServiceProvider);
    })
    .with_config(|config, _| {
        config.section_mut::<larabug::laravel::LaraBugConfig>().cargo_lock = Some(larabug::cargo_lock!());
    })
```

In a plain Rust program:

```rust
let _larabug = larabug::Config::from_env().map(|mut config| {
    config.cargo_lock = Some(larabug::cargo_lock!());
    larabug::init(config)
});
```

`cargo_lock!()` reads the `Cargo.lock` next to your crate's `Cargo.toml`. In a workspace the lockfile is at the workspace's root instead, so give its path relative to the crate, such as `larabug::cargo_lock!("../../Cargo.lock")`. A missing lockfile fails the build. A changed one rebuilds the crate, so the binary always carries the lockfile it was built with. It grows by the lockfile's size, usually 50 to 200 KB.

From then on the SDK sends the name, version and source of every package in it:

1. From its own thread, never from a request.
2. Once when the application starts, and once a day while it runs. A small file in the temporary directory remembers when LaraBug last answered for this lockfile, so a command that cron starts every minute sends it once a day too.
3. Only from a release build, and not in the `local` environment. `LB_CVE_ENABLED=true` sends from any build, and `LB_CVE_ENABLED=false` never sends. In a plain Rust program the same choice is `Config::cve_scan`.
4. When LaraBug answers that the lockfile has not changed, that your plan has no CVE scanning, or refuses it (CVE scanning is off for the application, or Rust is not enabled for your account yet), the SDK does not ask again for a day. When it answers that a limit is reached, the SDK pauses as it does for error reports.

Each package goes with its source as `Cargo.lock` writes it. Your own crates, and any other crate read from a path, have none, so LaraBug does not look them up. It only looks up crates from crates.io, and lists the others with where they came from. Credentials in a git or registry URL are removed before anything is sent. Nothing else about your application goes with it.

To send them right away and see what LaraBug says, for example from a deploy script:

```
laravel larabug:scan
```

It sends the lockfile built into the application. With `--lock path/to/Cargo.lock` it sends that file instead, and without either it sends `Cargo.lock` in the current directory.

## Release builds

A release build has no debug info by default. A report then has no file or line for anything but a panic, and a panic has no stack. Add this to your application's `Cargo.toml` to keep them:

```toml
[profile.release]
debug = "limited"
```

It made a small binary 13 % larger. Reports then have files, lines and full function names, like a debug build.

## What it does to your application

1. Reporting never waits. A report goes into a queue of 100 in memory, and a thread of the SDK's own sends it with a five second timeout. When the queue is full, the report is dropped. When LaraBug is down, your application does not notice.
2. After setup, nothing in the SDK returns an error or panics. Its own failures are logged at `debug` level under the `larabug` target.
3. The same error is sent at most once a minute. When LaraBug answers that your plan's limit is reached, or that there are too many requests, the SDK stops sending for as long as it is asked to.
4. With a lockfile built in, it writes one small file to the temporary directory, to remember when LaraBug last had your dependencies.
5. There is one exception to "never waits". A panic on the main thread, or any panic in a program built with `panic = "abort"`, ends the program. The panic hook then waits up to two seconds for its report to go out.

## What is masked

Before a report leaves your application:

1. The values of headers, context values, query parameters and route parameters whose name looks like a secret become `***`. The names are the PHP SDK's list (`*password*`, `*token*`, `*auth*`, `*secret*`, `*name*`, `*email*` and the rest), plus `cookie`, `set-cookie` and API keys.
2. In an error's message and its causes: the password in a URL, a bearer token, and the value of a secret written as `key=value`.

A report also quotes a few lines of source around each frame when the source is on the machine. In production it usually is not. Anything written in that source is sent as it is.

## Cargo features

| Feature | What it adds |
| --- | --- |
| `laravel` | The service provider for Laravel Rust. Needs Rust 1.99, like the framework. |
| `platform-certs` | Checks certificates against the operating system's store instead of the built in list. For a self hosted LaraBug with a certificate from your own authority. |

Without features the crate needs Rust 1.88, and compiles no web framework.

## The suite

[larabug-suite-rust](https://github.com/LaraBug/larabug-suite-rust) is a Laravel Rust application that fires every kind of failure at a LaraBug install and checks what arrived. It is the Rust counterpart of `larabug-suite`, and builds against this repository.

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
