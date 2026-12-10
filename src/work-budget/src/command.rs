//! Budgeted child-process execution and bounded-lifetime output collection.

use super::{BudgetExceeded, WorkBudget};
use std::{
    error::Error,
    fmt,
    io::{self, Read},
    process::{Child, Command, ExitStatus, Output},
};

#[cfg(not(unix))]
mod portable;
#[cfg(unix)]
mod unix;

#[derive(Debug)]
pub enum CommandRunError {
    Spawn(io::Error),
    Wait(io::Error),
    Output(io::Error),
    Budget(BudgetExceeded),
}

impl fmt::Display for CommandRunError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Spawn(error) => write!(formatter, "spawning child process: {error}"),
            Self::Wait(error) => write!(formatter, "waiting for child process: {error}"),
            Self::Output(error) => write!(formatter, "reading child process output: {error}"),
            Self::Budget(error) => error.fmt(formatter),
        }
    }
}

impl Error for CommandRunError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Spawn(error) | Self::Wait(error) | Self::Output(error) => Some(error),
            Self::Budget(error) => Some(error),
        }
    }
}

impl CommandRunError {
    #[must_use = "Inspect the returned budget failure when present"]
    pub const fn budget(&self) -> Option<&BudgetExceeded> {
        match self {
            Self::Budget(error) => Some(error),
            _ => None,
        }
    }

    #[must_use = "Inspect the returned process-spawn error when present"]
    pub const fn spawn_io_error(&self) -> Option<&io::Error> {
        match self {
            Self::Spawn(error) => Some(error),
            _ => None,
        }
    }
}

const CHECK_INTERVAL: std::time::Duration = std::time::Duration::from_millis(10);
const READ_CHUNK: usize = 8192;

/// Owns the child from the instant it is spawned, including pipe setup failures.
struct ChildGuard {
    child: Child,
    reaped: bool,
}

impl ChildGuard {
    const fn new(child: Child) -> Self {
        Self {
            child,
            reaped: false,
        }
    }

    #[cfg(unix)]
    fn kill_group(&self) -> io::Result<()> {
        use rustix::{
            io::Errno,
            process::{kill_process_group, Pid, Signal},
        };

        match kill_process_group(Pid::from_child(&self.child), Signal::KILL) {
            Ok(()) | Err(Errno::SRCH) => Ok(()),
            Err(error) => Err(error.into()),
        }
    }

    #[cfg(all(
        unix,
        not(any(
            target_os = "cygwin",
            target_os = "horizon",
            target_os = "openbsd",
            target_os = "redox",
            target_os = "wasi"
        ))
    ))]
    fn try_complete(&mut self) -> io::Result<Option<ExitStatus>> {
        use rustix::{
            io::Errno,
            process::{waitid, Pid, WaitId, WaitIdOptions},
        };

        // Observe exit without reaping first: the child's PID remains reserved
        // until group cleanup has finished, so it cannot identify a reused group.
        match waitid(
            WaitId::Pid(Pid::from_child(&self.child)),
            WaitIdOptions::EXITED | WaitIdOptions::NOHANG | WaitIdOptions::NOWAIT,
        ) {
            Ok(None) | Err(Errno::INTR) => Ok(None),
            Ok(Some(_)) => {
                self.kill_group()?;
                let status = self.child.wait()?;
                self.reaped = true;
                Ok(Some(status))
            }
            Err(error) => Err(error.into()),
        }
    }

    #[cfg(any(
        not(unix),
        target_os = "cygwin",
        target_os = "horizon",
        target_os = "openbsd",
        target_os = "redox",
        target_os = "wasi"
    ))]
    fn try_complete(&mut self) -> io::Result<Option<ExitStatus>> {
        let status = self.child.try_wait()?;
        self.reaped = status.is_some();
        Ok(status)
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if !self.reaped {
            #[cfg(unix)]
            let _ = self.kill_group();
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

fn append_output(output: &mut Vec<u8>, bytes: &[u8]) -> io::Result<()> {
    output.try_reserve(bytes.len()).map_err(io::Error::other)?;
    output.extend_from_slice(bytes);
    Ok(())
}

/// Read exactly the bytes present when the direct child finished, not future
/// writes from processes that retained an inherited output descriptor.
fn collect_snapshot(
    reader: impl Read,
    length: u64,
    output: &mut Vec<u8>,
    budget: &WorkBudget,
) -> Result<(), CommandRunError> {
    let mut snapshot = reader.take(length);
    let mut buffer = [0; READ_CHUNK];
    while snapshot.limit() != 0 {
        budget.checkpoint().map_err(CommandRunError::Budget)?;
        match snapshot.read(&mut buffer) {
            Ok(0) => {
                return Err(CommandRunError::Output(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "child output ended before its captured length",
                )));
            }
            Ok(count) => {
                append_output(output, &buffer[..count]).map_err(CommandRunError::Output)?;
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(CommandRunError::Output(error)),
        }
    }
    Ok(())
}

/// Run a child process under the same cooperative budget used by in-process
/// analysis, capturing both output streams without waiting for inherited
/// descriptors to close after the direct child exits.
///
/// The direct child is killed and reaped on cancellation or any capture error.
/// Unix commands run in a dedicated process group; cancellation also signals
/// that group, and systems with non-reaping wait support clean it up before
/// reaping a normally exited child. A descendant that changes process groups
/// is outside that containment, but cannot delay output collection. Budget
/// checkpoints are interleaved with output reads and process-wait intervals.
///
/// # Errors
/// Returns an error on spawn, wait, output collection, or budget failure.
pub fn run_command(command: &mut Command, budget: &WorkBudget) -> Result<Output, CommandRunError> {
    budget.checkpoint().map_err(CommandRunError::Budget)?;
    #[cfg(unix)]
    let output = unix::run(command, budget)?;
    #[cfg(not(unix))]
    let output = portable::run(command, budget)?;
    budget.checkpoint().map_err(CommandRunError::Budget)?;
    Ok(output)
}
