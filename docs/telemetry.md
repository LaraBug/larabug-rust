# Telemetry

Published at https://www.larabug.com/docs/rust/telemetry.

With Laravel Rust the SDK can send what your application does, the way the PHP SDK does for a Laravel application: each request with its queries, cache calls, outgoing requests and mail, each queue job attempt, each command, each scheduled task run, and your log lines. LaraBug shows them on the same pages as PHP's.

It is on by default, with the PHP SDK's defaults: every stream on, 10 % of requests, and logs from `info`. The `laravel` feature includes it, so there is nothing to add. It runs where error reporting runs, so only in the environments in `LB_ENVIRONMENTS`. To send errors only, set in `.env`:

```ini
LB_TELEMETRY=false
```

On LaraBug, error reports and telemetry have separate allowances. An account over its telemetry allowance has telemetry paused, and its errors keep arriving.

## Where it comes from

Laravel Rust already describes its work as OpenTelemetry spans: a span for each request, query, cache call, outgoing request, mail, job attempt, command and scheduled task. The `telemetry` feature turns on the framework's OpenTelemetry support, and the SDK gives the framework a tracer provider with a span processor of its own. The processor folds each request's spans into one record, as the PHP SDK sends it, and hands it to a thread of the SDK's own, which posts the records in batches to the same address as your errors. Nothing new is needed on LaraBug's side.

What spans do not say comes from the framework's events: how a job attempt ended (completed, released, retried, failed for good) and each scheduled task's cron expression, result and skipped runs. Logs come from your application's `tracing` events.

If you export traces to a tool of your own with `OTEL_EXPORTER_OTLP_ENDPOINT`, they keep going there. The SDK's provider replaces the one the framework would have built, so it sends to your endpoint too, with your headers and service name. Your `OTEL_TRACES_SAMPLER` ratio is applied to what goes to your endpoint, by trace id. A parent based sampler is applied as its ratio.

## Settings

Telemetry and each stream are on by default, and each stream can be turned off on its own. The names are the PHP SDK's where it has one.

| Variable | What it sets | Default |
| --- | --- | --- |
| `LB_TELEMETRY` | Whether telemetry is sent at all. `false` turns it off. | `true` |
| `LB_TRACK_REQUESTS` | Requests, with their queries, cache calls, outgoing requests and mail. | `true` |
| `LB_REQUEST_SAMPLE_RATE` | The share of requests sent, from 0 to 1. | `0.1` |
| `LB_REQUEST_EXCEPTION_SAMPLE_RATE` | The share of the other requests that are sent anyway when they end in a `5xx`. | `1.0` |
| `LB_REQUEST_MAX_QUERIES` | How many queries a request keeps. The count goes on past it. | `100` |
| `LB_REQUEST_MAX_CACHE_EVENTS` | How many cache calls a request keeps. | `100` |
| `LB_REQUEST_MAX_OUTGOING` | How many outgoing requests a request keeps. | `50` |
| `LB_REQUEST_MAX_MAIL` | How many mails a request keeps. | `50` |
| `LB_REQUEST_BATCH_SIZE` | Requests per batch. | `100` |
| `LB_TRACK_JOBS` | Queue job attempts. | `true` |
| `LB_SAMPLE_RATE` | The share of completed first attempts sent. Retries, releases and failures are always sent. | `1.0` |
| `LB_BATCH_SIZE` | Job attempts per batch. | `50` |
| `LB_TRACK_COMMANDS` | Console commands. | `true` |
| `LB_COMMAND_BATCH_SIZE` | Commands per batch. | `20` |
| `LB_TRACK_SCHEDULED_TASKS` | Scheduled task runs and skips. | `true` |
| `LB_SCHEDULED_TASK_BATCH_SIZE` | Task runs per batch. | `20` |
| `LB_LOGS_ENABLED` | Log lines. | `true` |
| `LB_LOGS_LEVEL` | The lowest level sent: `debug`, `info`, `notice`, `warning`, `error`, `critical`. | `info` |
| `LB_LOGS_BATCH_SIZE` | Log lines per batch. | `50` |
| `LB_FLUSH_INTERVAL` | The longest a record waits, in seconds, for its batch to fill. | `10` |

A value the SDK cannot read keeps its default, so a typo never stops your application from starting. The same settings are fields of `LaraBugConfig::telemetry`, to change in `with_config`.

One default differs from the PHP SDK on purpose: requests go out in batches of 100 rather than 20, because a Rust server runs for days and LaraBug's cost is per post. Laravel Rust logs a line for every request at `info`. The request's own record already says what it says, so that line is never sent.

## Sampling

A request is sampled before its children are kept: an unsampled request costs only its counts. One that ends in a `5xx` is sent anyway at `LB_REQUEST_EXCEPTION_SAMPLE_RATE`, with its counts but without the lists of queries and calls it did not keep, its headers or its address. Each record says the rate it was sampled at, so LaraBug's counts stay right. Commands, scheduled tasks and logs are not sampled.

## Linking requests, jobs and errors

Every request, job attempt, command and scheduled task run has a trace id, written as the PHP SDK writes it (32 hex characters, grouped 8, 4, 4, 4 and 12). An error reported inside one carries its trace id, so LaraBug links the error to the request or job it happened in. A job carries the trace id of the request that queued it as its parent, and so does a job queued by another job.

The ids follow W3C trace context. A request that starts a trace has the OpenTelemetry trace id, the one your own tracing tool shows. A request that arrives with a `traceparent` header from another service has that trace as its parent. The SDK carries its id in `tracestate` as a `larabug` entry, which the framework passes on to the jobs you queue, the processes your scheduler starts and the requests you make, so you will see that entry in their `tracestate`.

## When LaraBug says no

The SDK listens to LaraBug's answers the way the PHP SDK does.

1. Over your plan's allowance (402): nothing is sent or kept for as long as LaraBug says, five minutes when it does not say, an hour at most.
2. Too many requests (429): the batch waits and goes again once the time LaraBug asks for is over, a minute at most. Records keep being collected.
3. A stream turned off for the application (403): that stream is dropped for an hour. The others carry on.
4. No answer, or a server error: the batch waits and goes again, after 5 seconds, then twice as long after each failure in a row, up to five minutes. An answer that took two seconds or more makes the next post wait 30 seconds.
5. Any other refusal: the batch is dropped.

While posts wait, each stream keeps ten batches at most and drops its oldest records beyond that. Error reports have a thread and a queue of their own, so a refusal of telemetry never holds them up.

## What Laravel Rust does not tell the SDK

The framework's spans and events do not carry everything the PHP SDK sends. What is missing or approximate:

1. Requests: no route name, action or domain, no phase timings (bootstrap, middleware, render), no memory, no request body. The count of queued jobs, errors and log lines per request is 0. Request and response sizes come from `Content-Length`, so a streamed response has none.
2. Queries: the connection is the database system (`sqlite`, `postgresql`, `mysql`), since the span does not name the connection. Two connections to one system share a name. No query plans.
3. Cache calls: no lifetime on a write.
4. Mail: the mailable, the recipient count, whether it failed and how long it took. No subject, no cc or bcc counts, no recipient domains: the framework keeps them off its spans on purpose.
5. Outgoing requests: when there was no answer, the reason is the framework's (`timeout`, `dns`, `tls`, `connection_refused`), not an exception message.
6. Jobs: no maximum tries, timeout, payload, tags, memory, or the time it was queued, so `created_at` is when the attempt ended. An attempt that failed and will run again is sent as `released`, which is how LaraBug shows a job waiting for its next attempt; the next attempt says how it ended. A job's failure goes to LaraBug as an error report, linked by trace id, rather than inside the job's record. Jobs on the `sync` connection have no events, so their status comes from the span: failed or completed.
7. Commands: no arguments and no memory. Long running commands (`serve`, `queue:work`, `schedule:work`) have no span, and `schedule:run` is left out, as in the PHP SDK.
8. Scheduled tasks: whether a task runs without overlapping is not known, so it is sent as no.
9. Logs: lines from other libraries are not sent, and the framework's own lines only with the fields the framework itself exports. Both are the framework's rules, because such lines can quote data, such as SQLx quoting a statement with its values.
10. Queue depth is not sent: nothing in the framework gives it.

## What is masked

The same as in an error report. Header values, route parameters, log fields and query string values whose names look like secrets become `***`. Passwords in URLs, bearer tokens and `key=value` secrets in log messages are masked too. Query bindings never leave the application: the framework replaces every literal with `?` before the SDK sees the statement. An outgoing request's URL keeps the names of its query parameters but not their values, and its path is templated like a cache key (`/users/{int}`), as the PHP SDK does it. [Privacy](privacy.md) covers error reports.

## What it costs

Measured on an Apple M1 Max with LaraBug's own test application for Laravel Rust (not public) in a release build: 20,000 requests at a concurrency of 8 to a route that runs eleven queries (an N+1 of ten), three cache calls and one outgoing request to the same application, which is 17 spans per request. The figure is the application's CPU time, user and system, which includes the SDK's own threads, compared with the same run with telemetry off. Means of three rounds.

| | Application CPU per 1,000 spans | Memory after the run |
| --- | --- | --- |
| Telemetry off | the baseline | 33.6 MB |
| The framework's own OTLP exporter, for comparison | 11.8 ms | 38.8 MB |
| Telemetry on, `LB_REQUEST_SAMPLE_RATE=0.1` (the default) | 13.9 ms | 40.3 MB |
| Telemetry on, every request sent | 19.7 ms | 40.5 MB |

Most of it is the framework building its OpenTelemetry spans, which any OpenTelemetry export pays: with requests switched off, so that spans are built and counted but nothing is sent, it is 13.0 ms. Sending every request adds the work of turning each one into its record and posting it, on the SDK's thread. A log line costs about 18 µs. At rest, telemetry adds about 2 MB.

It also costs build time. On the same machine, a clean debug build of a small Laravel Rust application took 33.4 seconds with telemetry compiled in and 29.5 seconds without, and a release build 67.0 against 60.4 seconds. It adds 14 crates to the 298 the application compiles otherwise, and 1.7 MB (6 %) to the release binary. With `LB_TELEMETRY=false` and no `OTEL_EXPORTER_OTLP_ENDPOINT` of your own, the framework installs no OpenTelemetry layer, so no spans are built for export.
