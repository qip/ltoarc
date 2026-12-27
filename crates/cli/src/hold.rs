//! Stopping without losing track of a cartridge.
//!
//! A stop (SIGTERM from the scheduler's Stop, SIGINT from Ctrl-C, SIGHUP) ends the process at
//! once, as it always has, except while a [`Hold`] is alive: between telling the robot to move
//! a cartridge and recording where it went. A cartridge without a barcode is known only by
//! the place the catalog last put it in, so a stop in between would leave it unknown in its
//! new place. While a hold is alive the stop waits; it takes effect when the last hold ends.
//!
//! A job being run ([`job`]) is held as a whole: a stop ends its step, which gets the signal
//! too, then the job runs its post hooks and records its end. They undo what its pre hooks did
//! (a snapshot destroyed, a filesystem unmounted). A second stop ends a hook that hangs.

use std::sync::atomic::{AtomicBool, AtomicI32, AtomicUsize, Ordering};

static HOLDS: AtomicUsize = AtomicUsize::new(0);
static PENDING: AtomicI32 = AtomicI32::new(0);
/// What is held is a job.
static JOB: AtomicBool = AtomicBool::new(false);
/// The process group of the post hook running, which gets no signal meant for the job's.
static HOOK: AtomicI32 = AtomicI32::new(0);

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
    if PENDING.swap(sig, Ordering::SeqCst) != 0 {
        let hook = HOOK.load(Ordering::SeqCst);
        if hook > 0 {
            // SAFETY: kill is async-signal-safe; the group is the hook's own.
            unsafe {
                libc::kill(-hook, sig);
            }
        }
    } else {
        let msg: &[u8] = if JOB.load(Ordering::SeqCst) {
            b"ltoarc: stopping; the job's post hooks still run (stop again to end one that hangs)\n"
        } else {
            b"ltoarc: stopping once the cartridge being moved is in place and recorded\n"
        };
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
                if !JOB.load(Ordering::SeqCst) {
                    crate::note!("stopped (the cartridge is where the catalog says)");
                }
                die(sig);
            }
        }
    }
}

/// Hold a job from its first hook to its last. [`stopping`] tells that it is to end.
pub fn job() -> Hold {
    JOB.store(true, Ordering::SeqCst);
    Hold::new()
}

/// Whether a stop is waiting for the last hold to end.
pub fn stopping() -> bool {
    PENDING.load(Ordering::SeqCst) != 0
}

/// Run `cmd`, a post hook, to its end in a process group of its own.
pub fn run_hook(cmd: &mut std::process::Command) -> std::io::Result<std::process::ExitStatus> {
    use std::os::unix::process::CommandExt;
    let mut child = cmd.process_group(0).stdin(std::process::Stdio::null()).spawn()?;
    HOOK.store(child.id() as i32, Ordering::SeqCst);
    let st = child.wait();
    HOOK.store(0, Ordering::SeqCst);
    st
}

/// Taken by the tests that hold, since the count is the process's.
#[cfg(test)]
pub static ONE_AT_A_TIME: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn holds_nest() {
        let _one = ONE_AT_A_TIME.lock();
        let a = Hold::new();
        let b = Hold::new();
        assert_eq!(HOLDS.load(Ordering::SeqCst), 2);
        drop(b);
        assert_eq!(HOLDS.load(Ordering::SeqCst), 1);
        drop(a);
        assert_eq!(HOLDS.load(Ordering::SeqCst), 0);
    }
}
