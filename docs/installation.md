# Installing the Rust client

Published at https://www.larabug.com/docs/rust/installation.

`larabug` is the LaraBug crate for Rust, written first for [Laravel Rust](https://laravel.com/rust). It reports errors and panics as issues, sends telemetry, and sends your `Cargo.lock` to be checked for known vulnerabilities. Version 0.3 works with Laravel Rust 0.4, and needs Rust 1.99 with its `laravel` feature, as the framework does. A Rust program without Laravel Rust needs Rust 1.88 and has [a page of its own](plain-rust.md).

## Add the crate

```toml
[dependencies]
larabug = { version = "0.3", features = ["laravel"] }
```

Or let Cargo write the line:

```bash
cargo add larabug --features laravel
```

The `laravel` feature brings the service provider and telemetry with it. [Configuration](configuration.md#cargo-features) lists the features.

### Laravel Rust versions

Cargo treats each 0.x version of `laravel-rust` as a different crate, so each minor version of `larabug` works with one minor version of Laravel Rust, the newest when it was released. With any other pairing the application compiles two copies of the framework, and the provider does not fit the application's.

| Laravel Rust | larabug |
| --- | --- |
| 0.4 | 0.3 |
| 0.2 and 0.3 | none, upgrade the framework to 0.4 |
| 0.1 | 0.2 |

## Register the provider

```rust
Application::configure()
    .with_providers(|providers| {
        providers.add(larabug::laravel::LaraBugServiceProvider);
    })
```

## Add your DSN

```ini
LB_DSN=https://ingest-key:project-key@www.larabug.com/api/log
```

It is the same DSN a Laravel application uses, on the application's page in the panel. See [applications and keys](https://www.larabug.com/docs/general/projects-and-keys).

## Check it works

```bash
laravel larabug:test
```

The command sends a test report and says whether LaraBug accepted it. When it was not, the second line says why: the keys were refused, the application does not accept error reports, the plan's limit is reached, or LaraBug could not be reached. The report arrives in the application's issues as `larabug::TestReport`.

Errors are only reported from the environments in `LB_ENVIRONMENTS`, which is `production` until you change it, and the command holds itself to the same list. To try it from your own machine, add `local`:

```ini
LB_ENVIRONMENTS=production,local
```

## What reports by default

Once the provider is registered, and only in the environments you listed, every failure the framework reports arrives as an issue:

* An error a handler returns with a `5xx` status. A `4xx` is an answer, not a failure, and is not sent.
* A panic, in a handler, a job or a task.
* A queued job that failed for good.
* A scheduled task or a command that failed.
* Anything you pass to `laravel::report`.

Each says what it came from: the request with its URL, method, route and headers, the job with its queue and attempt, the task, or the command. [What opens an issue](https://www.larabug.com/docs/issues/overview) has what the panel does with them, and [alerts](https://www.larabug.com/docs/guides/alerts-and-notifications) who it tells.

Telemetry is on as well: requests with their queries, queue jobs, commands, scheduled tasks and logs. [Telemetry](telemetry.md) has what is sent and how to turn it off. Your dependencies are only sent once the lockfile is built into the binary, which [Dependencies](dependencies.md) shows.

To keep an error type out of LaraBug, ignore it with the framework's own `dont_report`. Ignored errors still render their responses as usual.

```rust
Application::configure()
    .with_errors(|errors, _| {
        errors.dont_report::<laravel::http::client::Error>();
    })
```

## How errors become issues

An error's class in LaraBug is its Rust type, such as `std::io::error::Error`, and a panic's is `panic`. Errors and panics are grouped as PHP exceptions are, by their type, where in your own crate they happen and their wording: [how exceptions are grouped](https://www.larabug.com/docs/issues/exceptions#how-exceptions-are-grouped). The same error is sent at most once a minute from one process. The same means the same type, message, file and line.

An error's causes, its `source()` chain, are sent with it, twenty at most and outermost first. The issue page shows the source around each frame when the source is on the machine that reported it, which in production it usually is not.

## The user

Laravel Rust does not tell a package who is signed in. Add the user to the context in a middleware of your `web` group, and the client sends it with each error report:

```rust
#[middleware]
pub async fn identify_user(auth: Auth<User>, request: Request, next: Next) -> laravel::Result<Response> {
    if let Some(user) = auth.user().await? {
        laravel::context::add("user", serde_json::json!({ "id": user.id }));
    }

    Ok(next.run(request).await)
}
```

The value under `user` is sent as you give it, so send what you would want stored: an id is enough to find somebody. A `user_id` in the context is used when there is no `user`. Other values you add with `laravel::context::add` arrive under the report's custom context, with anything that looks like a secret masked ([Privacy](privacy.md)). Values added with `laravel::context::add_hidden` are never sent.

A panic the client's own hook reports carries no user and no context, because the context cannot be read safely in the middle of a panic.

## Panics

Laravel Rust catches a panic in a handler, a job or a task and reports it as an error, but by then the stack of where it happened is gone. So the client installs a panic hook that reports the panic with its stack, and skips the copy the framework reports a moment later. The hook passes the panic on to whatever hook was there before, so it is still printed as before.

With `LB_CAPTURE_PANICS=false` the hook is not installed, and the framework's copy arrives with its file and line only, and with the user and the context.

## Release builds

A release build has no debug info by default. Its stack frames then have no file or line, and the issue page has no stack to show. Add this to your application's `Cargo.toml` to keep them:

```toml
[profile.release]
debug = "limited"
```

It made a small binary 13 % larger. Reports then have files, lines and full function names, as in a debug build.

The file and line of an error the framework reports survive either way, because Rust records where an error was made. Its stack is a different matter: Rust only captures one when `RUST_BACKTRACE` or `RUST_LIB_BACKTRACE` is set in the application's environment, in any build. A panic the hook reports always has its stack.

## What it does to your application

1. **Reporting never waits.** A report goes into a queue of 100 in memory, and a thread of the client's own sends it with a five second timeout. When the queue is full, the report is dropped. When LaraBug is down, your application does not notice.
2. **It never fails your application.** After setup nothing in it returns an error or panics. Its own problems are logged at `debug` level under the `larabug` target. A bad `LB_DSN` is a warning, and nothing is reported until it is fixed.
3. **It listens when LaraBug says stop.** Over the plan's limit (402), or with too many requests (429), it sends nothing for as long as LaraBug asks: five minutes and one minute when it does not say, an hour at most. Reports in that time are dropped, and a report that could not be delivered is not sent again.
4. **It waits a little on the way out.** When the application shuts down, it waits up to five seconds for the reports and the telemetry still queued, so a short command gets them out.
5. **A panic that ends the program waits too.** A panic on the main thread, or any panic in a program built with `panic = "abort"`, gets up to two seconds for its report to go out.
