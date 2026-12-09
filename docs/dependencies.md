# Dependency scanning

Published at https://www.larabug.com/docs/rust/dependencies.

LaraBug checks the crates in your `Cargo.lock` for known vulnerabilities, as it checks `composer.lock` and the npm lockfiles. A deployed Rust application is one binary, and the `Cargo.lock` it was built from is usually not on the server. So you build the lockfile into the binary, and the client sends what is in it.

## Build the lockfile in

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

In a [plain Rust program](plain-rust.md):

```rust
let _larabug = larabug::Config::from_env().map(|mut config| {
    config.cargo_lock = Some(larabug::cargo_lock!());
    larabug::init(config)
});
```

`cargo_lock!()` reads the `Cargo.lock` next to your crate's `Cargo.toml`. In a workspace the lockfile is at the workspace's root instead, so give its path from the directory of the crate's `Cargo.toml`, as a relative path in a string literal:

```rust
larabug::cargo_lock!("../../Cargo.lock")
```

A missing lockfile fails the build. A changed one rebuilds the crate, so the binary always carries the lockfile it was built with. It grows by the lockfile's size, usually 50 to 200 KB.

## When it is sent

1. From the client's own thread, never from a request.
2. Once when the application starts, and once a day while it runs. A small file in the temporary directory remembers when LaraBug last answered for this lockfile, so a command that cron starts every minute sends it once a day too. When LaraBug does not answer at all, nothing is remembered, and the next start sends it again.
3. Only from a release build, and not in the `local` environment. A release build here is one without debug assertions, which is what `cargo build --release` makes.
4. With Laravel Rust, only where errors are reported: with a DSN, and in an environment in `LB_ENVIRONMENTS`.

`LB_CVE_ENABLED` changes the third rule:

| `LB_CVE_ENABLED` | Sent |
| --- | --- |
| not set | From a release build, outside `local`. |
| `true` | From any build, in any environment. |
| `false` | Never. |

In a plain Rust program the same choice is `Config::cve_scan`: `CveScan::Auto`, `CveScan::Always` or `CveScan::Off`. It starts from `LB_CVE_ENABLED` there too.

## What LaraBug answers

When LaraBug answers that the lockfile has not changed, that your plan has no CVE scanning, or refuses it because CVE scanning is off for the application, the client does not ask again for a day. When it answers that a limit is reached (402) or that there are too many requests (429), the client pauses as it does for error reports, and the lockfile waits a day too.

Scanning comes with every paid plan, and is on for a new application. [Dependencies](https://www.larabug.com/docs/issues/dependencies) has how findings work for every ecosystem.

## Sending it now

To send the lockfile right away and see what LaraBug says, for example from a deploy script:

```bash
laravel larabug:scan
```

It sends the lockfile built into the application, from any build. With `--lock path/to/Cargo.lock` it sends that file instead, and with neither it sends the `Cargo.lock` in the current directory. It waits up to 30 seconds for LaraBug's answer and prints it:

* **Checking.** LaraBug took the lockfile, and vulnerabilities appear in your application's issues.
* **Unchanged.** LaraBug had the same lockfile less than a day ago and skipped this one.
* **Skipped.** LaraBug says why, such as a plan without CVE scanning.
* **Refused.** The status, and what it means: a 403 is CVE scanning switched off for the application, a 402 the plan's limit, a 422 a LaraBug that does not know `Cargo.lock` yet.

It exits with 0 when LaraBug took the lockfile or already had it, and 1 when it was not sent or was refused. It runs only where the client runs, so in an environment in `LB_ENVIRONMENTS`, and not at all with `LB_CVE_ENABLED=false`. `larabug:test` says why when the client is not running.

A plain Rust program has no such command. It sends at start and once a day.

## What leaves your application

The name, version and source of every package in the lockfile, the environment it was sent from, and a SHA-256 hash of the whole lockfile, which is how LaraBug tells it has not changed. Nothing else: no checksums, no dependency tree, no code.

Each package goes with its source as `Cargo.lock` writes it. Your own crates, and any other crate read from a path, have none. Credentials in a git or registry address are removed before anything is sent, and so are the values of query parameters that look like secrets.

## In the panel

LaraBug matches crates from crates.io against RustSec's advisory database and GitHub's, through OSV, the way `cargo audit` does. A crate of the same name from a git repository, a path or another registry is somebody else's code, so it is listed with where it came from and never matched.

The findings are one issue per application, titled with the ecosystem, such as "Found 2 Cargo Security Vulnerabilities", beside the Composer and npm ones. On a plan with security insights, a crate covered by a RustSec notice that it is no longer maintained is also a [supply chain risk](https://www.larabug.com/docs/issues/overview#supply-chain-risks).
