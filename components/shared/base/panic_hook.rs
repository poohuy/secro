/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Thread-local suppression for embedder panic hooks that otherwise abort on
//! every panic, including panics caught with `catch_unwind`.

use std::cell::Cell;

thread_local! {
    static SUPPRESS_ABORT_IN_PANIC_HOOK: Cell<bool> = const { Cell::new(false) };
}

/// Returns `true` if the embedder's custom panic hook should *not* treat the
/// current panic as a fatal engine error.
pub fn should_panic_hook_suppress_termination() -> bool {
    SUPPRESS_ABORT_IN_PANIC_HOOK.get()
}

/// Restores the previous suppression state when dropped, allowing nested
/// guarded regions to coexist safely.
pub struct PanicHookSuppressionGuard {
    previous: bool,
}

impl PanicHookSuppressionGuard {
    pub fn new() -> Self {
        let previous = SUPPRESS_ABORT_IN_PANIC_HOOK.replace(true);
        Self { previous }
    }
}

impl Default for PanicHookSuppressionGuard {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for PanicHookSuppressionGuard {
    fn drop(&mut self) {
        SUPPRESS_ABORT_IN_PANIC_HOOK.set(self.previous);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn suppression_guard_restores_previous_state() {
        assert!(!should_panic_hook_suppress_termination());
        {
            let _outer = PanicHookSuppressionGuard::new();
            assert!(should_panic_hook_suppress_termination());
            {
                let _inner = PanicHookSuppressionGuard::new();
                assert!(should_panic_hook_suppress_termination());
            }
            assert!(should_panic_hook_suppress_termination());
        }
        assert!(!should_panic_hook_suppress_termination());
    }
}
