use llc_babel_core::domain::HostMapping;
use llc_babel_core::hosts_document::{HostsDocument, HostsDocumentError};
use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use windows::Win32::Storage::FileSystem::{REPLACEFILE_IGNORE_MERGE_ERRORS, ReplaceFileW};
use windows::core::PCWSTR;

static TEMP_SEQUENCE: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HostsWriteOutcome {
    pub changed: bool,
    pub backup_path: Option<PathBuf>,
}

#[derive(Debug, thiserror::Error)]
pub enum AtomicHostsError {
    #[error("hosts I/O operation failed")]
    Io(#[from] io::Error),
    #[error("hosts document could not be decoded")]
    Document(#[from] HostsDocumentError),
}

#[derive(Clone, Debug)]
pub struct AtomicHostsWriter {
    hosts_path: PathBuf,
    backup_path: PathBuf,
}

impl AtomicHostsWriter {
    #[must_use]
    pub fn new(hosts_path: impl Into<PathBuf>) -> Self {
        let hosts_path = hosts_path.into();
        let mut backup_path = hosts_path.as_os_str().to_os_string();
        backup_path.push(".llcbabel.bak");
        Self {
            hosts_path,
            backup_path: PathBuf::from(backup_path),
        }
    }

    /// Returns the conventional backup path next to the hosts file.
    #[must_use]
    pub fn backup_path(&self) -> &Path {
        &self.backup_path
    }

    #[must_use]
    pub fn is_default_system_hosts(&self) -> bool {
        default_hosts_path().is_some_and(|path| paths_equal(&self.hosts_path, &path))
    }

    /// Atomically applies validated managed mappings and returns backup status.
    ///
    /// # Errors
    ///
    /// Returns an error if reading, decoding, flushing, or replacing hosts fails.
    pub fn update(&self, mappings: &[HostMapping]) -> Result<HostsWriteOutcome, AtomicHostsError> {
        let exists = self.hosts_path.is_file();
        if !exists && mappings.is_empty() {
            return Ok(HostsWriteOutcome {
                changed: false,
                backup_path: None,
            });
        }

        let mut document = if exists {
            HostsDocument::from_bytes(&fs::read(&self.hosts_path)?)?
        } else {
            HostsDocument::empty()
        };
        if !document.rewrite_managed_blocks(mappings) {
            return Ok(HostsWriteOutcome {
                changed: false,
                backup_path: None,
            });
        }

        let temp = self.write_temp(&document.to_bytes())?;
        if exists {
            let backup = self.backup_path.clone();
            remove_if_exists(&backup)?;
            replace_file(&self.hosts_path, temp.path(), Some(&backup))?;
            temp.disarm();
            Ok(HostsWriteOutcome {
                changed: true,
                backup_path: Some(backup),
            })
        } else {
            fs::rename(temp.path(), &self.hosts_path)?;
            temp.disarm();
            Ok(HostsWriteOutcome {
                changed: true,
                backup_path: None,
            })
        }
    }

    /// Atomically restores hosts from the last backup while retaining it.
    ///
    /// # Errors
    ///
    /// Returns an error if the backup is absent or any durable write fails.
    pub fn restore_backup(&self) -> Result<PathBuf, AtomicHostsError> {
        let backup = self.backup_path.clone();
        let bytes = fs::read(&backup)?;
        let temp = self.write_temp(&bytes)?;
        if self.hosts_path.exists() {
            replace_file(&self.hosts_path, temp.path(), None)?;
        } else {
            fs::rename(temp.path(), &self.hosts_path)?;
        }
        temp.disarm();
        Ok(backup)
    }

    fn write_temp(&self, bytes: &[u8]) -> Result<TempFile, io::Error> {
        let directory = self.hosts_path.parent().ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "hosts path has no parent")
        })?;
        let file_name = self
            .hosts_path
            .file_name()
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "hosts path has no name"))?;

        for _ in 0..16 {
            let sequence = TEMP_SEQUENCE.fetch_add(1, Ordering::Relaxed);
            let mut name = OsString::from(".");
            name.push(file_name);
            name.push(format!(".{}.{}.tmp", std::process::id(), sequence));
            let path = directory.join(name);
            match OpenOptions::new().write(true).create_new(true).open(&path) {
                Ok(mut file) => {
                    write_and_sync(&mut file, bytes)?;
                    return Ok(TempFile::new(path));
                }
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(error),
            }
        }
        Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "could not allocate a hosts temporary file",
        ))
    }
}

fn write_and_sync(file: &mut File, bytes: &[u8]) -> Result<(), io::Error> {
    file.write_all(bytes)?;
    file.flush()?;
    file.sync_all()
}

fn replace_file(
    replaced: &Path,
    replacement: &Path,
    backup: Option<&Path>,
) -> Result<(), io::Error> {
    let replaced = wide_path(replaced)?;
    let replacement = wide_path(replacement)?;
    let backup = backup.map(wide_path).transpose()?;
    // SAFETY: all UTF-16 buffers are NUL terminated and remain alive for the
    // call. Paths refer to files in the same directory; Win32 performs the
    // replacement atomically and consumes the replacement path on success.
    unsafe {
        ReplaceFileW(
            PCWSTR(replaced.as_ptr()),
            PCWSTR(replacement.as_ptr()),
            backup
                .as_ref()
                .map_or_else(PCWSTR::null, |path| PCWSTR(path.as_ptr())),
            REPLACEFILE_IGNORE_MERGE_ERRORS,
            None,
            None,
        )
        .map_err(io::Error::other)
    }
}

fn wide_path(path: &Path) -> Result<Vec<u16>, io::Error> {
    let mut wide = path.as_os_str().encode_wide().collect::<Vec<_>>();
    if wide.contains(&0) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "path contains an embedded NUL",
        ));
    }
    wide.push(0);
    Ok(wide)
}

fn remove_if_exists(path: &Path) -> Result<(), io::Error> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

fn paths_equal(left: &Path, right: &Path) -> bool {
    left.as_os_str()
        .to_string_lossy()
        .eq_ignore_ascii_case(&right.as_os_str().to_string_lossy())
}

#[must_use]
pub fn default_hosts_path() -> Option<PathBuf> {
    std::env::var_os("SystemRoot")
        .map(PathBuf::from)
        .map(|root| {
            root.join("System32")
                .join("drivers")
                .join("etc")
                .join("hosts")
        })
}

struct TempFile {
    path: PathBuf,
    armed: std::cell::Cell<bool>,
}

impl TempFile {
    fn new(path: PathBuf) -> Self {
        Self {
            path,
            armed: std::cell::Cell::new(true),
        }
    }

    fn path(&self) -> &Path {
        &self.path
    }

    fn disarm(&self) {
        self.armed.set(false);
    }
}

impl Drop for TempFile {
    fn drop(&mut self) {
        if self.armed.get() {
            let _ = fs::remove_file(&self.path);
        }
    }
}
