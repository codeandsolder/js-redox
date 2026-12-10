//! Nonblocking pipe capture on Unix.

use super::{
    CHECK_INTERVAL, ChildGuard, CommandRunError, READ_CHUNK, append_output, collect_snapshot,
};
use crate::WorkBudget;
use rustix::{
    event::{PollFd, PollFlags, Timespec, poll},
    io::{Errno, ioctl_fionbio, ioctl_fionread},
};
use std::{
    fs::File,
    io::{self, Read},
    os::{fd::OwnedFd, unix::process::CommandExt},
    process::{Command, Output, Stdio},
};

struct PipeCapture {
    reader: Option<File>,
    bytes: Vec<u8>,
}

impl PipeCapture {
    fn new(reader: impl Into<OwnedFd>) -> io::Result<Self> {
        let reader = File::from(reader.into());
        ioctl_fionbio(&reader, true)?;
        Ok(Self {
            reader: Some(reader),
            bytes: Vec::new(),
        })
    }

    /// Read at most one chunk so the other pipe and the budget get a turn.
    fn read_chunk(&mut self) -> io::Result<bool> {
        let Some(reader) = self.reader.as_mut() else {
            return Ok(false);
        };
        let mut buffer = [0; READ_CHUNK];
        match reader.read(&mut buffer) {
            Ok(0) => {
                self.reader = None;
                Ok(false)
            }
            Ok(count) => {
                append_output(&mut self.bytes, &buffer[..count])?;
                Ok(true)
            }
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                ) =>
            {
                Ok(false)
            }
            Err(error) => Err(error),
        }
    }

    fn finish(mut self, budget: &WorkBudget) -> Result<Vec<u8>, CommandRunError> {
        if let Some(reader) = self.reader.take() {
            // The direct child has exited, so every byte it wrote is now
            // either already captured or present in the pipe. A fixed snapshot
            // avoids blocking on escaped descendants or their future writes.
            let ready =
                ioctl_fionread(&reader).map_err(|error| CommandRunError::Output(error.into()))?;
            collect_snapshot(reader, ready, &mut self.bytes, budget)?;
        }
        Ok(self.bytes)
    }
}

fn wait_for_output(stdout: &PipeCapture, stderr: &PipeCapture) -> io::Result<()> {
    let timeout = Timespec {
        tv_sec: 0,
        tv_nsec: i64::from(CHECK_INTERVAL.subsec_nanos()),
    };
    let wait = |fds: &mut [PollFd<'_>]| match poll(fds, Some(&timeout)) {
        Ok(_) | Err(Errno::INTR) => Ok(()),
        Err(error) => Err(error.into()),
    };
    match (stdout.reader.as_ref(), stderr.reader.as_ref()) {
        (Some(out), Some(err)) => wait(&mut [
            PollFd::new(out, PollFlags::IN),
            PollFd::new(err, PollFlags::IN),
        ]),
        (Some(pipe), None) | (None, Some(pipe)) => wait(&mut [PollFd::new(pipe, PollFlags::IN)]),
        (None, None) => wait(&mut []),
    }
}

pub(super) fn run(command: &mut Command, budget: &WorkBudget) -> Result<Output, CommandRunError> {
    command
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0);
    let mut child = ChildGuard::new(command.spawn().map_err(CommandRunError::Spawn)?);
    let stdout = child.child.stdout.take().ok_or_else(|| {
        CommandRunError::Output(io::Error::other("child stdout pipe was not created"))
    })?;
    let stderr = child.child.stderr.take().ok_or_else(|| {
        CommandRunError::Output(io::Error::other("child stderr pipe was not created"))
    })?;
    let mut stdout = PipeCapture::new(stdout).map_err(CommandRunError::Output)?;
    let mut stderr = PipeCapture::new(stderr).map_err(CommandRunError::Output)?;

    let status = loop {
        budget.checkpoint().map_err(CommandRunError::Budget)?;
        if let Some(status) = child.try_complete().map_err(CommandRunError::Wait)? {
            break status;
        }
        let out_ready = stdout.read_chunk().map_err(CommandRunError::Output)?;
        let err_ready = stderr.read_chunk().map_err(CommandRunError::Output)?;
        if !out_ready && !err_ready {
            wait_for_output(&stdout, &stderr).map_err(CommandRunError::Output)?;
        }
    };

    Ok(Output {
        status,
        stdout: stdout.finish(budget)?,
        stderr: stderr.finish(budget)?,
    })
}
