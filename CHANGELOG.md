# Changelog

## 0.3.0

For Laravel Rust 0.4. The `laravel` and `telemetry` features now build on `laravel-rust` 0.4 instead of 0.1. Cargo treats each 0.x version as incompatible with the others, so larabug 0.3 works with Laravel Rust 0.4 only, and 0.2 with 0.1 only. A plain Rust program is not affected.

1. Reports, telemetry and settings are the same as in 0.2.2. Nothing the SDK reads from the framework changed between 0.1.4 and 0.4.0: the spans of requests, jobs, commands, scheduled tasks, queries, cache calls, outgoing requests and mail, the job and scheduler events, error reporting, the context, and the OpenTelemetry settings. The spans gained `sentry.name` and `sentry.op` attributes, which the SDK does not read.
2. The OpenTelemetry crates stay at the versions Laravel Rust 0.4 compiles with its `opentelemetry` feature (`opentelemetry`, `opentelemetry_sdk` and `opentelemetry-otlp` 0.33, `tracing-opentelemetry` 0.34), as do `regex` and `md-5`, so nothing is built twice.
3. One thing differs, and it comes from the framework: Laravel Rust 0.4 compiles rustls with aws-lc-rs where 0.1 used ring, and installs aws-lc-rs as the process's TLS provider when the application starts. The SDK's HTTP client uses the process's provider, so in a Laravel Rust application the reports now go to LaraBug over aws-lc-rs, which offers the post quantum key exchange (X25519MLKEM768) first and falls back to X25519. A plain Rust program still uses ring.
4. The SDK still compiles ring, which the plain build and the lockfile's hash need, so a Laravel Rust application now compiles both ring and aws-lc-rs. ring alone takes about 3 seconds to compile, and compiles alongside the framework's crates.
5. With Laravel Rust 0.4, telemetry adds 20 crates to the 290 a small application compiles, where it added 14 to 298 with 0.1. The build time could not be measured apart from the noise between runs this time, so the documentation keeps the figures measured with 0.1 and says so.
6. Rust versions are unchanged: 1.99 with the `laravel` feature, which `laravel-rust` 0.4 still declares, and 1.88 without features.

Upgrading: move the application to Laravel Rust 0.4 first, with its upgrade guide (`docs/upgrade.md` in the `laravel-rust` crate), then set `larabug = { version = "0.3", features = ["laravel"] }`. The SDK's setup does not change: the same provider, settings and commands. An application on Laravel Rust 0.2 or 0.3 has no larabug version that fits, and has to go to 0.4.

## 0.2.2

No change in behaviour. The `LB_LOGS_LEVEL` row in the telemetry settings on docs.rs now names the levels the SDK reads (`trace`, `debug`, `info`, `warning`, `error`) and says that `notice` is read as `info`, and `critical`, `alert` and `emergency` as `error`. It listed `notice` as a level of its own. The 0.2.0 entry below no longer lists `retried` among how a job attempt ends: it is `completed`, `released` or `failed`.

## 0.2.1

No change in behaviour. The crate's page on crates.io and docs.rs gets the new README: the LaraBug logo, badges, a quick start, and links to the documentation, which now lives at https://www.larabug.com/docs/rust/installation. The `laravel` module's API documentation links to the telemetry page for what Laravel Rust does not tell the SDK, and the manifest names the documentation, keywords and categories.

## 0.2.0

No longer a beta, and telemetry for Laravel Rust, on by default as in the PHP SDK. This is everything that changed since 0.1.0-beta.1.

1. Telemetry: what a Laravel Rust application does, in the batches the PHP SDK sends, to the same address as errors. Requests with their queries, cache calls, outgoing requests and mail; queue job attempts with how they ended (completed, released or failed); commands; scheduled task runs, failures and skips with their cron expression; and log lines. Each stream has its own switch, under the PHP SDK's names.
2. Telemetry is on by default. The `laravel` feature includes `telemetry`, and `LB_TELEMETRY` defaults to `true`, so a Laravel Rust application sends it with no extra step. `LB_TELEMETRY=false` turns it off. `--features laravel,telemetry` still works.
3. The defaults are the PHP SDK's: every stream on, log lines from `LB_LOGS_LEVEL` `info`, requests sampled at `LB_REQUEST_SAMPLE_RATE` (0.1), a `5xx` kept at `LB_REQUEST_EXCEPTION_SAMPLE_RATE` (1.0), and completed jobs at `LB_SAMPLE_RATE` (1.0). An unsampled request keeps only its counts. The framework's line for each request is never sent. A test pins the defaults.
4. The records come from the framework's own OpenTelemetry spans, through a span processor on a tracer provider the SDK gives the framework, and from its job and scheduler events. An application that exports traces to its own endpoint keeps doing so.
5. Records are batched by size and by time (`LB_FLUSH_INTERVAL`, 10 seconds), from a bounded queue that drops when full, on a thread of their own. LaraBug's answers are honoured as the PHP SDK honours them: 402 holds everything, 429 and server errors wait and send again with a growing back off, 403 stops the refused stream for an hour.
6. Error reports carry the trace id of the request, job, command or task they happened in, written as the PHP SDK writes it, so LaraBug links them. A job carries the trace id of the request that queued it as its parent. The ids travel in W3C `tracestate` as a `larabug` entry.
7. Secrets are masked in every stream as in error reports: headers, route parameters, log fields and messages. Query bindings never leave the application, and outgoing URLs keep their query's names without their values.
8. When a Laravel Rust application shuts down, it waits up to five seconds in all for the error reports and the telemetry, posted at the same time. It waited two seconds for the error reports before.
9. `larabug::flush` also posts the telemetry that is waiting.
10. `larabug:test` and `larabug:scan` no longer explain a 403 as Rust not being enabled for the account. A 403 still means the application refuses errors, or has CVE scanning off, and is handled as before.
11. Compiling telemetry in costs a small Laravel Rust application about 4 seconds on a clean debug build and 7 on a release build, for 14 more crates. The [telemetry documentation](https://www.larabug.com/docs/rust/telemetry) has the numbers.

Known limits:

1. What Laravel Rust's spans and events do not carry is sent empty: a request's route name, phases, memory and body; a query's connection name (the database system stands in); mail subjects and recipients; a job's payload, tags and limits; a command's arguments. The [telemetry documentation](https://www.larabug.com/docs/rust/telemetry) lists them all.
2. An attempt of a job that failed and will run again is sent as `released`, since LaraBug has no status for it.
3. Queue depth is not sent.

Upgrading: set the version to `0.2`, as `larabug = { version = "0.2", features = ["laravel"] }`. An application that only wants its errors reported sets `LB_TELEMETRY=false`. On LaraBug, telemetry has its own allowance, and an account over it gets telemetry paused while its errors keep arriving.

## 0.1.0-beta.1

The first beta. Errors, and the dependencies for CVE scanning.

1. `larabug::init`, `larabug::report` and a panic hook for any Rust program. Reports are queued and sent by a background thread, with a timeout, and dropped when the queue is full.
2. A service provider for Laravel Rust behind the `laravel` feature. It reports failed requests, panics, failed jobs, failed scheduled tasks, failed commands and `laravel::report`, each with what it came from.
3. A request's URL, address and headers, with secrets masked in headers, query parameters, route parameters, context values and messages.
4. The `larabug:test` command, which sends a test report and says what LaraBug answered.
5. The `platform-certs` feature, for a self hosted LaraBug with a certificate from a private authority.
6. Your dependencies, for LaraBug to check for known vulnerabilities. `larabug::cargo_lock!()` builds the application's `Cargo.lock` into its binary, a workspace's too, and the SDK sends the name, version and source of each package from its own thread: once at start and once a day, only from a release build outside the `local` environment. Your own crates go without a source, so LaraBug does not look them up, and credentials in git and registry URLs are removed. It honours LaraBug's answers: an unchanged lockfile, a plan without CVE scanning and a refusal each hold it off for a day. `LB_CVE_ENABLED` (or `Config::cve_scan`) turns it off, or on for every build.
7. The `larabug:scan` command, which sends the dependencies right away and says what LaraBug made of them.

Known limits:

1. LaraBug accepts Rust reports only for accounts that have Rust enabled while the SDK is in beta. Another account's reports are refused with a 403.
2. An error that Laravel Rust reports has the file and line where it was created, and a stack only when `RUST_BACKTRACE` is set. A panic always has its stack.
3. A report that could not be delivered is not sent again.
4. A release build needs `debug = "limited"` for files, lines and stacks.
5. Sending the dependencies needs a LaraBug that takes `cargo_lock` in a `cve_scan`. An older one answers 422, which the SDK takes as its answer for the day.
6. The Rust version the application was built with (`rust_version`) is not sent.
