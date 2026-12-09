# Dependencies

Published at https://www.larabug.com/docs/rust/dependencies.

LaraBug checks your dependencies for known vulnerabilities, as it does for Composer and npm. A deployed Rust application is one binary, and the `Cargo.lock` it was built from is usually not on the server. So you build the lockfile into the binary, and the SDK sends what is in it.

With Laravel Rust, in `src/app.rs`:

```rust
Application::configure()
    .with_providers(|providers| {
        providers.add(larabug::laravel::LaraBugServiceProvider);
    })
    .with_config(|config, _| {
        config.section_mut::<larabug::laravel::LaraBugConfig>().cargo_lock = Some(larabug::cargo_lock!());
    })
```

In a plain Rust program:

```rust
let _larabug = larabug::Config::from_env().map(|mut config| {
    config.cargo_lock = Some(larabug::cargo_lock!());
    larabug::init(config)
});
```

`cargo_lock!()` reads the `Cargo.lock` next to your crate's `Cargo.toml`. In a workspace the lockfile is at the workspace's root instead, so give its path relative to the crate, such as `larabug::cargo_lock!("../../Cargo.lock")`. A missing lockfile fails the build. A changed one rebuilds the crate, so the binary always carries the lockfile it was built with. It grows by the lockfile's size, usually 50 to 200 KB.

## When it is sent

From then on the SDK sends the name, version and source of every package in it:

1. From its own thread, never from a request.
2. Once when the application starts, and once a day while it runs. A small file in the temporary directory remembers when LaraBug last answered for this lockfile, so a command that cron starts every minute sends it once a day too.
3. Only from a release build, and not in the `local` environment. `LB_CVE_ENABLED=true` sends from any build, and `LB_CVE_ENABLED=false` never sends. In a plain Rust program the same choice is `Config::cve_scan`.
4. When LaraBug answers that the lockfile has not changed, that your plan has no CVE scanning, or refuses it (CVE scanning is off for the application), the SDK does not ask again for a day. When it answers that a limit is reached, the SDK pauses as it does for error reports.

## What is sent

Each package goes with its source as `Cargo.lock` writes it. Your own crates, and any other crate read from a path, have none, so LaraBug does not look them up. It only looks up crates from crates.io, and lists the others with where they came from. Credentials in a git or registry URL are removed before anything is sent. Nothing else about your application goes with it.

## Sending them now

To send them right away and see what LaraBug says, for example from a deploy script:

```
laravel larabug:scan
```

It sends the lockfile built into the application. With `--lock path/to/Cargo.lock` it sends that file instead, and without either it sends `Cargo.lock` in the current directory.
