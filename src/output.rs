//! Output paths for the writers that bypass the job executor.

use std::fs::File;
use std::io::Write;
use std::path::Path;

use oxideav_core::Result;
use oxideav_pipeline::sinks::{StagedOutput, check_output_path};

/// Protect a concrete output, including expanded page or frame templates.
pub(crate) fn check(input: &str, output: &str) -> Result<()> {
    check_output_path(input, Path::new(output))
}

pub(crate) type Pending = StagedOutput;

pub(crate) fn create(path: &str) -> Result<(Pending, File)> {
    StagedOutput::create(Path::new(path))
}

pub(crate) fn write(path: &str, bytes: impl AsRef<[u8]>) -> Result<()> {
    let (stage, mut file) = create(path)?;
    file.write_all(bytes.as_ref())?;
    file.flush()?;
    drop(file);
    stage.commit()
}
