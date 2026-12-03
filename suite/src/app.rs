use laravel::Application;
use laravel::foundation::ApplicationBuilder;

use crate::http::IgnoredError;

/// The application. LaraBug is one provider; everything else is what any
/// Laravel Rust application has.
pub fn configure() -> ApplicationBuilder {
    Application::configure()
        .with_providers(|providers| {
            providers.add(larabug::laravel::LaraBugServiceProvider);
        })
        .with_errors(|errors, _| {
            // The framework's own way to keep an error type from every
            // reporter. The `exception.ignored` scenario checks it holds.
            errors.dont_report::<IgnoredError>();
        })
        .with_migrations(laravel::db::migrations!("database/migrations"))
        .with_routing(|routing, _| {
            routing.api(crate::http::routes);
        })
}
