# Installation

Published at https://www.larabug.com/docs/rust/installation.

The LaraBug SDK for Rust applications, with first class support for [Laravel Rust](https://laravel.com/rust). It reports errors and panics to [LaraBug](https://www.larabug.com) as issues, and sends your dependencies so LaraBug can check them for known vulnerabilities. With Laravel Rust it also sends [telemetry](telemetry.md): requests with their queries, cache calls, outgoing requests and mail, queue jobs, commands, scheduled tasks and logs. Telemetry is on by default, as in the PHP SDK, and `LB_TELEMETRY=false` turns it off. `CHANGELOG.md` lists what each version does.

This page is for Laravel Rust. For any other Rust program, see [A plain Rust program](plain-rust.md).

## Laravel Rust

Add the crate with its `laravel` feature, which includes telemetry, to your `Cargo.toml`:

```toml
[dependencies]
larabug = { version = "0.2", features = ["laravel"] }
```

Or run `cargo add larabug --features laravel`.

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

Like the PHP SDK, it only reports in the environments you list in `LB_ENVIRONMENTS`, which defaults to `production`. To see reports from your own machine, add `local` to `LB_ENVIRONMENTS`. Every setting is on [Configuration](configuration.md).

## The user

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

## Panics

Laravel Rust catches a panic in a handler, a job or a task and reports it as an error, but by then the stack of where it happened is gone. So the SDK installs a panic hook that reports the panic with its stack, and skips the copy the framework reports a moment later. With `LB_CAPTURE_PANICS=false` the hook is not installed, and a panic arrives with its file and line only.

## Release builds

A release build has no debug info by default. A report then has no file or line for anything but a panic, and a panic has no stack. Add this to your application's `Cargo.toml` to keep them:

```toml
[profile.release]
debug = "limited"
```

It made a small binary 13 % larger. Reports then have files, lines and full function names, like a debug build.

## What it does to your application

1. Reporting never waits. A report goes into a queue of 100 in memory, and a thread of the SDK's own sends it with a five second timeout. When the queue is full, the report is dropped. When LaraBug is down, your application does not notice. Telemetry works the same way, with a queue of 10,000 records and a thread of its own.
2. After setup, nothing in the SDK returns an error or panics. Its own failures are logged at `debug` level under the `larabug` target.
3. The same error is sent at most once a minute. When LaraBug answers that your plan's limit is reached, or that there are too many requests, the SDK stops sending for as long as it is asked to.
4. With a lockfile built in, it writes one small file to the temporary directory, to remember when LaraBug last had your dependencies.
5. When a Laravel Rust application shuts down, it waits up to five seconds for the reports and the telemetry still in the queues, posted at the same time, so a short command such as `schedule:run` gets them out even when LaraBug is slow to answer.
6. There is one exception to "never waits". A panic on the main thread, or any panic in a program built with `panic = "abort"`, ends the program. The panic hook then waits up to two seconds for its report to go out.
