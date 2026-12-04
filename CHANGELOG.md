# Changelog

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
