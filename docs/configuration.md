# Configuration

Published at https://www.larabug.com/docs/rust/configuration.

## Settings

A Laravel Rust application reads these from `.env`:

| Variable | What it sets | Default |
| --- | --- | --- |
| `LB_DSN` | Where to report. Nothing is reported without it. | none |
| `LB_ENVIRONMENTS` | The environments (`APP_ENV`) to report in, comma separated. | `production` |
| `LB_RELEASE` | Your application's version, shown with each report. | none |
| `LB_CAPTURE_PANICS` | Whether the SDK installs its panic hook. | `true` |
| `LB_CVE_ENABLED` | Whether your dependencies are sent. `false` never, `true` from any build. See [Dependencies](dependencies.md). | release builds outside `local` |

Like the PHP SDK, it only reports in the environments you list. To see reports from your own machine, add `local` to `LB_ENVIRONMENTS`.

To keep an error type out of LaraBug, use the framework's own `errors.dont_report::<E>()`.

Telemetry has settings of its own, each with its default, on [Telemetry](telemetry.md#settings). A plain Rust program reads `LB_DSN`, `APP_ENV` and `LB_RELEASE`, and sets the rest on its `Config`. See [A plain Rust program](plain-rust.md).

## Cargo features

| Feature | What it adds |
| --- | --- |
| `laravel` | The service provider for Laravel Rust, with telemetry. Needs Rust 1.99, like the framework. |
| `platform-certs` | Checks certificates against the operating system's store instead of the built in list. For a self hosted LaraBug with a certificate from your own authority. |
| `telemetry` | Telemetry for Laravel Rust, through the framework's OpenTelemetry support. `laravel` turns it on, and it turns on `laravel`. See [Telemetry](telemetry.md). |

Without features the crate needs Rust 1.88, and compiles no web framework.
