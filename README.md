# LaraBug for Rust

The LaraBug SDK for Rust applications, with first class support for [Laravel Rust](https://laravel.com/rust). It reports errors and panics to [LaraBug](https://www.larabug.com) as issues.

This is a beta. It reports errors, and sends your dependencies so LaraBug can check them for known vulnerabilities. With Laravel Rust it also sends telemetry: requests with their queries, cache calls, outgoing requests and mail, queue jobs, commands, scheduled tasks and logs. Telemetry is on by default, as in the PHP SDK, and `LB_TELEMETRY=false` turns it off. `CHANGELOG.md` lists what each version does.

While it is in beta, LaraBug accepts reports from this SDK only for accounts that have Rust enabled. For any other account `larabug:test` says so, and nothing is stored.

## Laravel Rust

Add the crate with its `laravel` feature, which includes telemetry:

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

## Telemetry

With Laravel Rust the SDK can send what your application does, the way the PHP SDK does for a Laravel application: each request with its queries, cache calls, outgoing requests and mail, each queue job attempt, each command, each scheduled task run, and your log lines. LaraBug shows them on the same pages as PHP's.

It is on by default, with the PHP SDK's defaults: every stream on, 10 % of requests, and logs from `info`. The `laravel` feature includes it, so there is nothing to add. It runs where error reporting runs, so only in the environments in `LB_ENVIRONMENTS`. To send errors only, set in `.env`:

```ini
LB_TELEMETRY=false
```

On LaraBug, error reports and telemetry have separate allowances. An account over its telemetry allowance has telemetry paused, and its errors keep arriving.

### Where it comes from

Laravel Rust already describes its work as OpenTelemetry spans: a span for each request, query, cache call, outgoing request, mail, job attempt, command and scheduled task. The `telemetry` feature turns on the framework's OpenTelemetry support, and the SDK gives the framework a tracer provider with a span processor of its own. The processor folds each request's spans into one record, as the PHP SDK sends it, and hands it to a thread of the SDK's own, which posts the records in batches to the same address as your errors. Nothing new is needed on LaraBug's side.

What spans do not say comes from the framework's events: how a job attempt ended (completed, released, retried, failed for good) and each scheduled task's cron expression, result and skipped runs. Logs come from your application's `tracing` events.

If you export traces to a tool of your own with `OTEL_EXPORTER_OTLP_ENDPOINT`, they keep going there. The SDK's provider replaces the one the framework would have built, so it sends to your endpoint too, with your headers and service name. Your `OTEL_TRACES_SAMPLER` ratio is applied to what goes to your endpoint, by trace id. A parent based sampler is applied as its ratio.

### Settings

Telemetry and each stream are on by default, and each stream can be turned off on its own. The names are the PHP SDK's where it has one.

| Variable | What it sets | Default |
| --- | --- | --- |
| `LB_TELEMETRY` | Whether telemetry is sent at all. `false` turns it off. | `true` |
| `LB_TRACK_REQUESTS` | Requests, with their queries, cache calls, outgoing requests and mail. | `true` |
| `LB_REQUEST_SAMPLE_RATE` | The share of requests sent, from 0 to 1. | `0.1` |
| `LB_REQUEST_EXCEPTION_SAMPLE_RATE` | The share of the other requests that are sent anyway when they end in a `5xx`. | `1.0` |
| `LB_REQUEST_MAX_QUERIES` | How many queries a request keeps. The count goes on past it. | `100` |
| `LB_REQUEST_MAX_CACHE_EVENTS` | How many cache calls a request keeps. | `100` |
| `LB_REQUEST_MAX_OUTGOING` | How many outgoing requests a request keeps. | `50` |
| `LB_REQUEST_MAX_MAIL` | How many mails a request keeps. | `50` |
| `LB_REQUEST_BATCH_SIZE` | Requests per batch. | `100` |
| `LB_TRACK_JOBS` | Queue job attempts. | `true` |
| `LB_SAMPLE_RATE` | The share of completed first attempts sent. Retries, releases and failures are always sent. | `1.0` |
| `LB_BATCH_SIZE` | Job attempts per batch. | `50` |
| `LB_TRACK_COMMANDS` | Console commands. | `true` |
| `LB_COMMAND_BATCH_SIZE` | Commands per batch. | `20` |
| `LB_TRACK_SCHEDULED_TASKS` | Scheduled task runs and skips. | `true` |
| `LB_SCHEDULED_TASK_BATCH_SIZE` | Task runs per batch. | `20` |
| `LB_LOGS_ENABLED` | Log lines. | `true` |
| `LB_LOGS_LEVEL` | The lowest level sent: `debug`, `info`, `notice`, `warning`, `error`, `critical`. | `info` |
| `LB_LOGS_BATCH_SIZE` | Log lines per batch. | `50` |
| `LB_FLUSH_INTERVAL` | The longest a record waits, in seconds, for its batch to fill. | `10` |

A value the SDK cannot read keeps its default, so a typo never stops your application from starting. The same settings are fields of `LaraBugConfig::telemetry`, to change in `with_config`.

One default differs from the PHP SDK on purpose: requests go out in batches of 100 rather than 20, because a Rust server runs for days and LaraBug's cost is per post. Laravel Rust logs a line for every request at `info`. The request's own record already says what it says, so that line is never sent.

### Sampling

A request is sampled before its children are kept: an unsampled request costs only its counts. One that ends in a `5xx` is sent anyway at `LB_REQUEST_EXCEPTION_SAMPLE_RATE`, with its counts but without the lists of queries and calls it did not keep, its headers or its address. Each record says the rate it was sampled at, so LaraBug's counts stay right. Commands, scheduled tasks and logs are not sampled.

### Linking requests, jobs and errors

Every request, job attempt, command and scheduled task run has a trace id, written as the PHP SDK writes it (32 hex characters, grouped 8, 4, 4, 4 and 12). An error reported inside one carries its trace id, so LaraBug links the error to the request or job it happened in. A job carries the trace id of the request that queued it as its parent, and so does a job queued by another job.

The ids follow W3C trace context. A request that starts a trace has the OpenTelemetry trace id, the one your own tracing tool shows. A request that arrives with a `traceparent` header from another service has that trace as its parent. The SDK carries its id in `tracestate` as a `larabug` entry, which the framework passes on to the jobs you queue, the processes your scheduler starts and the requests you make, so you will see that entry in their `tracestate`.

### When LaraBug says no

The SDK listens to LaraBug's answers the way the PHP SDK does.

1. Over your plan's allowance (402): nothing is sent or kept for as long as LaraBug says, five minutes when it does not say, an hour at most.
2. Too many requests (429): the batch waits and goes again once the time LaraBug asks for is over, a minute at most. Records keep being collected.
3. A stream turned off for the application (403): that stream is dropped for an hour. The others carry on.
4. No answer, or a server error: the batch waits and goes again, after 5 seconds, then twice as long after each failure in a row, up to five minutes. An answer that took two seconds or more makes the next post wait 30 seconds.
5. Any other refusal: the batch is dropped.

While posts wait, each stream keeps ten batches at most and drops its oldest records beyond that. Error reports have a thread and a queue of their own, so a refusal of telemetry never holds them up.

### What Laravel Rust does not tell the SDK

The framework's spans and events do not carry everything the PHP SDK sends. What is missing or approximate:

1. Requests: no route name, action or domain, no phase timings (bootstrap, middleware, render), no memory, no request body. The count of queued jobs, errors and log lines per request is 0. Request and response sizes come from `Content-Length`, so a streamed response has none.
2. Queries: the connection is the database system (`sqlite`, `postgresql`, `mysql`), since the span does not name the connection. Two connections to one system share a name. No query plans.
3. Cache calls: no lifetime on a write.
4. Mail: the mailable, the recipient count, whether it failed and how long it took. No subject, no cc or bcc counts, no recipient domains: the framework keeps them off its spans on purpose.
5. Outgoing requests: when there was no answer, the reason is the framework's (`timeout`, `dns`, `tls`, `connection_refused`), not an exception message.
6. Jobs: no maximum tries, timeout, payload, tags, memory, or the time it was queued, so `created_at` is when the attempt ended. An attempt that failed and will run again is sent as `released`, which is how LaraBug shows a job waiting for its next attempt; the next attempt says how it ended. A job's failure goes to LaraBug as an error report, linked by trace id, rather than inside the job's record. Jobs on the `sync` connection have no events, so their status comes from the span: failed or completed.
7. Commands: no arguments and no memory. Long running commands (`serve`, `queue:work`, `schedule:work`) have no span, and `schedule:run` is left out, as in the PHP SDK.
8. Scheduled tasks: whether a task runs without overlapping is not known, so it is sent as no.
9. Logs: lines from other libraries are not sent, and the framework's own lines only with the fields the framework itself exports. Both are the framework's rules, because such lines can quote data, such as SQLx quoting a statement with its values.
10. Queue depth is not sent: nothing in the framework gives it.

### What is masked

The same as in an error report. Header values, route parameters, log fields and query string values whose names look like secrets become `***`. Passwords in URLs, bearer tokens and `key=value` secrets in log messages are masked too. Query bindings never leave the application: the framework replaces every literal with `?` before the SDK sees the statement. An outgoing request's URL keeps the names of its query parameters but not their values, and its path is templated like a cache key (`/users/{int}`), as the PHP SDK does it.

### What it costs

Measured on an Apple M1 Max with the suite's application in a release build: 20,000 requests at a concurrency of 8 to a route that runs eleven queries (an N+1 of ten), three cache calls and one outgoing request to the same application, which is 17 spans per request. The figure is the application's CPU time, user and system, which includes the SDK's own threads, compared with the same run with telemetry off. Means of three rounds.

| | Application CPU per 1,000 spans | Memory after the run |
| --- | --- | --- |
| Telemetry off | the baseline | 33.6 MB |
| The framework's own OTLP exporter, for comparison | 11.8 ms | 38.8 MB |
| Telemetry on, `LB_REQUEST_SAMPLE_RATE=0.1` (the default) | 13.9 ms | 40.3 MB |
| Telemetry on, every request sent | 19.7 ms | 40.5 MB |

Most of it is the framework building its OpenTelemetry spans, which any OpenTelemetry export pays: with requests switched off, so that spans are built and counted but nothing is sent, it is 13.0 ms. Sending every request adds the work of turning each one into its record and posting it, on the SDK's thread. A log line costs about 18 µs. At rest, telemetry adds about 2 MB.

It also costs build time. On the same machine, a clean debug build of a small Laravel Rust application took 33.4 seconds with telemetry compiled in and 29.5 seconds without, and a release build 67.0 against 60.4 seconds. It adds 14 crates to the 298 the application compiles otherwise, and 1.7 MB (6 %) to the release binary. With `LB_TELEMETRY=false` and no `OTEL_EXPORTER_OTLP_ENDPOINT` of your own, the framework installs no OpenTelemetry layer, so no spans are built for export.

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

1. Reporting never waits. A report goes into a queue of 100 in memory, and a thread of the SDK's own sends it with a five second timeout. When the queue is full, the report is dropped. When LaraBug is down, your application does not notice. Telemetry works the same way, with a queue of 10,000 records and a thread of its own.
2. After setup, nothing in the SDK returns an error or panics. Its own failures are logged at `debug` level under the `larabug` target.
3. The same error is sent at most once a minute. When LaraBug answers that your plan's limit is reached, or that there are too many requests, the SDK stops sending for as long as it is asked to.
4. With a lockfile built in, it writes one small file to the temporary directory, to remember when LaraBug last had your dependencies.
5. When a Laravel Rust application shuts down, it waits up to five seconds for the reports and the telemetry still in the queues, posted at the same time, so a short command such as `schedule:run` gets them out even when LaraBug is slow to answer.
6. There is one exception to "never waits". A panic on the main thread, or any panic in a program built with `panic = "abort"`, ends the program. The panic hook then waits up to two seconds for its report to go out.

## What is masked

Before a report leaves your application:

1. The values of headers, context values, query parameters and route parameters whose name looks like a secret become `***`. The names are the PHP SDK's list (`*password*`, `*token*`, `*auth*`, `*secret*`, `*name*`, `*email*` and the rest), plus `cookie`, `set-cookie` and API keys.
2. In an error's message and its causes: the password in a URL, a bearer token, and the value of a secret written as `key=value`.

A report also quotes a few lines of source around each frame when the source is on the machine. In production it usually is not. Anything written in that source is sent as it is.

## Cargo features

| Feature | What it adds |
| --- | --- |
| `laravel` | The service provider for Laravel Rust, with telemetry. Needs Rust 1.99, like the framework. |
| `platform-certs` | Checks certificates against the operating system's store instead of the built in list. For a self hosted LaraBug with a certificate from your own authority. |
| `telemetry` | Telemetry for Laravel Rust, through the framework's OpenTelemetry support. `laravel` turns it on, and it turns on `laravel`. See [Telemetry](#telemetry). |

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
