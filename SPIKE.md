# The spike: LaraBug for Rust

The question was whether an error and a panic in a Laravel Rust application can reach LaraBug, and what doing it properly will take. The short answer is yes, today, through the endpoint the PHP SDK uses, without changing the server. The server stores everything, but it shows Rust as an unknown kind of error and renders the stack like PHP. Making that good is mostly server work.

Written on 2 December 2026 against `laravel-rust` 0.1.4, one day into its beta.

This is the spike's report, kept as it was written. The SDK has moved on since: see `CHANGELOG.md` for what the beta does, and the `larabug-suite-rust` repository for the application that tests it, which grew out of the sample described below.

## What works

A Laravel Rust application registers one provider and sets `LB_DSN`:

```rust
Application::configure()
    .with_providers(|providers| {
        providers.add(larabug::laravel::LaraBugServiceProvider);
    })
```

From then on these all arrive in LaraBug, each with what it came from:

1. A handler that returns an error with a `5xx` status, with the error's type, message, causes, the file and line where it was created, and the request's method, path, route and request id.
2. A handler that panics, with the panic's message, its file and line, and the stack of the panicking handler.
3. A queued job that fails for good, with the job's name, id, queue, connection and attempt.
4. A scheduled task that fails, with the task's name, even when `schedule:run` exits right after it.
5. Anything passed to `laravel::report`, and context values added with `laravel::context::add`, masked. A `user` value in the context becomes the report's user.

Expected outcomes such as a `404` are not reported, because the framework does not pass them to reporters.

A plain Rust program, without the `laravel` feature and without any web framework compiled in, uses `larabug::init` and `larabug::report`, and gets its panics reported through the panic hook. `examples/plain.rs` shows it.

The rules the SDK had to keep, and how it keeps them:

1. **It never slows the application down.** Reporting only puts the report in a bounded queue in memory (100 reports by default) and returns. One background thread of the SDK's own resolves the stack trace, reads source, masks, builds the JSON and posts it with a five second timeout. With LaraBug stopped, the sample's failing requests still answered in 1 to 2 ms. A full queue drops the report. The tests cover a server that never answers, a server that is not there, and a full queue, and check that queueing takes no time.
2. **It never breaks the application.** After setup nothing returns an error or panics. The SDK's thread catches its own panics, so a bug in the payload builder loses one report rather than the thread. The panic hook does nothing that can panic or wait on a lock. The crate forbids `unsafe` code. Its own failures go to the log at `debug` level under the `larabug` target.
3. **Secrets are masked before they leave the process.** Keys matching the PHP SDK's blacklist (`*password*`, `*token*`, `*auth*`, `*name*`, `*email*` and the rest), plus the headers its request monitoring redacts (`cookie`, `set-cookie`, `x-api-key`), have their values replaced with `***` at any depth. Messages and causes get the password in a URL masked (`postgres://app:***@db/app`) and bearer tokens masked, since those are what Rust error messages quote. The DSN never prints its keys.
4. **Few dependencies.** The core needs `serde_json` and `ureq` (a blocking HTTP client, with rustls and ring, which is the TLS stack Laravel Rust already compiles). The framework integration is behind the `laravel` feature and adds `laravel-rust`, `tracing` and `tracing-subscriber`, which the framework brings anyway.

It also keeps two habits of the PHP SDK. The same error (type, message, file and line) is sent at most once a minute. A `402` pauses sending for as long as its `Retry-After` says, between one second and an hour.

## How it was proven

The local LaraBug in `~/Development/larabug-app` was already running (MySQL, Redis and ClickHouse, served by Valet). I registered an account through its panel, verified it with the link from the mail log, created an application called "Laravel Rust sample" and took its DSN. The sample posted to the same application served by `php artisan serve` on port 8765, because the SDK does not trust Valet's local certificate. Nothing in that repository changed, and nothing went to www.larabug.com.

The sample (then under `sample/`, now the `larabug-suite-rust` repository) had a route that returns an error, a route that panics, a route that queues a job that fails, and a scheduled task that fails every minute. One request to each route, one `queue:work --stop-when-empty` and one `schedule:run` produced exactly four issues:

![The four issues in the panel](docs/spike/issues.png)

The panic, with its source and the request it happened in:

![The panic's issue](docs/spike/panic.png)

The failed job, with what the job was:

![The failed job's context](docs/spike/job.png)

The panic is one issue, not two. The framework catches a handler's panic and reports it as an error too, so the SDK skips the framework's copy of a panic its own hook reported a moment earlier at the same file and line.

## The payload

The SDK posts the shape the PHP SDK posts, to the same `/api/log`, with the login key as a bearer token and the project key as `project`. The server accepts it as it is. The keys keep their PHP names, so `exception` holds the message and `error` holds the stack as text, written in PHP's `#0 file(line): function` form because that is the only text form the panel parses besides JavaScript's. Frames go in `frames`, with Rust's full function name in `function` and `class` and `type` left empty. Where the report came from goes in `custom_data` under `request`, `job`, `scheduled_task` or `command`, with the causes under `causes` and the application's context under `context`. `file_type` is `rust`.

I did not bend Rust data to look like PHP. That means the server mangles some of it, as the screenshots show:

1. Every Rust issue is of the "Unknown" kind, with a question mark for an icon.
2. A job or task has no method or URL, so the panel calls it a "Command" of type "CLI".
3. Frames from the standard library (`/rustc/…`) and from crates (`tokio-1.48.0/src/…`) count as application code, because the panel only recognises `vendor/` and `node_modules/`. Nothing folds, and a handler's stack is a hundred frames of framework.
4. Rust source is highlighted as PHP. The class heading splits on `\`, so `app::http::InvoiceError` shows whole.
5. `column` is sent but not used. `line` is stored as text.
6. A class longer than 255 characters, or a `user` over 64 KB, makes the server drop the report while still answering `200`, so the SDK cuts the class to 255 characters.

Rather than fake `vendor/` into paths, I propose a shape of its own for Rust, posted with `"type": "error"` and `"platform": "rust"` so the existing PHP path is untouched:

```json
{
  "type": "error",
  "platform": "rust",
  "project": "project-key",
  "occurred_at": 1796213355.25,
  "release": "1.4.2",
  "environment": "production",
  "host": "web-1",
  "error": {
    "kind": "panic",
    "type": "app::http::InvoiceError",
    "message": "invoice 42 can't be read",
    "causes": ["No such file or directory (os error 2)"],
    "location": { "file": "src/http.rs", "line": 24, "column": 61 },
    "frames": [
      { "function": "app::http::show_invoice", "file": "src/http.rs", "line": 24, "column": 61, "in_app": true, "code": [] }
    ]
  },
  "origin": { "kind": "request", "id": "4bf92f…", "method": "GET", "path": "/api/invoices/42", "route": "/api/invoices/{invoice}" },
  "context": { "tenant": "acme" },
  "user": { "id": 7 },
  "runtime": { "sdk": "larabug-rust/0.1.0", "rust": "1.100.1", "framework": "laravel-rust/0.1.4" }
}
```

What changes against today's shape. `kind` tells a panic from a returned error. `causes` is a real list rather than custom data. `in_app` comes from the SDK, which knows the difference between the application's files and the standard library's and the crates', so the server stops guessing from paths. `origin` says what the error came from in one place, whatever it was, so the panel can show a job as a job. Most of the SDK's code already produces this, so switching is a change in `payload.rs`.

## What the server lacks for Rust

Each item, with what it would take. The estimates are for someone who knows the LaraBug codebase, and include tests.

### Rust stack frames and symbol names

The frames arrive fine. What is missing is rendering them as Rust:

1. Treat `in_app` (or, until then, `/rustc/`, `/.cargo/registry/`, and a crate directory such as `tokio-1.48.0/`) as not application code in `useStackTrace.js`, so the framework's frames fold the way `vendor/` does. Half a day.
2. Split a Rust symbol into its path and name for display (`app::http::show_invoice` shows `show_invoice` with the path muted), and drop generic parameters and `{closure#0}` noise from the short form. Half a day.
3. Add Prism's Rust grammar and choose it when `file_type` is `rust`. Two hours.
4. Split the class heading on `::` as well as `\`. One hour.

### Release builds without debug info

Measured with `examples/plain.rs`. Cargo's default release profile has no debug info.

1. A panic keeps its file and line, because the compiler embeds a panic's location in the binary. Its stack is lost: one or two frames, and with no debug info the nearest symbol can be the wrong one.
2. An error reported with `larabug::report` keeps the function names on its stack but has no file and no line at all, so it reaches the server with line `0`.
3. An error reported through Laravel keeps the file and line where it was created, because the framework records the caller's location for every error, debug info or not. It never has a stack unless `RUST_BACKTRACE` or `RUST_LIB_BACKTRACE` is set (see the rough edges below).

With `debug = "line-tables-only"` in the release profile, both cases came out exactly like a debug build: file, line and the full stack. The example's binary grew by 13 % (3.0 MB to 3.4 MB). For 0.1, recommend that setting in the README and say what is lost without it.

The proper fix, uploading debug files per release and resolving addresses on the server, is what Sentry does with its symbolicator. It needs the SDK to send raw addresses with the binary's build id, a CLI to upload the debug files, storage per release, and a symbolication service that is not PHP. That is weeks, not days, and not worth it before anyone asks.

### Grouping errors into issues

The server groups by type, line and the message with numbers, UUIDs, emails and the like replaced. For Rust that mostly works, with three caveats:

1. **Type names change with the compiler.** `std::io::Error` reports as `core::io::error::Error` on Rust 1.100, and Rust promises nothing about these names. A toolchain upgrade can open a new issue for every old one. Every `laravel::Error::msg` error has the same type, `laravel::error::Message`, which is fine because the message tells them apart.
2. **A message with an interpolated word** (a user name, an enum variant, a path without digits) opens a new issue per value. That is the same for PHP.
3. **Numbers are normalised without a word boundary**, so `u8` and `u16` both become `u{n}`.

A better fingerprint for Rust is the type's last segment (`InvoiceError`, not its full path), the function and file of the top application frame, and the normalised message. One to two days, mostly tests, behind the `rust` platform so PHP issues keep their groups.

### How the panel renders them

Beyond the frames: show `origin` (a job as a job, with its queue and attempt, a task as a task) instead of an empty method and URL; show `causes` as a chain under the message; label a panic as a panic. Two days.

### A project type and icon

There is no project type; the panel infers the kind from the latest error's `file_type`. Adding `rust` touches `ExceptionKindClassifier`, `ExceptionTypeIcon.vue` (a test checks every kind has a glyph), `exceptionKinds.js`, the public share page and a `rust-mark` component, the admin panel's `IssueKind` (which today labels anything unknown "PHP exception"), and the list of kinds `SymbolicateRelease` skips. Optionally an install snippet, and a `larabug-rust` entry in `config/larabug.php` so the panel knows the SDK's latest version. One day.

## Rough edges of the framework's beta that touched the SDK

1. **The panic type is not public.** `laravel::errors::panic::Panic` is internal, so the SDK recognises a caught panic by its type name and reads its location out of its message (`panic at src/x.rs:4:9: …`). Either can change in any release.
2. **The framework's stack of a panic is internal too.** It captures one in its own panic hook, but only exposes it to its debug page. The SDK installs its own hook to get it. That works because the framework installs its hook at the start of `Application::try_create`, before any provider runs, so the SDK's hook goes in front. The framework's hook silences the hooks behind it for the panics it catches, so if that order ever changed, the SDK would quietly stop seeing handler panics. The reporter falls back to reporting the panic from the error, without a stack, in that case.
3. **Errors have no stack unless an environment variable says so.** `laravel::Error::backtrace()` is only there with `RUST_BACKTRACE` or `RUST_LIB_BACKTRACE` set, and setting them makes every error capture one, 404s included. Without them a reported error has the file and line where it was created, which is often enough, and nothing else.
4. **A reporter gets the error and nothing else.** No request, no user. The request's method, path, route and id, and the job's and task's names, are only reachable as fields of the framework's `tracing` spans, so the SDK adds a `tracing` layer that keeps them per thread. Those span names and fields are documented for log readers, not promised as an API.
5. **There is no supported way to find the signed in user** from a reporter. The SDK reads a `user` value from the context, which the application has to add in a middleware.
6. **The test harness does not install the logging layers**, so a package's layer is missing in `#[laravel::test]` tests until the test calls `init_logging` itself, which only works once per process. The harness also runs a job attempt without its failure path, so the failed job and the failed task are only proven by the sample, not by a test.
7. **The framework logs context values unmasked.** Its error line printed `api_token="abc123"` from the test. Not the SDK's to fix, but worth telling the framework.
8. **`Env::get` quotes an invalid value in the startup error.** The provider reads `LB_DSN` as text and parses it itself, so a bad DSN never ends up in a log with its keys.
9. **The crates are pinned to each other** (`=0.1.4`) and the framework is days old. Expect breaking changes in minor releases; the SDK should pin `laravel-rust` to a tested range and CI should build against the latest.

## Should the server accept OpenTelemetry instead

For telemetry, yes. For errors, no.

Laravel Rust already exports OpenTelemetry traces over OTLP/HTTP for every request, command, job, scheduled task, query, cache call, outgoing request and mail, in the background, with sampling and with literals removed from SQL. That is everything the PHP SDK's request, command, scheduled task and query monitoring collects by hand, in a standard format, and every other language exports the same thing. Writing it again in a Rust SDK would be weeks of work for a worse copy. An OTLP endpoint would also serve Node, Python and Go applications without an SDK of their own.

Errors are different. A failed span carries the error's type and message, and the framework deliberately shows only a short summary for its own errors ("database error 22P02") because the message can quote user data. There is no stack, no source, no causes, no context values. The SDK's report is still needed for errors. The two link up through the trace id, which the server already joins on for PHP.

What accepting OTLP would take: an endpoint for `/v1/traces` that authenticates with the ingest key (the framework sends headers from `OTEL_EXPORTER_OTLP_HEADERS`), decoding OTLP protobuf (the exporter's default) or JSON, and mapping spans onto the request, query, job, command and scheduled task tables in ClickHouse. The volume argues against decoding in PHP per request. An OpenTelemetry Collector in front, with its ClickHouse exporter writing spans to a table LaraBug reads, is less code. A first version that fills the existing request and query pages from spans: two to four weeks.

## An estimate for a releasable 0.1, errors only

About three weeks of one developer, of which half is server work.

On the SDK, about six days:

1. Configuration an application will ask for in week one: ignoring error types, a hook to change or drop a report before it is sent, and an option to trust the platform's certificates for a self hosted LaraBug. One and a half days.
2. Switching to the new payload shape once the server has it, and keeping the PHP shape behind a setting for older servers. One day.
3. A middleware that adds the signed in user to the context, so applications do not write their own. Half a day.
4. Fuzzing the backtrace parser, the masker and the payload builder, `cargo deny` in CI, and CI on macOS and Windows as well as Linux. One and a half days.
5. README, crate docs, release build guidance, and publishing. One day.
6. Following `laravel-rust` releases during its beta, which never ends early. Half a day a month.

On the server, about seven days: the Rust kind and icon (one), frame rendering (one and a half), the new payload type with origin and causes in the panel (three), the Rust fingerprint (one and a half).

Plus an outside review of the SDK, below, of one to two days.

## Shipping a Rust SDK its owner cannot review

The risk is not that the code is clever. It is that a mistake in it shows up in someone else's production, and nobody here can read it well enough to see it coming. What can go wrong, and what makes it less likely:

1. **A panic in the panic hook aborts the process.** The hook only reads the panic, takes a stack trace, and puts a value in a queue; it does not unwrap, index or wait on a lock. A test chains it in front of another hook. Fuzzing would not reach this; a reviewer reading `panic.rs` and `client.rs::report_panic` would, in half an hour.
2. **A slow LaraBug stalls the application.** It cannot by construction, since only the SDK's thread ever talks to the network. The tests prove it for a server that never answers and one that is not there. Keep those tests.
3. **Memory grows without bound.** The queue is bounded, the stack is capped at 100 frames, source is read for at most 20 frames from files under 2 MB, and the duplicate filter's memory is pruned. A property test that feeds random stack text and random JSON to the builder would make this hard to break by accident.
4. **A secret leaks.** The masker follows the PHP SDK's list and has tests for headers, nested keys, URLs and bearer tokens. Messages are only partly masked; anything in an error message that is not a URL password or a bearer token goes out as it is, as it does from PHP.
5. **The dependencies.** `ureq`, `rustls`, `ring` and `serde_json` are widely used. `cargo deny` in CI catches advisories and licences.
6. **Unsafe code.** None, and `#![forbid(unsafe_code)]` keeps it that way.

What reduces the rest: the tests that exist (32 unit tests, four integration tests through the framework's own harness, run on every push for both feature sets and for the minimum Rust version), fuzzing the three parsers, and one outside review by a Rust developer who knows async Rust, before 0.1 and again before 1.0. A review costs one to two days. Keeping the public API at four functions, a config struct and a provider keeps that review short.

## Housekeeping

1. `rust-version` is 1.88, the oldest Rust the core builds and tests on (it uses let chains). CI checks it. The `laravel` feature needs Rust 1.99, which `laravel-rust` declares itself, so Cargo says so when the feature is on.
2. CI runs on the Forgejo runner on every push: formatting, clippy with warnings as errors without features and with every feature, the tests both ways, and a build and test of the default features on Rust 1.88. The first run, with nothing cached, took 1 minute 42 seconds. With the build cache warm, both jobs finish in about 30 seconds, side by side.
3. Installed: the Rust 1.88 toolchain through rustup, with the minimal profile, in `~/.rustup`, to check the minimum version. Nothing else; the crates came through Cargo.
4. Left behind on this machine: the account `rust-spike@larabug.test` and its application in the local LaraBug database, and the sample's SQLite database under `sample/storage`, which Git ignores.
