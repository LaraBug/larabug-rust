//! What the spans do not say, from the framework's events.
//!
//! - A job attempt's span says failed or not. The `JobProcessed` event says
//!   how it ended: succeeded, released, retrying, failed for good, and a few
//!   more. Its outcome is noted here and read when the attempt's span ends.
//! - A scheduled task's span carries its description and nothing else, and a
//!   skipped task has no span. The scheduler's events carry the cron
//!   expression, the result and the skips, so scheduled tasks are recorded
//!   from the events alone.
//!
//! Listeners run in the job's or the task's context, on the thread that runs
//! it, so they read the trace of the work they are about the same way an
//! error report does.

use laravel::event::{Dispatcher, Event};
use laravel::queue::events::{JobOutcome as FrameworkOutcome, JobProcessed};
use laravel::schedule::TaskInfo;
use laravel::schedule::events::{ScheduledTaskFailed, ScheduledTaskFinished, ScheduledTaskSkipped};

use std::collections::HashSet;
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use super::records::{Record, TaskRun, TaskStatus};
use super::{JobOutcome, now};

/// The traces of the task runs whose failure the `ScheduledTaskFinished`
/// listener already recorded. The framework sends `ScheduledTaskFailed`
/// after it for the same run, which is then skipped. A failure before the
/// task ran (a constraint that failed) only sends `ScheduledTaskFailed`.
static FAILURES_RECORDED: Mutex<Option<HashSet<String>>> = Mutex::new(None);

/// Registers the listeners.
pub(crate) fn listen(events: &mut Dispatcher) {
    events.listen(|event: Event<JobProcessed>| async move {
        job_processed(&event);
    });
    events.listen(|event: Event<ScheduledTaskFinished>| async move {
        task_finished(&event);
    });
    events.listen(|event: Event<ScheduledTaskFailed>| async move {
        task_failed(&event);
    });
    events.listen(|event: Event<ScheduledTaskSkipped>| async move {
        task_skipped(&event);
    });
}

fn job_processed(event: &JobProcessed) {
    let Some(telemetry) = super::get().filter(|telemetry| telemetry.settings().jobs) else {
        return;
    };

    let outcome = match event.outcome {
        FrameworkOutcome::Succeeded
        | FrameworkOutcome::Deleted
        | FrameworkOutcome::MissingModels => JobOutcome::Completed,
        // The PHP SDK has no status for an attempt that failed and will run
        // again. It goes back on the queue, which is what `released` says
        // in LaraBug, and the job's later attempt says how it ended.
        FrameworkOutcome::Released | FrameworkOutcome::Retrying => JobOutcome::Released,
        FrameworkOutcome::Failed => JobOutcome::Failed,
        FrameworkOutcome::Debounced => JobOutcome::Skipped,
        #[allow(unreachable_patterns)]
        _ => JobOutcome::Completed,
    };

    telemetry.note_job_outcome(&event.job.id.to_string(), event.job.attempt, outcome);
}

fn task_finished(event: &ScheduledTaskFinished) {
    let result = &event.result;
    let failed = result.error.is_some();

    if failed && let Some(trace_id) = crate::laravel::current_trace_id() {
        let mut recorded = FAILURES_RECORDED
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let recorded = recorded.get_or_insert_with(HashSet::new);
        if recorded.len() > 1000 {
            recorded.clear();
        }
        recorded.insert(trace_id);
    }

    record_task(
        &result.task,
        if failed {
            TaskStatus::Failed
        } else {
            TaskStatus::Ran
        },
        result.duration.into(),
    );
}

fn task_failed(event: &ScheduledTaskFailed) {
    if let Some(trace_id) = crate::laravel::current_trace_id() {
        let mut recorded = FAILURES_RECORDED
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if recorded
            .as_mut()
            .is_some_and(|recorded| recorded.remove(&trace_id))
        {
            return;
        }
    }

    record_task(
        &event.result.task,
        TaskStatus::Failed,
        event.result.duration.into(),
    );
}

fn task_skipped(event: &ScheduledTaskSkipped) {
    record_task(&event.task, TaskStatus::Skipped, Duration::ZERO);
}

fn record_task(task: &TaskInfo, status: TaskStatus, duration: Duration) {
    let Some(telemetry) = super::get() else {
        return;
    };
    if !telemetry.settings().scheduled_tasks {
        return;
    }

    let name = task_name(task);
    // The SDK's own tasks are not the application's, as the PHP SDK says.
    if name.starts_with("larabug:") {
        return;
    }

    telemetry.send(Record::ScheduledTask(Box::new(TaskRun {
        ids: crate::laravel::current_trace_ids().unwrap_or_default(),
        name,
        expression: task.expression.clone(),
        status,
        duration,
        ran_at: now(),
    })));
}

/// The task as the PHP SDK names it: its name, and for a command line, the
/// command and its arguments without the program in front of them (the PHP
/// SDK strips `php artisan`, a Laravel Rust command line starts with the
/// application's binary).
fn task_name(task: &TaskInfo) -> String {
    task_name_of(&task.name, task.command.as_deref())
}

fn task_name_of(name: &str, command: Option<&str>) -> String {
    let name = name.trim();

    if let Some(command) = command.filter(|command| !command.is_empty())
        && let Some(position) = name.find(command)
        && position > 0
        && name[..position].ends_with(char::is_whitespace)
    {
        return name[position..].to_string();
    }

    match (name.is_empty(), command) {
        (false, _) => name.to_string(),
        (true, Some(command)) if !command.is_empty() => command.to_string(),
        _ => "Closure".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_a_task_without_the_program_that_runs_it() {
        assert_eq!(
            task_name_of(
                "/srv/app/bin/app orders:prune --days=30",
                Some("orders:prune")
            ),
            "orders:prune --days=30"
        );
        assert_eq!(
            task_name_of("Prune the orders", Some("orders:prune")),
            "Prune the orders"
        );
        assert_eq!(task_name_of("app::tasks::prune", None), "app::tasks::prune");
        assert_eq!(task_name_of("", None), "Closure");
    }
}
