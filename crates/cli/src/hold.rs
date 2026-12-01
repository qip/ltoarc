//! Stopping without losing track of a cartridge.
//!
//! A stop (SIGTERM from the scheduler's Stop, SIGINT from Ctrl-C, SIGHUP) ends the process at
//! once, as it always has, except while a [`Hold`] is alive: between telling the robot to move
//! a cartridge and recording where it went. A cartridge without a barcode is known only by
//! the place the catalog last put it in, so a stop in between would leave it unknown in its
//! new place. While a hold is alive the stop waits; it takes effect when the last hold ends.

use std::sync::atomic::{AtomicI32, AtomicUsize, Ordering};

static HOLDS: AtomicUsize = AtomicUsize::new(0);
static PENDING: AtomicI32 = AtomicI32::new(0);

const SIGNALS: [libc::c_int; 3] = [libc::SIGTERM, libc::SIGINT, libc::SIGHUP];

/// End the process as the signal would have without a handler.
fn die(sig: libc::c_int) {
    // SAFETY: signal and raise are async-signal-safe.
    unsafe {
        libc::signal(sig, libc::SIG_DFL);
        libc::raise(sig);
    }
}

extern "C" fn on_signal(sig: libc::c_int) {
    if HOLDS.load(Ordering::SeqCst) == 0 {
        die(sig);
        return;
    }
    if PENDING.swap(sig, Ordering::SeqCst) == 0 {
        let msg = b"ltoarc: stopping once the cartridge being moved is in place and recorded\n";
        // SAFETY: write is async-signal-safe; the buffer is static.
        unsafe {
            libc::write(2, msg.as_ptr().cast(), msg.len());
        }
    }
}

/// Catch the stop signals, so that holds can defer them. A signal that is ignored (a command
/// started with nohup, or in the background of a script) stays ignored.
pub fn install() {
    for sig in SIGNALS {
        // SAFETY: sigaction with a null new action only reads the current one; the handler
        // touches atomics and calls async-signal-safe functions only.
        unsafe {
            let mut old: libc::sigaction = std::mem::zeroed();
            if libc::sigaction(sig, std::ptr::null(), &mut old) != 0 || old.sa_sigaction == libc::SIG_IGN {
                continue;
            }
            libc::signal(sig, on_signal as extern "C" fn(libc::c_int) as libc::sighandler_t);
        }
    }
}

/// While alive, a stop waits (see the module documentation).
#[must_use = "the hold ends when dropped"]
pub struct Hold(());

impl Hold {
    pub fn new() -> Hold {
        HOLDS.fetch_add(1, Ordering::SeqCst);
        Hold(())
    }
}

impl Drop for Hold {
    fn drop(&mut self) {
        if HOLDS.fetch_sub(1, Ordering::SeqCst) == 1 {
            let sig = PENDING.swap(0, Ordering::SeqCst);
            if sig != 0 {
                crate::note!("stopped (the cartridge is where the catalog says)");
                die(sig);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn holds_nest() {
        let a = Hold::new();
        let b = Hold::new();
        assert_eq!(HOLDS.load(Ordering::SeqCst), 2);
        drop(b);
        assert_eq!(HOLDS.load(Ordering::SeqCst), 1);
        drop(a);
        assert_eq!(HOLDS.load(Ordering::SeqCst), 0);
    }
}
