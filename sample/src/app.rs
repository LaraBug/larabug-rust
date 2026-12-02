use laravel::Application;
use laravel::foundation::ApplicationBuilder;

/// The application. LaraBug is one provider; everything else is what any
/// Laravel Rust application has.
pub fn configure() -> ApplicationBuilder {
    Application::configure()
        .with_providers(|providers| {
            providers.add(larabug::laravel::LaraBugServiceProvider);
        })
        .with_migrations(laravel::db::migrations!("database/migrations"))
        .with_routing(|routing, _| {
            routing.api(crate::http::routes);
        })
}
