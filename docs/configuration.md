# Configuration

Published at https://www.larabug.com/docs/rust/configuration.

There is no config file. Everything is read from the environment when the application starts, and the defaults are what most applications want. Each setting is also a field of `LaraBugConfig`, to change in code.

## Error reporting

| Variable | `LaraBugConfig` field | Default | What it does |
| --- | --- | --- | --- |
| `LB_DSN` | `dsn` | none | Where to report. Nothing is reported, and nothing is sent, without it. |
| `LB_ENVIRONMENTS` | `environments` | `production` | The environments (`APP_ENV`) the client runs in, comma separated. Outside them it starts nothing: no reports, no telemetry, no dependencies. |
| `LB_RELEASE` | `release` | none | Your application's version, such as a tag or a commit hash, shown with each report and each telemetry record. |
| `LB_CAPTURE_PANICS` | `capture_panics` | `true` | Whether the client installs its panic hook. See [panics](installation.md#panics). |
| `LB_CVE_ENABLED` | `cve_scan` | release builds outside `local` | Whether your dependencies are sent: `true` from any build, `false` never. See [Dependencies](dependencies.md). |
| none | `cargo_lock` | none | The `Cargo.lock` built into the binary with `larabug::cargo_lock!()`. |

`LB_ENVIRONMENTS` is matched exactly against `APP_ENV`, which is `production` when it is not set. `Production` is not `production`.

## Telemetry

Every stream is on by default and has a switch of its own. The names are the Laravel client's where it has one. [Telemetry](telemetry.md) says what each stream carries.

| Variable | `telemetry` field | Default | What it does |
| --- | --- | --- | --- |
| `LB_TELEMETRY` | `enabled` | `true` | Whether telemetry is sent at all. `false` sends errors only. |
| `LB_TRACK_REQUESTS` | `requests` | `true` | Requests, with their queries, cache calls, outgoing requests and mail. |
| `LB_REQUEST_SAMPLE_RATE` | `request_sample_rate` | `0.1` | The share of requests sent, from 0 to 1. |
| `LB_REQUEST_EXCEPTION_SAMPLE_RATE` | `request_exception_sample_rate` | `1.0` | The share of the other requests that are sent anyway when they end in a `5xx`. |
| `LB_REQUEST_MAX_QUERIES` | `request_max_queries` | `100` | How many queries a request keeps. The count goes on past it. |
| `LB_REQUEST_MAX_CACHE_EVENTS` | `request_max_cache_events` | `100` | How many cache calls a request keeps. |
| `LB_REQUEST_MAX_OUTGOING` | `request_max_outgoing` | `50` | How many outgoing requests a request keeps. |
| `LB_REQUEST_MAX_MAIL` | `request_max_mail` | `50` | How many mails a request keeps. |
| `LB_REQUEST_BATCH_SIZE` | `request_batch_size` | `100` | Requests per batch, from 1 to 500. |
| `LB_TRACK_JOBS` | `jobs` | `true` | Queue job attempts. |
| `LB_SAMPLE_RATE` | `job_sample_rate` | `1.0` | The share of completed first attempts sent. Every other attempt is sent. |
| `LB_BATCH_SIZE` | `job_batch_size` | `50` | Job attempts per batch, from 1 to 1,000. |
| `LB_TRACK_COMMANDS` | `commands` | `true` | Console commands. |
| `LB_COMMAND_BATCH_SIZE` | `command_batch_size` | `20` | Commands per batch, from 1 to 500. |
| `LB_TRACK_SCHEDULED_TASKS` | `scheduled_tasks` | `true` | Scheduled task runs and skips. |
| `LB_SCHEDULED_TASK_BATCH_SIZE` | `scheduled_task_batch_size` | `20` | Task runs per batch, from 1 to 500. |
| `LB_LOGS_ENABLED` | `logs` | `true` | Log lines. |
| `LB_LOGS_LEVEL` | `logs_level` | `info` | The lowest level sent. |
| `LB_LOGS_BATCH_SIZE` | `log_batch_size` | `50` | Log lines per batch, from 1 to 1,000. |
| `LB_FLUSH_INTERVAL` | `flush_interval` | `10` | The longest a record waits for its batch to fill, in whole seconds, from 1 to 3,600. |

`LB_LOGS_LEVEL` takes `trace`, `debug`, `info`, `warning` and `error`, the levels of Rust's `tracing`. The Laravel client's other names are read as the nearest of those: `notice` as `info`, and `critical`, `alert` and `emergency` as `error`.

One default differs from the Laravel client on purpose: requests go in batches of 100 rather than 20, because a Rust server runs for days and every post costs LaraBug the same.

## How values are read

The provider reads the variables through Laravel Rust, so they can be in `.env` or in the process environment. Quotes around a value are taken off, and an empty value counts as not set. A switch takes `true`, `1`, `on` or `yes`, and `false`, `0`, `off` or `no`, in any case.

A telemetry value the client cannot read keeps its default, so a typo there never stops your application from starting. A rate outside 0 to 1 is brought back to the nearest end. `LB_CAPTURE_PANICS` and `LB_CVE_ENABLED` are read by the framework itself, and the framework refuses to start with a value it cannot read, saying which variable it is.

## Changing settings in code

The provider puts what it read into `LaraBugConfig`, and `with_config` can change it before anything starts:

```rust
Application::configure()
    .with_providers(|providers| {
        providers.add(larabug::laravel::LaraBugServiceProvider);
    })
    .with_config(|config, _| {
        let larabug = config.section_mut::<larabug::laravel::LaraBugConfig>();

        larabug.release = Some(env!("CARGO_PKG_VERSION").to_string());
        larabug.telemetry.request_sample_rate = 0.25;
    })
```

A value set here is used as it is, without the reading above, though a batch size is still kept within its range.

## Cargo features

| Feature | What it adds |
| --- | --- |
| `laravel` | The service provider for Laravel Rust 0.4, the `larabug:test` and `larabug:scan` commands, and telemetry. Needs Rust 1.99, as the framework does. |
| `telemetry` | Telemetry for Laravel Rust, through the framework's OpenTelemetry support. `laravel` turns it on, and it turns on `laravel`, so either name gives both. |
| `platform-certs` | Checks LaraBug's certificate against the operating system's store instead of the list built into the crate. For a self hosted LaraBug with a certificate from your own authority. |

Without features the crate needs Rust 1.88 and compiles no web framework. That is the [plain Rust](plain-rust.md) setup, which is configured on `larabug::Config` instead.
