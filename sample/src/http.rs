//! The routes, under `/api`, one for each way a request can fail.

use laravel::prelude::*;

use crate::jobs::SendInvoice;

pub fn routes(route: &mut Router) {
    route.get("/invoices/{invoice}", show_invoice);
    route.get("/reports/monthly", monthly_report);
    route.post("/invoices/{invoice}/send", send_invoice);
}

/// An error of the application's own, with the error that caused it.
#[derive(Debug, thiserror::Error)]
pub enum InvoiceError {
    #[error("invoice {0} can't be read")]
    Unreadable(u64, #[source] std::io::Error),
}

/// `GET /api/invoices/{invoice}`: fails with a `500`, because the invoice's
/// file is not there.
pub async fn show_invoice(Params(invoice): Params<u64>) -> laravel::Result<String> {
    let path = format!("storage/app/invoices/{invoice}.pdf");
    let contents = std::fs::read(&path).map_err(|error| InvoiceError::Unreadable(invoice, error))?;

    Ok(format!("{} bytes", contents.len()))
}

/// `GET /api/reports/monthly`: panics, reading a row that is not there.
pub async fn monthly_report() -> String {
    let rows: Vec<&str> = Vec::new();
    let december = 11;

    rows[december].to_string()
}

/// `POST /api/invoices/{invoice}/send`: queues a job that will fail.
pub async fn send_invoice(Params(invoice): Params<u64>) -> laravel::Result<String> {
    let id = SendInvoice { invoice_id: invoice }.dispatch().await?;

    Ok(format!("Queued as {id}"))
}
