# Privacy

Published at https://www.larabug.com/docs/rust/privacy.

The client masks what looks like a secret before anything leaves your application, and some things never leave it at all. The list is fixed: unlike the Laravel client's `blacklist`, there is no setting to add to it, so keep anything else out of messages and context. [Filtering sensitive data](https://www.larabug.com/docs/guides/filtering-sensitive-data) covers the same ground for every client.

## Names that are masked

A value whose name matches one of these becomes `***`. The match ignores case, and a `*` stands for anything:

`*authorization*`, `*password*`, `*token*`, `*auth*`, `*verification*`, `*credit_card*`, `cardtoken`, `*cvv*`, `*iban*`, `*name*`, `*email*`, `cookie`, `set-cookie`, `x-api-key`, `*api_key*`, `*api-key*`, `*apikey*`, `*secret*` and `*card*`.

They are the Laravel client's names, plus the cookies and the API keys. `*name*` and `*email*` mean a field such as `username` is masked too.

## In error reports

1. The values of headers, context values, query parameters and route parameters whose name is on the list. A query parameter called `signature` is masked as well.
2. In the error's message, its causes and every text value in the context and the headers: the password in a URL (`https://user:***@host`), a bearer token (`Bearer ***`), and the value of a secret written as `key=value`.

The user is the exception. What you put under `user` in the context is sent as you give it, because it is how the issue says who hit it, and it is where the panel looks for them. Send an id rather than an email address. The copy of it inside the report's custom context is masked like any other value.

A report also quotes the source around each frame when the source is on the machine: 12 lines either side of the line that failed, five around each of the first 20 frames. In production it usually is not. Anything written in that source is sent as it is.

## In telemetry

1. Header values, route parameters and log fields are masked by the same names, and every text value by the same three patterns, log messages included.
2. A request's query string goes as the names of its parameters, never their values.
3. An outgoing request's address keeps the names of its query parameters but not their values, loses any credentials, and has its path templated like a cache key: `/users/{int}`.
4. A cache key goes as a template, with the ids, hashes, UUIDs, ULIDs, session ids, email addresses and dates in it replaced.
5. A framework log line that carries a mail's addresses, subject or body is not sent at all.

## What never leaves your application

* **Query bindings.** The framework replaces every literal with `?` before the client sees the statement.
* **Request bodies**, which the client never reads.
* **Mail subjects, recipients and bodies.** The framework keeps them off its spans.
* **Context added with `laravel::context::add_hidden`.**
* **Your source code**, beyond the lines quoted around a frame when the source is on the machine.
* **From your lockfile**, everything but each package's name, version and source: see [Dependencies](dependencies.md#what-leaves-your-application).

## What is not masked

A few things are sent as they are, so keep secrets out of them:

* The value under `user` in the context.
* Scheduled task names, which include a command's arguments.
* Job type names, mailable names and log targets.

And the patterns have edges. `Bearer` is matched as written, so `bearer abc` is not masked. Only `key=value` is, not `key: value`. A URL with a user and no password (`https://token@host`) keeps it. A route parameter is masked only when the path has as many segments as the route.
