# Changelog

## 0.1.0-beta.1

The first beta. Errors only.

1. `larabug::init`, `larabug::report` and a panic hook for any Rust program. Reports are queued and sent by a background thread, with a timeout, and dropped when the queue is full.
2. A service provider for Laravel Rust behind the `laravel` feature. It reports failed requests, panics, failed jobs, failed scheduled tasks, failed commands and `laravel::report`, each with what it came from.
3. A request's URL, address and headers, with secrets masked in headers, query parameters, route parameters, context values and messages.
4. The `larabug:test` command, which sends a test report and says what LaraBug answered.
5. The `platform-certs` feature, for a self hosted LaraBug with a certificate from a private authority.

Known limits:

1. LaraBug accepts Rust reports only for accounts that have Rust enabled while the SDK is in beta. Another account's reports are refused with a 403.
2. An error that Laravel Rust reports has the file and line where it was created, and a stack only when `RUST_BACKTRACE` is set. A panic always has its stack.
3. A report that could not be delivered is not sent again.
4. A release build needs `debug = "limited"` for files, lines and stacks.
