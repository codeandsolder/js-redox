//! File-backed output capture on platforms without Unix nonblocking pipes.

use super::{collect_snapshot, ChildGuard, CommandRunError, CHECK_INTERVAL};
use crate::WorkBudget;
use std::{
    process::{Command, Output, Stdio},
    thread,
};
use tempfile::NamedTempFile;

fn finish(file: NamedTempFile, budget: &WorkBudget) -> Result<Vec<u8>, CommandRunError> {
    let length = file
        .as_file()
        .metadata()
        .map_err(CommandRunError::Output)?
        .len();
    let mut bytes = Vec::new();
    collect_snapshot(file.as_file(), length, &mut bytes, budget)?;
    Ok(bytes)
}

pub(super) fn run(command: &mut Command, budget: &WorkBudget) -> Result<Output, CommandRunError> {
    // Separate file handles keep the parent's read cursor independent of the
    // child's write cursor. The temporary files are removed by their owners.
    let stdout = NamedTempFile::new().map_err(CommandRunError::Output)?;
    let stderr = NamedTempFile::new().map_err(CommandRunError::Output)?;
    let stdout_writer = stdout.reopen().map_err(CommandRunError::Output)?;
    let stderr_writer = stderr.reopen().map_err(CommandRunError::Output)?;
    command
        .stdout(Stdio::from(stdout_writer))
        .stderr(Stdio::from(stderr_writer));
    let spawned = command.spawn();
    // Do not keep a writer owned by the reusable Command, even on spawn failure.
    command.stdout(Stdio::inherit()).stderr(Stdio::inherit());
    let mut child = ChildGuard::new(spawned.map_err(CommandRunError::Spawn)?);
    let status = loop {
        budget.checkpoint().map_err(CommandRunError::Budget)?;
        if let Some(status) = child.try_complete().map_err(CommandRunError::Wait)? {
            break status;
        }
        thread::sleep(CHECK_INTERVAL);
    };
    Ok(Output {
        status,
        stdout: finish(stdout, budget)?,
        stderr: finish(stderr, budget)?,
    })
}
