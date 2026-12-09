# Privacy

Published at https://www.larabug.com/docs/rust/privacy.

## What is masked

Before a report leaves your application:

1. The values of headers, context values, query parameters and route parameters whose name looks like a secret become `***`. The names are the PHP SDK's list (`*password*`, `*token*`, `*auth*`, `*secret*`, `*name*`, `*email*` and the rest), plus `cookie`, `set-cookie` and API keys.
2. In an error's message and its causes: the password in a URL, a bearer token, and the value of a secret written as `key=value`.

A report also quotes a few lines of source around each frame when the source is on the machine. In production it usually is not. Anything written in that source is sent as it is.

## Telemetry

The same as in an error report. Header values, route parameters, log fields and query string values whose names look like secrets become `***`. Passwords in URLs, bearer tokens and `key=value` secrets in log messages are masked too. Query bindings never leave the application: the framework replaces every literal with `?` before the SDK sees the statement. An outgoing request's URL keeps the names of its query parameters but not their values, and its path is templated like a cache key (`/users/{int}`), as the PHP SDK does it. [Telemetry](telemetry.md) has the rest.

## Dependencies

Only the name, version and source of each package in your `Cargo.lock` are sent. Credentials in a git or registry URL are removed before anything is sent. Nothing else about your application goes with it. See [Dependencies](dependencies.md).
