//! Output paths for the writers that bypass the job executor.

use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};

use oxideav_core::{Error, Result};
use oxideav_source::FileScope;

/// Protect a concrete output, including expanded page or frame templates.
pub(crate) fn check(input: &str, output: &str) -> Result<()> {
    let path = Path::new(output);
    if path.try_exists()?
        && let Ok(source) = FileScope::permissive().resolve(input)
        && same_file::is_same_file(source, path)?
    {
        return Err(Error::invalid(format!(
            "output {output} aliases input {input}"
        )));
    }
    Ok(())
}

pub(crate) struct Pending {
    path: PathBuf,
    part: tempfile::TempPath,
}

impl Pending {
    pub fn create(path: &str) -> Result<(Self, File)> {
        let target = Path::new(path);
        let dir = target
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        let mut builder = tempfile::Builder::new();
        builder.prefix(".oxideav-").suffix(".oxideav-part");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            builder.permissions(fs::Permissions::from_mode(0o666));
        }
        let stage = builder.tempfile_in(dir).map_err(|e| {
            Error::Io(std::io::Error::new(
                e.kind(),
                format!("convert: failed to create {path}: {e}"),
            ))
        })?;
        match fs::symlink_metadata(target) {
            Ok(meta) if !meta.is_file() => {
                return Err(Error::invalid(format!(
                    "convert: {path} is not a regular file"
                )));
            }
            Ok(meta) if meta.permissions().readonly() => {
                return Err(Error::Io(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    format!("convert: {path} is read-only"),
                )));
            }
            Ok(meta) => stage.as_file().set_permissions(meta.permissions())?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        let (file, part) = stage.into_parts();
        Ok((
            Self {
                path: target.to_owned(),
                part,
            },
            file,
        ))
    }

    pub fn commit(self) -> Result<()> {
        self.part.persist(&self.path).map_err(|e| {
            Error::Io(std::io::Error::new(
                e.error.kind(),
                format!(
                    "convert: failed to replace {}: {}",
                    self.path.display(),
                    e.error
                ),
            ))
        })
    }
}

pub(crate) fn write(path: &str, bytes: impl AsRef<[u8]>) -> Result<()> {
    let (stage, mut file) = Pending::create(path)?;
    file.write_all(bytes.as_ref())?;
    file.flush()?;
    drop(file);
    stage.commit()
}
