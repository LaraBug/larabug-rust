//! The queued jobs the job scenarios dispatch.

use laravel::queue::{Queueable, job};

/// Fails, and gives up after its first attempt.
#[derive(Queueable)]
pub struct FailingJob {
    pub run: String,
}

#[job(tries = 1)]
impl FailingJob {
    async fn handle(self) -> laravel::Result<()> {
        Err(laravel::Error::msg(format!(
            "Suite failing job [{}]",
            self.run
        )))
    }
}

/// Panics, and gives up after its first attempt.
#[derive(Queueable)]
pub struct PanickingJob {
    pub run: String,
}

#[job(tries = 1)]
impl PanickingJob {
    async fn handle(self) -> laravel::Result<()> {
        panic!("Suite panicking job [{}]", self.run);
    }
}
