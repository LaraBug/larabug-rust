# LaraBug Suite for Rust

A Laravel Rust application that fires scenarios at a LaraBug install and checks what arrived. It is the Rust counterpart of `larabug-suite`: every way the Rust SDK can report has a scenario here that triggers it and, where LaraBug's API can show it, reads it back to confirm it landed.

Everything the suite can fire lives in one place, `src/scenarios.rs`. The commands `suite:list` and `suite:run` both read that list.

The SDK is used from the directory above (`larabug = { path = ".." }`), so the suite always tests the code it sits beside.

## Setup

```
cp .env.example .env
cargo run -- migrate
```

Then fill in `.env`:

| Key | Purpose |
|-----|---------|
| `LB_DSN` | What the SDK reports with. The DSN of a LaraBug application made for the suite. |
| `LB_ENVIRONMENTS` | The environments the SDK reports in. Has to hold the suite's `APP_ENV`. |
| `SUITE_LARABUG_URL` | The LaraBug the suite reads results back from. |
| `SUITE_PROJECT_ID` | The id of that application, as it is in the address of its page in the panel. |
| `SUITE_API_TOKEN` | A LaraBug API token, so `suite:run` can read reports back and check them. |
| `SUITE_APP_URL` | Where this application runs, for the scenarios that are a request. |
| `SUITE_ASSERT_TIMEOUT` | How many seconds a check waits for a report to arrive. |

Without `SUITE_API_TOKEN` and `SUITE_PROJECT_ID` the suite still fires every scenario. It cannot check any of them, and a run says "ran" rather than "pass" or "FAIL".

The token is one the `api` guard of LaraBug accepts: the account's API token, or a device token from `POST /api/login`.

## Running

Start the application, then run the suite from a second terminal:

```
cargo run
cargo run -- suite:run
```

```
# What exists
cargo run -- suite:list

# One feature
cargo run -- suite:run --feature=jobs

# One scenario
cargo run -- suite:run --scenario=exception.panic
```

`suite:run` exits with 1 when a scenario fails, so a release can gate on it.

The job scenarios queue a job and then run `queue:work --stop-when-empty` themselves, so they need no worker. When a worker is already running, it takes the job and the suite's own worker finds the queue empty. The schedule and command scenarios run `schedule:run` and `suite:fail` as new processes, the way cron would.

## What is checked, and what is not

LaraBug's read API returns an issue's type, message, file, line, URL, headers and stack. It does not return its custom data or its user. So the suite checks:

1. That a report arrived, or that none did when none should.
2. That one failure is one report. A panic that the SDK's hook and the framework both see must not arrive twice.
3. The type, the file, the URL and the headers.
4. That no secret arrived: not in the message, the URL, the headers or the cookie.
5. That a panic has a stack.

What a report came from (the route, the job's name and attempt, the task, the command), the causes of an error, the context values and the user are in the report's custom data. `suite:list` says for each scenario what to look at by eye in the panel. Once the API returns `custom_data` and `user`, those become checks.

## On a server

The suite is an ordinary Laravel Rust application, in the `suite` directory of this repository. A server needs:

1. Rust 1.99 or later, to build it: `cargo build --release` in `suite`. The first build took 1 minute 48 seconds on a laptop, and will take longer on a small server. The release profile keeps limited debug info, so reports have files, lines and full function names.
2. A process that runs the binary, `target/release/larabug-suite`, kept alive by the server's process manager, with a web server in front of the port it listens on.
3. Optionally a second process for `larabug-suite queue:work`, and a cron line that runs `larabug-suite schedule:run` every minute. The scheduled task of the suite does nothing unless the suite itself asked for it, so the cron line adds no noise.
4. The `.env` above, with `APP_ENV` in `LB_ENVIRONMENTS`, and `SUITE_APP_URL` set to the site's own address.

Run `larabug-suite migrate` once after the first build, and `larabug-suite suite:run` to test the deployment. `larabug-suite larabug:test` alone says whether the SDK can reach LaraBug from that server.
