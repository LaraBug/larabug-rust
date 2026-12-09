# Plain Rust

Published at https://www.larabug.com/docs/rust/plain-rust.

The crate works in any Rust program, without Laravel Rust: a command line tool, a worker, a server on another framework. It reports errors you hand it and panics, and sends your dependencies. There is no telemetry, and no user or context.

## Add the crate

```toml
[dependencies]
larabug = "0.2"
```

Without features it needs Rust 1.88 and compiles no web framework.

## Start it once

```rust
fn main() {
    let _larabug = larabug::Config::from_env().map(larabug::init);

    if let Err(error) = std::fs::read_to_string("settings.toml") {
        larabug::report(&error);
    }
}
```

`Config::from_env` reads `LB_DSN`, and gives `None` when it is not set or is not a DSN, so a program without one simply does not report. Keep the guard that `init` returns for as long as the program runs: dropping it waits up to two seconds for reports still in the queue. Calling `init` a second time changes nothing.

[examples/plain.rs](https://github.com/LaraBug/larabug-rust/blob/main/examples/plain.rs) in the crate's repository is a complete program.

## Configuration

`from_env` reads the process environment only. Nothing loads `.env` for you here.

| `Config` field | Default | What it does |
| --- | --- | --- |
| `dsn` | `LB_DSN` | Where reports go, and the keys they are sent with. |
| `environment` | `APP_ENV`, else `production` | Shown with each report. |
| `release` | `LB_RELEASE` | Your program's version, shown with each report. |
| `host` | the machine's host name | Shown with each report. |
| `capture_panics` | `true` | Whether panics are reported. |
| `queue_size` | `100` | How many reports may wait to be sent. One more is dropped. |
| `timeout` | five seconds | How long sending one report may take. |
| `cargo_lock` | none | The lockfile built into the binary. See [Dependencies](dependencies.md). |
| `cve_scan` | `LB_CVE_ENABLED`, else `CveScan::Auto` | Whether that lockfile is sent. |

Change a field before passing it on:

```rust
let _larabug = larabug::Config::from_env().map(|mut config| {
    config.release = Some(env!("CARGO_PKG_VERSION").to_string());
    larabug::init(config)
});
```

There is no environment list. A program with `LB_DSN` set reports from wherever it runs, and `environment` is only a label, so leave `LB_DSN` out where you do not want reports.

## Reporting

`larabug::report(&error)` sends any `std::error::Error` with its `source()` chain, and with the stack of where it was called. The error's type is its class in LaraBug, so pass the error itself rather than a `&dyn Error`, which arrives as `dyn core::error::Error`. Before `init` it does nothing.

A panic is reported by the hook `init` installs, with its stack, and passed on to the hook that was there before. The same error is sent at most once a minute.

`larabug::flush(timeout)` waits for the queue to empty, and says whether it did. It is for a program about to end some way other than returning from `main`.

## What it does not do

* **No telemetry.** It needs Laravel Rust's spans.
* **No user or context.** There is nothing in a plain program to carry them.
* **No commands.** `larabug:test` and `larabug:scan` are Laravel Rust's. The lockfile is sent at start and once a day.
* **No logging.** The client's own problems go nowhere without the `laravel` feature.

Everything else is as on [Installation](installation.md#what-it-does-to-your-application): the queue, the timeout, the pause when LaraBug says stop, and the [release build](installation.md#release-builds) settings for files and lines. [Privacy](privacy.md) has what is masked.
