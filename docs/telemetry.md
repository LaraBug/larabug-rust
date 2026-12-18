# Telemetry

Published at https://www.larabug.com/docs/rust/telemetry.

With Laravel Rust the client sends what your application does, the way the Laravel client does for a Laravel application:

* Each request, with its queries, cache calls, outgoing requests and mail.
* Each queue job attempt, and how it ended.
* Each command.
* Each scheduled task run, failure and skip, with its cron expression.
* Your log lines.

They land on the same pages in the panel as a PHP application's, and the issues read from them open the same way: [What opens an issue](https://www.larabug.com/docs/issues/overview) has them all. [What LaraBug records](https://www.larabug.com/docs/telemetry/overview) describes each kind for every client.

## On by default

The `laravel` feature includes telemetry, and it is on with the Laravel client's defaults: every stream on, one request in ten, and logs from `info`. It runs where error reporting runs, so only in the environments in `LB_ENVIRONMENTS`. To send errors only:

```ini
LB_TELEMETRY=false
```

Telemetry is a Laravel Rust feature. A [plain Rust program](plain-rust.md) sends none.

## Each stream's switch

| Variable | What it turns off |
| --- | --- |
| `LB_TRACK_REQUESTS` | Requests, and the queries, cache calls, outgoing requests and mail inside them. |
| `LB_TRACK_JOBS` | Queue job attempts. |
| `LB_TRACK_COMMANDS` | Console commands. |
| `LB_TRACK_SCHEDULED_TASKS` | Scheduled task runs and skips. |
| `LB_LOGS_ENABLED` | Log lines. |

Each defaults to `true`. The sample rates, the caps and the batch sizes are on [Configuration](configuration.md#telemetry).

LaraBug has a switch of its own for each stream, in the application's settings in the panel. A new application accepts every stream. One that somebody switched off answers with a 403, and the client stops sending that stream for an hour.

## Where it comes from

Laravel Rust describes its own work as OpenTelemetry spans: a span for each request, query, cache call, outgoing request, mail, job attempt, command and scheduled task. The `telemetry` feature turns on the framework's OpenTelemetry support, and the client gives the framework a tracer provider with a span processor of its own. The processor folds each request's spans into one record, as the Laravel client sends it, and hands it to a thread of the client's own, which posts the records in batches to the same address as your errors.

What spans do not say comes from the framework's events: how a job attempt ended (completed, released or failed) and each scheduled task's cron expression, result and skipped runs. Logs come from your application's `tracing` events.

## Your own OpenTelemetry endpoint

If you export traces to a tool of your own with `OTEL_EXPORTER_OTLP_ENDPOINT`, they keep going there. The client's provider replaces the one the framework would have built, so it sends to your endpoint too, over OTLP with your headers and your service name. Your `OTEL_TRACES_SAMPLER` ratio is applied to what goes to your endpoint, by trace id. A parent based sampler is applied as its ratio.

## Sampling

A request is sampled before its children are kept, so a request that is not sampled costs only its counts. The decision is made once per request, and every query and call inside it follows it.

A request that ends in a `5xx` is sent anyway at `LB_REQUEST_EXCEPTION_SAMPLE_RATE`, which is every one by default. It carries its route, status, duration, counts and mail, but not the lists of queries, cache calls and outgoing requests it did not keep, and not its headers, address, user agent, query parameter names, sizes or user. Each record says the rate it was sampled at, so the counts in the panel stay right.

A job attempt is only sampled when it is a first attempt that completed. Releases, retries and failures are always sent. Commands, scheduled tasks and logs are not sampled.

## Linking requests, jobs and errors

Every request, job attempt, command and scheduled task run has a trace id, written as the Laravel client writes it: 32 hex characters, grouped 8, 4, 4, 4 and 12. An error reported inside one carries its trace id, so LaraBug links the error to the request or job it happened in. A job carries the trace id of the request that queued it as its parent, and so does a job queued by another job.

The ids follow W3C trace context. A request that starts a trace has the OpenTelemetry trace id, the one your own tracing tool shows. A request that arrives with a `traceparent` header from another service gets an id of its own, with that trace as its parent. The client carries its id in `tracestate` as a `larabug` entry, which the framework passes on to the jobs you queue, the processes your scheduler starts and the requests you make, so you will see that entry in their `tracestate`.

Errors only carry a trace id while telemetry is on. With `LB_TELEMETRY=false` they arrive on their own.

## When LaraBug says no

The client listens to LaraBug's answers the way the Laravel client does.

1. **Over the plan's allowance (402).** Nothing is sent or kept for as long as LaraBug says, five minutes when it does not say, an hour at most.
2. **Too many requests (429).** The batch waits and goes again once the time LaraBug asks for is over, 30 seconds when it does not say, a minute at most. Records keep being collected.
3. **A stream switched off for the application (403).** That stream, with what was waiting in it, is dropped for an hour. The others carry on.
4. **No answer, or a server error.** The batch waits and goes again, after 5 seconds, then twice as long after each failure in a row, up to five minutes. A server error that says how long to wait is believed up to ten minutes. An accepted post that took two seconds or more makes the next one wait 30 seconds.
5. **Any other refusal.** The batch is dropped.

Records wait in one queue of 10,000 on their way to the client's thread, and are dropped when it is full. While posts wait, each stream keeps ten batches at most and drops its oldest records beyond that: 1,000 requests, 500 job attempts, 500 log lines, 200 commands and 200 task runs at the default batch sizes. Error reports have a thread and a queue of their own, so a refusal of telemetry never holds them up.

## What Laravel Rust does not tell the client

The framework's spans and events do not carry everything the Laravel client sends. What is missing or approximate:

1. **Requests.** No route name, handler or domain, no phase timings (bootstrap, middleware, render), no memory and no request body. The counts of queued jobs, errors and log lines per request are 0. Request and response sizes come from `Content-Length`, so a streamed response has none.
2. **Queries.** The connection is the database system (`sqlite`, `postgresql`, `mysql`), since the span does not name the connection, so two connections to one system share a name. No query plans.
3. **Cache calls.** No lifetime on a write.
4. **Mail.** The mailable, the recipient count, whether it failed and how long it took. No subject, no cc or bcc counts, no recipient domains: the framework keeps them off its spans on purpose.
5. **Outgoing requests.** When there was no answer, the reason is the framework's (`timeout`, `dns`, `tls`, `connection_refused`), not an exception message.
6. **Jobs.** No maximum tries, timeout, payload, tags or memory, and not the time the job was queued, so its `created_at` is when the attempt ended. An attempt that failed and will run again is sent as `released`, which is how LaraBug shows a job waiting for its next attempt. A job's failure goes to LaraBug as an error report, linked by trace id, rather than inside the job's record. Jobs on the `sync` connection have no events, so their status comes from the span: failed or completed.
7. **Commands.** No arguments and no memory.
8. **Scheduled tasks.** Whether a task runs without overlapping is not known, so it is sent as no.
9. **Logs.** Lines from other crates are not sent, and the framework's own lines only with the fields the framework itself exports. Lines written through the `log` crate rather than `tracing` are not sent either.
10. **Queues.** Their depth is not sent, since nothing in the framework gives it.

So three kinds of issue never open for a Rust application: high memory, missing indexes and queue backlogs.

## What is left out

Some work is never sent, whatever the switches say:

* Requests to `/up`, and to any path that starts with `/health`.
* The commands that run the others or are only a prompt: `serve`, `queue:work`, `queue:listen`, `schedule:run`, `schedule:work`, `schedule:finish`, `list`, `help`, `tinker`, the `horizon` commands and the client's own `larabug:` commands. A command run from inside other work is not sent on its own.
* A job the framework dropped in favour of a later dispatch of the same one.
* The line Laravel Rust logs for every request, since the request's own record already says it.

## In the panel

The pages are the same, with what a Rust application does not send left out, when every application in view is Rust:

* A request shows its route. What serves a Rust route is a handler rather than a controller action, and Laravel Rust does not say which one, so the request page has no action and no route name. It has no memory or body sizes either, and its headers are shown only for a request that was sampled.
* A job is named by its Rust type rather than a class, and has no memory.
* A command has no arguments.
* A log line's channel is the `tracing` target it was logged under, and is called that.
* Mail has no subject.
* A query has no plan.

## What it costs

On LaraBug, every request, job attempt, command, task run and log line counts towards your monthly telemetry allowance, which is apart from the issues allowance: an account over its telemetry allowance has telemetry paused while its errors keep arriving. [How LaraBug works](https://www.larabug.com/docs/general/how-larabug-works#events) has the two allowances, and sampling is the lever.

In your application, it was measured on an Apple M1 Max with a test application in a release build: 20,000 requests at a concurrency of 8 to a route that runs eleven queries (an N+1 of ten), three cache calls and one outgoing request to the same application, which is 17 spans per request. The figure is the application's CPU time, user and system, which includes the client's own threads, compared with the same run with telemetry off. Means of three rounds.

| | Application CPU per 1,000 spans | Memory after the run |
| --- | --- | --- |
| Telemetry off | the baseline | 33.6 MB |
| The framework's own OTLP exporter, for comparison | 11.8 ms | 38.8 MB |
| Telemetry on, one request in ten (the default) | 13.9 ms | 40.3 MB |
| Telemetry on, every request sent | 19.7 ms | 40.5 MB |

Most of it is the framework building its OpenTelemetry spans, which any OpenTelemetry export pays: with requests switched off, so that spans are built and counted but nothing is sent, it is 13.0 ms. Sending every request adds the work of turning each one into its record and posting it, on the client's thread. A log line costs about 18 µs. At rest, telemetry adds about 2 MB.

It costs build time too. On the same machine, telemetry made a clean debug build of a small Laravel Rust application 3.9 seconds slower (33.4 against 29.5 seconds) and a release build 6.6 seconds slower (67.0 against 60.4). It adds 14 crates to the 298 the application compiles otherwise, and 1.7 MB (6 %) to the release binary. Those figures are from Laravel Rust 0.1. With Laravel Rust 0.4, telemetry adds 20 crates to the 290 a small application compiles otherwise.

With `LB_TELEMETRY=false` and no `OTEL_EXPORTER_OTLP_ENDPOINT` of your own, the framework installs no OpenTelemetry layer, so no spans are built at all.
