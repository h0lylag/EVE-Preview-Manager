//! Configuration Backup Manager
//!
//! Handles creation, restoration, and management of configuration backups.
//! Backups are stored as .tar.gz archives in a 'backups' subdirectory.

use std::ffi::OsStr;
use std::fs;
use std::io::{BufRead, BufReader, Read};
use std::path::{Component, Path, PathBuf};
use std::time::SystemTime;

use anyhow::{Context, Result};
use flate2::Compression;
use flate2::bufread::GzDecoder;
use flate2::write::GzEncoder;
use jiff::ZonedDateTime;
use tracing::{debug, error, info};

use crate::config::profile::Config;

// Config files are normally small; cap the restored payload allocation.
const MAX_RESTORE_CONFIG_BYTES: u64 = 16 * 1024 * 1024;
// Tar archives may include zero padding after their end marker. Bound how much
// padding is consumed while still reading through the gzip integrity footer.
const MAX_RESTORE_TAR_PADDING_BYTES: usize = 1024 * 1024;
const RESTORE_READ_BUFFER_BYTES: usize = 8 * 1024;

/// Represents a backup file
#[derive(Debug, Clone)]
pub struct BackupEntry {
    pub filename: String,
    pub path: PathBuf,
    pub timestamp: SystemTime,
    pub is_manual: bool,
}

pub struct BackupManager;

impl BackupManager {
    /// Get the path to the backup directory
    fn backup_dir(config_path: Option<&Path>) -> PathBuf {
        let mut path = config_path
            .map(|p| p.to_path_buf())
            .unwrap_or_else(Config::path);
        path.pop(); // Remove filename
        path.push(crate::common::constants::config::backup::SUBDIR);
        path
    }

    /// Create a new backup containing one canonical `config.json` entry.
    ///
    /// The archive gets its name only once it is complete and on disk. An existing
    /// archive is never overwritten.
    pub fn create_backup(is_manual: bool, config_path_override: Option<&Path>) -> Result<PathBuf> {
        let config_file_path = config_path_override
            .map(|p| p.to_path_buf())
            .unwrap_or_else(Config::path);

        let backup_dir = Self::backup_dir(config_path_override);
        fs::create_dir_all(&backup_dir).context("Failed to create backup directory")?;

        // Generate filename: [auto|manual]_backup_YYYYMMDD_HHMMSS.tar.gz
        let now = ZonedDateTime::try_from(SystemTime::now())
            .context("Failed to determine backup timestamp")?;

        let prefix = if is_manual {
            "manual_backup"
        } else {
            "auto_backup"
        };
        let filename = format!("{prefix}_{}.tar.gz", now.strftime("%Y%m%d_%H%M%S"));
        let backup_path = backup_dir.join(&filename);

        let mut config_file = fs::File::open(&config_file_path).with_context(|| {
            format!(
                "Failed to open config file for backup: {}",
                config_file_path.display()
            )
        })?;
        let config_metadata = config_file
            .metadata()
            .context("Failed to read config file metadata for backup")?;
        if !config_metadata.is_file() {
            anyhow::bail!(
                "Config path is not a regular file: {}",
                config_file_path.display()
            );
        }

        Self::publish_new_file(&backup_path, |tar_gz| {
            let enc = GzEncoder::new(tar_gz, Compression::default());
            let mut tar = tar::Builder::new(enc);

            // The restore path intentionally accepts only this canonical entry.
            tar.append_file(crate::common::constants::config::FILENAME, &mut config_file)
                .context("Failed to add config file to archive")?;

            let enc = tar
                .into_inner()
                .context("Failed to finish backup archive")?;
            enc.finish()
                .context("Failed to finish backup compression")?;
            Ok(())
        })?;

        info!(path = ?backup_path, "Created backup");
        Ok(backup_path)
    }

    /// Let `write` fill a temporary file, then give it the name `path`, which must not exist.
    /// A failure removes the temporary file. A killed process can leave it behind, but its
    /// name keeps it out of the backup list.
    fn publish_new_file(
        path: &Path,
        write: impl FnOnce(&mut fs::File) -> Result<()>,
    ) -> Result<()> {
        let dir = path.parent().context("Backup path has no directory")?;
        let mut temp = tempfile::Builder::new()
            .prefix(".backup-")
            .suffix(".partial")
            .tempfile_in(dir)
            .context("Failed to create backup file")?;
        write(temp.as_file_mut())?;
        temp.as_file()
            .sync_all()
            .context("Failed to sync backup file")?;
        temp.persist_noclobber(path)
            .map_err(|error| error.error)
            .context("Failed to name the finished backup file")?;
        fs::File::open(dir)
            .and_then(|dir| dir.sync_all())
            .context("Failed to sync backup directory")
    }

    /// List regular `.tar.gz` backup candidates, sorted newest first.
    ///
    /// Symlinks and other non-regular file types are excluded. Only generated
    /// `auto_backup_` names participate in automatic pruning.
    pub fn list_backups(config_path_override: Option<&Path>) -> Result<Vec<BackupEntry>> {
        let backup_dir = Self::backup_dir(config_path_override);
        if !backup_dir.exists() {
            return Ok(Vec::new());
        }

        let mut backups = Vec::new();

        for entry in fs::read_dir(backup_dir)? {
            let entry = entry?;
            if !entry.file_type()?.is_file() {
                continue;
            }

            let Ok(filename) = entry.file_name().into_string() else {
                continue;
            };
            if !filename.ends_with(".tar.gz") {
                continue;
            }
            // Only application-generated auto backups participate in pruning;
            // manually copied or renamed archives are retained like manual backups.
            let is_manual = !filename.starts_with("auto_backup_");

            let metadata = entry.metadata()?;
            let timestamp = metadata.modified().unwrap_or(SystemTime::now());
            backups.push(BackupEntry {
                filename,
                path: entry.path(),
                timestamp,
                is_manual,
            });
        }

        backups.sort_by_key(|backup| std::cmp::Reverse(backup.timestamp));

        Ok(backups)
    }

    /// Restore `config.json` from a listed, strictly validated backup archive.
    pub fn restore_backup(filename: &str, config_path_override: Option<&Path>) -> Result<()> {
        let backup_path = Self::backup_path_for_existing_backup(filename, config_path_override)?;
        let config_contents = Self::read_config_from_backup(&backup_path)?;

        let config_file_path = config_path_override
            .map(|p| p.to_path_buf())
            .unwrap_or_else(Config::path);

        crate::config::write_atomically(&config_file_path, &config_contents)
            .with_context(|| format!("Failed to restore config to {:?}", config_file_path))?;

        info!(filename, "Restored backup");
        Ok(())
    }

    fn backup_path_for_existing_backup(
        filename: &str,
        config_path_override: Option<&Path>,
    ) -> Result<PathBuf> {
        Self::validate_backup_filename(filename)?;

        let backups = Self::list_backups(config_path_override).context("Failed to list backups")?;
        backups
            .into_iter()
            .find(|backup| backup.filename == filename)
            .map(|backup| backup.path)
            .ok_or_else(|| anyhow::anyhow!("Backup file not found: {}", filename))
    }

    fn validate_backup_filename(filename: &str) -> Result<()> {
        if filename.is_empty() || filename.contains('/') || filename.contains('\\') {
            return Err(anyhow::anyhow!("Invalid backup filename: {}", filename));
        }

        let mut components = Path::new(filename).components();
        match (components.next(), components.next()) {
            (Some(Component::Normal(_)), None) => Ok(()),
            _ => Err(anyhow::anyhow!("Invalid backup filename: {}", filename)),
        }
    }

    fn read_config_from_backup(backup_path: &Path) -> Result<Vec<u8>> {
        let tar_gz = fs::File::open(backup_path).context("Failed to open backup file")?;
        let dec = GzDecoder::new(BufReader::new(tar_gz));
        let mut archive = tar::Archive::new(dec);

        let mut config_contents = None;
        // Raw iteration exposes PAX/GNU metadata entries instead of buffering their
        // payloads internally. Backups created by this application do not need
        // extensions, so reject them before their payloads are read.
        for entry in archive
            .entries()
            .context("Failed to read backup archive")?
            .raw(true)
        {
            let entry = entry.context("Failed to read backup archive entry")?;
            let entry_path = entry
                .path()
                .context("Failed to read backup archive entry path")?
                .into_owned();
            let entry_path_bytes = entry.path_bytes().into_owned();
            Self::validate_restore_entry_path(&entry_path, &entry_path_bytes)?;

            let entry_type = entry.header().entry_type();
            if !entry_type.is_file() {
                return Err(anyhow::anyhow!(
                    "Backup archive contains non-file entry: {}",
                    entry_path.display()
                ));
            }

            if config_contents.is_some() {
                return Err(anyhow::anyhow!(
                    "Backup archive contains duplicate {} entry",
                    crate::common::constants::config::FILENAME
                ));
            }

            // In raw mode this is the size of the current physical entry; metadata
            // extension entries have already been rejected as separate entries.
            let size = entry.size();
            if size > MAX_RESTORE_CONFIG_BYTES {
                return Err(anyhow::anyhow!(
                    "Backup config is too large to restore: {} bytes",
                    size
                ));
            }

            let capacity = usize::try_from(size).context("Backup config size is unsupported")?;
            let mut contents = Vec::with_capacity(capacity);
            entry
                .take(MAX_RESTORE_CONFIG_BYTES + 1)
                .read_to_end(&mut contents)
                .context("Failed to read backup config")?;
            if contents.len() != capacity {
                return Err(anyhow::anyhow!(
                    "Backup config size does not match archive metadata"
                ));
            }
            config_contents = Some(contents);
        }

        // Tar iteration stops at its first zero header block. Read the bounded
        // remaining padding to force gzip checksum and length validation.
        let mut decoder = archive.into_inner();
        let mut buffer = [0_u8; RESTORE_READ_BUFFER_BYTES];
        let mut trailing_bytes = 0;
        loop {
            // Permit one sentinel byte beyond the limit so exact-limit input
            // still performs the EOF read that validates the gzip footer.
            let remaining_with_sentinel = MAX_RESTORE_TAR_PADDING_BYTES - trailing_bytes + 1;
            let read_limit = buffer.len().min(remaining_with_sentinel);
            let bytes_read = decoder
                .read(&mut buffer[..read_limit])
                .context("Failed to verify backup gzip integrity")?;
            if bytes_read == 0 {
                break;
            }

            trailing_bytes += bytes_read;
            if trailing_bytes > MAX_RESTORE_TAR_PADDING_BYTES {
                return Err(anyhow::anyhow!(
                    "Backup archive contains excessive trailing padding"
                ));
            }
            if buffer[..bytes_read].iter().any(|byte| *byte != 0) {
                return Err(anyhow::anyhow!(
                    "Backup archive contains data after its end marker"
                ));
            }
        }

        let mut compressed_input = decoder.into_inner();
        if !compressed_input
            .fill_buf()
            .context("Failed to verify end of backup file")?
            .is_empty()
        {
            return Err(anyhow::anyhow!(
                "Backup file contains data after its gzip stream"
            ));
        }

        let config_contents = config_contents.ok_or_else(|| {
            anyhow::anyhow!(
                "Backup archive does not contain {}",
                crate::common::constants::config::FILENAME
            )
        })?;

        let restored_config: Config = serde_json::from_slice(&config_contents)
            .context("Backup archive contains an invalid configuration")?;
        if restored_config.profiles.is_empty() {
            return Err(anyhow::anyhow!(
                "Backup configuration does not contain any profiles"
            ));
        }

        Ok(config_contents)
    }

    fn validate_restore_entry_path(path: &Path, path_bytes: &[u8]) -> Result<()> {
        // Require the literal archive name; variants like "./config.json" stay invalid.
        if path_bytes != crate::common::constants::config::FILENAME.as_bytes() {
            return Err(anyhow::anyhow!(
                "Backup archive contains unexpected entry: {}",
                path.display()
            ));
        }

        if path.is_absolute() {
            return Err(anyhow::anyhow!(
                "Backup archive contains absolute entry: {}",
                path.display()
            ));
        }

        let mut components = path.components();
        match (components.next(), components.next()) {
            (Some(Component::Normal(name)), None)
                if name == OsStr::new(crate::common::constants::config::FILENAME) =>
            {
                Ok(())
            }
            _ => Err(anyhow::anyhow!(
                "Backup archive contains unsafe entry: {}",
                path.display()
            )),
        }
    }

    /// Delete a regular `.tar.gz` file returned by [`Self::list_backups`].
    pub fn delete_backup(filename: &str, config_path_override: Option<&Path>) -> Result<()> {
        let backup_path = Self::backup_path_for_existing_backup(filename, config_path_override)?;
        fs::remove_file(&backup_path)
            .with_context(|| format!("Failed to delete backup file: {}", filename))?;
        info!(filename, "Deleted backup");
        Ok(())
    }

    /// Whether [`Self::restore_backup`] would accept the archive. Versions that wrote archives under their final name
    /// could leave incomplete ones behind.
    fn is_restorable(backup: &BackupEntry) -> bool {
        Self::validate_backup_filename(&backup.filename).is_ok()
            && Self::read_config_from_backup(&backup.path).is_ok()
    }

    /// Prune old backups based on retention count
    /// Only affects auto-backups (not manual ones)
    ///
    /// If none of the newest `retention_count` archives would restore, the newest one that
    /// would is kept as well.
    pub fn prune_backups(retention_count: u32, config_path_override: Option<&Path>) -> Result<()> {
        let backups = Self::list_backups(config_path_override)?;

        let auto_backups: Vec<&BackupEntry> = backups.iter().filter(|b| !b.is_manual).collect();

        if auto_backups.len() > retention_count as usize {
            let (kept, to_remove) = auto_backups.split_at(retention_count as usize);
            let spared = if kept.is_empty() || kept.iter().any(|b| Self::is_restorable(b)) {
                None
            } else {
                let newest = to_remove.iter().find(|b| Self::is_restorable(b));
                newest.map(|backup| &backup.path)
            };
            for backup in to_remove {
                if spared == Some(&backup.path) {
                    debug!("Keeping {:?}: no newer backup is complete", backup.filename);
                    continue;
                }
                if let Err(e) = fs::remove_file(&backup.path) {
                    error!("Failed to prune backup {:?}: {}", backup.path, e);
                } else {
                    info!("Pruned old backup: {:?}", backup.filename);
                }
            }
        }
        Ok(())
    }

    /// Check if an automatic backup should run
    pub fn should_run_auto_backup(interval_days: u32, config_path_override: Option<&Path>) -> bool {
        if interval_days == 0 {
            return false;
        }

        let backups = match Self::list_backups(config_path_override) {
            Ok(b) => b,
            // Prefer attempting a backup when retention state cannot be read.
            Err(_) => return true,
        };

        let newest_auto = backups
            .iter()
            .find(|backup| !backup.is_manual && Self::is_restorable(backup));

        match newest_auto {
            Some(backup) => {
                let now = SystemTime::now();
                match now.duration_since(backup.timestamp) {
                    Ok(duration) => {
                        let days_since = duration.as_secs() / 86400;
                        days_since >= interval_days as u64
                    }
                    // A future timestamp should not suppress backups indefinitely.
                    Err(_) => true,
                }
            }
            None => true,
        }
    }
}

#[cfg(test)]
mod tests;
