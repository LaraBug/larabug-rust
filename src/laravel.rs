//! The service provider for Laravel Rust, behind the `laravel` feature.
//!
//! Register it in `src/app.rs`:
//!
//! ```ignore
//! Application::configure()
//!     .with_providers(|providers| {
//!         providers.add(larabug::laravel::LaraBugServiceProvider);
//!     })
//! ```
//!
//! and set the DSN in `.env`, the same one the PHP SDK reads:
//!
//! ```ini
//! LB_DSN=https://login-key:project-key@www.larabug.com/api/log
//! ```
//!
//! From then on, every failure the framework reports arrives in LaraBug: an
//! error a handler returns with a `5xx` status, a panic in a handler, a job
//! that failed for good, a scheduled task that failed, and anything passed to
//! `laravel::report`. Each says what it came from: the request's method,
//! path, route and id, the job's name, queue and attempt, or the task.
//!
//! Like the PHP SDK, it only reports in the environments listed in
//! `LB_ENVIRONMENTS` (comma separated), which defaults to `production`.
//!
//! # How it finds out what an error came from
//!
//! Laravel runs each request, job, scheduled task and command inside a
//! `tracing` span that names it. The provider adds a small `tracing` layer
//! that keeps those names for the thread that is working on them, and the
//! reporter and the panic hook read them from there.
//!
//! # The user
//!
//! The framework does not tell a reporter who is signed in. Add the user to
//! the context in a middleware, and the SDK sends it as the report's user:
//!
//! ```ignore
//! laravel::context::add("user", serde_json::json!({ "id": user.id, "email": user.email }));
//! ```

use std::cell::RefCell;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use laravel::config::{Config as AppConfig, Env};
use laravel::container::{Container, Registrar};
use laravel::context::Context;
use laravel::foundation::ServiceProvider;
use serde_json::{Map, Value};
use tracing::field::{Field, Visit};
use tracing::span::{Attributes, Id, Record};
use tracing_subscriber::layer::{Context as LayerContext, Layer};
use tracing_subscriber::registry::LookupSpan;

use crate::Dsn;
use crate::capture::{Captured, Location, Origin, Trace};
use crate::client;

/// Registers LaraBug with a Laravel Rust application. See the [module](self).
pub struct LaraBugServiceProvider;

/// The provider's configuration section, read from the environment. An
/// application may change it in `with_config`:
///
/// ```ignore
/// .with_config(|config, _| {
///     config.section_mut::<larabug::laravel::LaraBugConfig>().release = Some("1.4.2".into());
/// })
/// ```
#[derive(Debug, Clone)]
pub struct LaraBugConfig {
    /// Where to report, from `LB_DSN`. Nothing is reported without one.
    pub dsn: Option<Dsn>,
    /// The environments (`APP_ENV`) to report in, from `LB_ENVIRONMENTS`.
    /// Defaults to `production`.
    pub environments: Vec<String>,
    /// The application's version, from `LB_RELEASE`.
    pub release: Option<String>,
    /// Whether `LB_DSN` was set to something that is not a DSN, so the
    /// provider can say so once the log is there to say it in.
    invalid_dsn: bool,
}

impl ServiceProvider for LaraBugServiceProvider {
    fn config(&self, config: &mut AppConfig, env: &Env) {
        // Read as text and parsed here, rather than by `env.get::<Dsn>`: the
        // framework quotes an invalid value in its startup error, and a DSN
        // holds the keys.
        let raw_dsn = env.get::<String>("LB_DSN");
        let dsn = raw_dsn.as_deref().and_then(|dsn| dsn.parse::<Dsn>().ok());

        let environments = env
            .get::<String>("LB_ENVIRONMENTS")
            .map(|list| {
                list.split(',')
                    .map(|name| name.trim().to_string())
                    .filter(|name| !name.is_empty())
                    .collect()
            })
            .unwrap_or_else(|| vec!["production".to_string()]);

        config.set(LaraBugConfig {
            invalid_dsn: raw_dsn.is_some() && dsn.is_none(),
            dsn,
            environments,
            release: env.get::<String>("LB_RELEASE"),
        });
    }

    fn register(&self, app: &mut Registrar) {
        let settings = app.config().section::<LaraBugConfig>().clone();
        let environment = app.config().app.env.to_string();

        let Some(dsn) = settings.dsn else {
            return;
        };

        if !settings.environments.contains(&environment) {
            return;
        }

        let mut config = crate::Config::new(dsn);
        config.environment = environment;
        config.release = settings.release;

        // Starts the queue's thread and the panic hook. The framework
        // installed its own panic hook before any provider ran, so the SDK's
        // runs first and sees every panic, including the ones the framework
        // catches.
        client::start(config);

        app.logging().layer(WorkLayer);
        app.errors().report_all(report);

        // Dropped when the application shuts down, which gives the reports of
        // a short command, such as `schedule:run`, the time to go out.
        app.singleton(async |_| Ok(FlushOnExit));
    }

    async fn boot(&self, app: &Container) -> laravel::Result<()> {
        if app.config().section::<LaraBugConfig>().invalid_dsn {
            tracing::warn!(target: "larabug", "LB_DSN is not a valid DSN, so LaraBug is not reporting");
        }

        if client::get().is_some() {
            // Built now, so it exists to be dropped at shutdown. Not being
            // able to build it only costs the flush.
            let _ = app.resolve::<FlushOnExit>().await;
        }

        Ok(())
    }
}

/// Waits for the queue when the application shuts down.
struct FlushOnExit;

impl Drop for FlushOnExit {
    fn drop(&mut self) {
        client::flush(Duration::from_secs(2));
    }
}

/// The reporter the framework calls with every failure. Runs inside the
/// request, job or task that failed, on its thread.
fn report(error: &laravel::Error) {
    let Some(client) = client::get() else {
        return;
    };

    let is_panic = error.type_name().ends_with("errors::panic::Panic");

    // A caught panic: the SDK's panic hook reported it already, with the
    // stack of where it happened, which this error no longer has.
    if is_panic
        && let Some(location) = panic_location(error)
        && client.panic_was_reported(&location.file, location.line)
    {
        return;
    }

    let mut chain = error.chain().map(|cause| cause.to_string());
    let message = chain.next().unwrap_or_default();
    let (context, user) = current_context();

    // The stack where the error was created, which Laravel only keeps when
    // `RUST_BACKTRACE` or `RUST_LIB_BACKTRACE` is set. Formatting it is slow,
    // so the error is handed to the SDK's thread to do it there.
    let trace = if error.backtrace().is_some() {
        let error = error.clone();
        Trace::Deferred(Box::new(move || error.backtrace().map(ToString::to_string)))
    } else {
        Trace::None
    };

    client.send(Captured {
        class: if is_panic {
            "panic".to_string()
        } else {
            error.type_name().to_string()
        },
        message,
        causes: chain.collect(),
        location: if is_panic {
            panic_location(error)
        } else {
            error.location().map(|location| Location {
                file: location.file().to_string(),
                line: location.line(),
                column: Some(location.column()),
            })
        },
        trace,
        origin: current_origin(),
        context,
        user,
        thread: client::current_thread_name(),
        occurred_at: SystemTime::now(),
    });
}

/// Where a caught panic happened. The framework's `Panic` type is not part of
/// its public API, so this is read from its message, which is
/// `panic at src/file.rs:42:9: the message`.
fn panic_location(error: &laravel::Error) -> Option<Location> {
    let text = error.to_string();
    let rest = text.strip_prefix("panic at ")?;
    let (location, _message) = rest.split_once(": ")?;

    let mut parts = location.rsplitn(3, ':');
    let column = parts.next()?.parse().ok();
    let line = parts.next()?.parse().ok()?;
    let file = parts.next()?.to_string();

    Some(Location { file, line, column })
}

/// The values the application added to the context, and the user among them.
/// Empty outside the application, such as in a task spawned with
/// `tokio::spawn`.
pub(crate) fn current_context() -> (Map<String, Value>, Option<Value>) {
    if Context::current().is_none() {
        return (Map::new(), None);
    }

    let values = laravel::context::all();
    let user = values.get("user").cloned().or_else(|| {
        values
            .get("user_id")
            .map(|id| serde_json::json!({ "id": id }))
    });

    (values, user)
}

thread_local! {
    /// The requests, jobs, tasks and commands this thread is working on right
    /// now, innermost last. Kept by `WorkLayer` as their spans are entered and
    /// exited.
    static WORK: RefCell<Vec<Arc<Mutex<Work>>>> = const { RefCell::new(Vec::new()) };
}

/// The work being done on this thread, read without ever waiting: this also
/// runs inside the panic hook.
pub(crate) fn current_origin() -> Origin {
    WORK.try_with(|work| {
        let work = work.try_borrow().ok()?;
        let innermost = work.last()?.try_lock().ok()?;

        Some(innermost.origin())
    })
    .ok()
    .flatten()
    .unwrap_or_default()
}

/// What a framework span says about the work it runs.
#[derive(Debug, Default)]
struct Work {
    kind: WorkKind,
    fields: Map<String, Value>,
}

#[derive(Debug, Default, Clone, Copy)]
enum WorkKind {
    #[default]
    Request,
    Job,
    ScheduledTask,
    Command,
}

impl Work {
    fn text(&self, field: &str) -> Option<String> {
        match self.fields.get(field)? {
            Value::String(text) => Some(text.clone()),
            other => Some(other.to_string()),
        }
    }

    fn origin(&self) -> Origin {
        match self.kind {
            WorkKind::Request => Origin::Request {
                id: self.text("id"),
                method: self.text("method"),
                path: self.text("path"),
                route: self.text("route"),
            },
            WorkKind::Job => Origin::Job {
                id: self.text("id"),
                name: self.text("job"),
                connection: self.text("connection"),
                queue: self.text("queue"),
                attempt: self.fields.get("attempt").and_then(Value::as_u64),
            },
            WorkKind::ScheduledTask => Origin::ScheduledTask {
                name: self.text("task"),
            },
            WorkKind::Command => Origin::Command {
                name: self.text("command"),
            },
        }
    }
}

impl Visit for Work {
    fn record_str(&mut self, field: &Field, value: &str) {
        self.fields.insert(field.name().to_string(), value.into());
    }

    fn record_u64(&mut self, field: &Field, value: u64) {
        self.fields.insert(field.name().to_string(), value.into());
    }

    fn record_i64(&mut self, field: &Field, value: i64) {
        self.fields.insert(field.name().to_string(), value.into());
    }

    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        // The framework records most fields with `%`, which arrive here as
        // their `Display`, unquoted.
        self.fields
            .insert(field.name().to_string(), format!("{value:?}").into());
    }
}

/// The `tracing` layer that keeps track of which request, job, task or
/// command each thread is working on.
struct WorkLayer;

impl<S> Layer<S> for WorkLayer
where
    S: tracing::Subscriber + for<'lookup> LookupSpan<'lookup>,
{
    fn on_new_span(&self, attributes: &Attributes<'_>, id: &Id, context: LayerContext<'_, S>) {
        let metadata = attributes.metadata();

        // Only the framework's own spans. An application may name a span of
        // its own `request`.
        if !metadata.target().starts_with("laravel") {
            return;
        }

        let kind = match metadata.name() {
            "request" => WorkKind::Request,
            "job" => WorkKind::Job,
            "scheduled_task" => WorkKind::ScheduledTask,
            "command" => WorkKind::Command,
            _ => return,
        };

        let mut work = Work {
            kind,
            fields: Map::new(),
        };
        attributes.record(&mut work);

        if let Some(span) = context.span(id) {
            span.extensions_mut().insert(Arc::new(Mutex::new(work)));
        }
    }

    /// The route is only known once the router has matched the request, so
    /// the framework records it on the span later.
    fn on_record(&self, id: &Id, values: &Record<'_>, context: LayerContext<'_, S>) {
        if let Some(work) = work_of(id, &context)
            && let Ok(mut work) = work.lock()
        {
            values.record(&mut *work);
        }
    }

    fn on_enter(&self, id: &Id, context: LayerContext<'_, S>) {
        if let Some(work) = work_of(id, &context) {
            let _ = WORK.try_with(|stack| {
                if let Ok(mut stack) = stack.try_borrow_mut() {
                    stack.push(work);
                }
            });
        }
    }

    fn on_exit(&self, id: &Id, context: LayerContext<'_, S>) {
        if let Some(work) = work_of(id, &context) {
            let _ = WORK.try_with(|stack| {
                if let Ok(mut stack) = stack.try_borrow_mut()
                    && let Some(position) = stack
                        .iter()
                        .rposition(|entered| Arc::ptr_eq(entered, &work))
                {
                    stack.remove(position);
                }
            });
        }
    }
}

fn work_of<S>(id: &Id, context: &LayerContext<'_, S>) -> Option<Arc<Mutex<Work>>>
where
    S: tracing::Subscriber + for<'lookup> LookupSpan<'lookup>,
{
    context
        .span(id)?
        .extensions()
        .get::<Arc<Mutex<Work>>>()
        .cloned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_where_a_caught_panic_happened() {
        let error = laravel::Error::msg(
            "panic at src/http/handlers/reports.rs:42:9: the disk is full: really",
        );

        assert_eq!(
            panic_location(&error),
            Some(Location {
                file: "src/http/handlers/reports.rs".to_string(),
                line: 42,
                column: Some(9)
            })
        );
        assert_eq!(
            panic_location(&laravel::Error::msg("panic: no location")),
            None
        );
        assert_eq!(
            panic_location(&laravel::Error::msg("the disk is full")),
            None
        );
    }

    #[test]
    fn keeps_the_work_of_the_span_that_is_entered() {
        use tracing_subscriber::layer::SubscriberExt;

        let subscriber = tracing_subscriber::registry().with(WorkLayer);

        tracing::subscriber::with_default(subscriber, || {
            assert_eq!(current_origin(), Origin::Unknown);

            let request = tracing::info_span!(
                target: "laravel::request",
                "request",
                id = "4bf92f",
                method = %"POST",
                path = %"/orders/42/ship",
                route = tracing::field::Empty,
            );
            request.record("route", "/orders/{order}/ship");

            // Someone else's span of the same name is not the framework's.
            let _theirs = tracing::info_span!("request", id = "not-ours").entered();

            request.in_scope(|| {
                assert_eq!(
                    current_origin(),
                    Origin::Request {
                        id: Some("4bf92f".to_string()),
                        method: Some("POST".to_string()),
                        path: Some("/orders/42/ship".to_string()),
                        route: Some("/orders/{order}/ship".to_string()),
                    }
                );

                let job = tracing::info_span!(target: "laravel::queue", "job", job = %"podcasts.process", attempt = 2u64);
                job.in_scope(|| {
                    assert!(matches!(
                        current_origin(),
                        Origin::Job { name: Some(name), attempt: Some(2), .. } if name == "podcasts.process"
                    ));
                });
            });

            assert_eq!(current_origin(), Origin::Unknown);
        });
    }
}
