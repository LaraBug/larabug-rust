//! The panic hook.
//!
//! Rust calls the panic hook on the panicking thread, before the stack
//! unwinds, which makes it the one place where the stack trace still shows
//! where the panic happened. The SDK's hook reports the panic and then calls
//! the hook that was installed before it, so whatever that hook did (by
//! default, printing the panic) still happens.

use std::panic::PanicHookInfo;

/// Installs the SDK's hook in front of the current one.
pub(crate) fn install() {
    chain(crate::client::report_panic);
}

/// Installs `on_panic` as the panic hook, followed by the hook that was
/// installed before it.
pub(crate) fn chain(on_panic: impl Fn(&PanicHookInfo<'_>) + Send + Sync + 'static) {
    let previous = std::panic::take_hook();

    std::panic::set_hook(Box::new(move |info| {
        on_panic(info);
        previous(info);
    }));
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use super::*;

    thread_local! {
        /// What the hooks saw on this thread, in order. Thread local, so the
        /// tests that run beside this one on other threads do not mix in.
        static SEEN: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
    }

    fn saw(what: String) {
        SEEN.with(|seen| seen.borrow_mut().push(what));
    }

    #[test]
    fn runs_before_the_previous_hook_and_still_calls_it() {
        // The hook the application had, such as the default one that prints.
        std::panic::set_hook(Box::new(|info| {
            saw(format!(
                "previous: {}",
                info.payload()
                    .downcast_ref::<&str>()
                    .copied()
                    .unwrap_or_default()
            ));
        }));

        chain(|info| {
            let location = info
                .location()
                .map(|location| location.file().to_string())
                .unwrap_or_default();
            saw(format!(
                "larabug: {} at {location}",
                info.payload()
                    .downcast_ref::<&str>()
                    .copied()
                    .unwrap_or_default()
            ));
        });

        let _ = std::panic::catch_unwind(|| panic!("the disk is full"));

        let seen = SEEN.with(|seen| seen.borrow().clone());
        assert_eq!(
            seen,
            vec![
                "larabug: the disk is full at src/panic.rs".to_string(),
                "previous: the disk is full".to_string(),
            ]
        );
    }
}
