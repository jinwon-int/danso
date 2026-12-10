//! Reading and replacing a channel's durable record files (#213): one JSON
//! file per conversation, owner-only, never through a symlink, replaced by an
//! atomic rename. Moved out of `telegram/store.rs` so a second adapter does
//! not carry its own copy of this code; error text names the channel through
//! `label`, so what Telegram reports is unchanged.

use anyhow::{Context, Result, ensure};
use std::{
    fs::{self, File, OpenOptions},
    io::Write,
    path::Path,
    sync::atomic::{AtomicU64, Ordering},
};

/// Open a conversation record for reading, or `None` when there is none.
/// Refuses anything but an owner-only (0600), singly linked regular file,
/// and never follows a symlink.
pub(crate) fn open(path: &Path, label: &'static str) -> Result<Option<File>> {
    match fs::symlink_metadata(path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
        Ok(metadata) => {
            ensure!(
                metadata.is_file(),
                "{label} conversation record must be a regular file"
            );
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                ensure!(
                    metadata.uid() == unsafe { libc::geteuid() },
                    "{label} conversation record must be owned by the current user"
                );
                ensure!(
                    metadata.nlink() == 1,
                    "{label} conversation record must not have hard links"
                );
                ensure!(
                    metadata.mode() & 0o777 == 0o600,
                    "{label} conversation record must have mode 0600"
                );
            }
        }
    }
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW);
    }
    Ok(Some(options.open(path)?))
}

/// Replace a record atomically: an owner-only temporary file in the same
/// directory, synced, renamed over the record, then the directory synced.
pub(crate) fn write(path: &Path, payload: &[u8], label: &'static str) -> Result<()> {
    if let Ok(metadata) = fs::symlink_metadata(path) {
        ensure!(
            metadata.is_file(),
            "{label} conversation record must be a regular file"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            ensure!(
                metadata.nlink() == 1,
                "{label} conversation record has hard links"
            );
            ensure!(
                metadata.uid() == unsafe { libc::geteuid() },
                "{label} conversation record has the wrong owner"
            );
            ensure!(
                metadata.mode() & 0o777 == 0o600,
                "{label} conversation record must have mode 0600"
            );
        }
    }
    let dir = path
        .parent()
        .with_context(|| format!("{label} conversation record has no parent"))?;
    static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);
    let unique = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let name = path
        .file_name()
        .with_context(|| format!("missing {label} record name"))?
        .to_string_lossy();
    let temp = dir.join(format!(".{name}.tmp-{}-{unique}", std::process::id()));
    let result = (|| {
        let mut options = OpenOptions::new();
        options.read(true).write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
        }
        let mut file = options.open(&temp)?;
        file.write_all(payload)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&temp, path)?;
        File::open(dir)?.sync_all()?;
        Ok::<(), anyhow::Error>(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result
}
