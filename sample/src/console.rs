//! The schedule, with a task that fails every time it runs.

use laravel::schedule::{self, Schedule};

#[schedule::tasks]
fn schedule(schedule: &mut Schedule) {
    schedule.call(sync_exchange_rates).every_minute();
}

/// Fetches the day's exchange rates. The feed is always down.
async fn sync_exchange_rates() -> laravel::Result<()> {
    Err(laravel::Error::msg("the exchange rate feed answered 503"))
}
