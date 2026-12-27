//! How a command or a job run ended. Between done and failed lies incomplete: the work was
//! finished, but something is missing (a session cut short, files that could not be read,
//! records failing their check), so nothing may be deleted on the strength of it.

use std::process::ExitStatus;

/// Exit code of an incomplete command (1: failed; clap exits with 2 on wrong usage).
pub const INCOMPLETE: i32 = 3;

/// What a finished command lacks. Returned as an error once the command's work is done, its
/// report included; `main` prints it last and exits with [`INCOMPLETE`].
#[derive(Debug)]
pub struct Incomplete(pub String);

impl std::fmt::Display for Incomplete {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Incomplete {}

impl Incomplete {
    /// Ok when nothing is missing.
    pub fn unless_empty(missing: Vec<String>) -> anyhow::Result<()> {
        if missing.is_empty() { Ok(()) } else { Err(Incomplete(missing.join("; ")).into()) }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ended {
    Ok,
    Incomplete,
    Failed,
}

impl Ended {
    /// How an `ltoarc` child process ended.
    pub fn of(st: &ExitStatus) -> Ended {
        match st.code() {
            Some(0) => Ended::Ok,
            Some(INCOMPLETE) => Ended::Incomplete,
            _ => Ended::Failed,
        }
    }

    /// As runs are recorded, and as hooks and notifications name it.
    pub fn as_str(self) -> &'static str {
        match self {
            Ended::Ok => "ok",
            Ended::Incomplete => "incomplete",
            Ended::Failed => "failed",
        }
    }
}
