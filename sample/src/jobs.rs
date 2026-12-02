//! A queued job that fails.

use laravel::queue::{Queueable, job};

/// Mails an invoice. The mail server always refuses it, and the job gives up
/// after its first attempt.
#[derive(Queueable)]
pub struct SendInvoice {
    pub invoice_id: u64,
}

#[job(tries = 1)]
impl SendInvoice {
    async fn handle(self) -> laravel::Result<()> {
        Err(laravel::Error::msg(format!(
            "the mail server refused invoice {}",
            self.invoice_id
        )))
    }
}
