use super::*;
use std::io::{Cursor, Read, Seek, Write};
use std::path::{Path, PathBuf};

const TAR_BLOCK_BYTES: usize = 512;

fn setup_config(contents: &[u8]) -> (tempfile::TempDir, PathBuf) {
    let temp_dir = tempfile::tempdir().unwrap();
    let app_dir = temp_dir.path().join("eve-preview-manager");
    fs::create_dir_all(&app_dir).unwrap();

    let config_path = app_dir.join(crate::common::constants::config::FILENAME);
    fs::write(&config_path, contents).unwrap();

    (temp_dir, config_path)
}

fn write_backup_archive(config_path: &Path, filename: &str, entries: &[(&str, &[u8])]) -> PathBuf {
    let backup_dir = BackupManager::backup_dir(Some(config_path));
    fs::create_dir_all(&backup_dir).unwrap();
    let backup_path = backup_dir.join(filename);

    let tar_gz = fs::File::create(&backup_path).unwrap();
    let enc = GzEncoder::new(tar_gz, Compression::default());
    let mut tar = tar::Builder::new(enc);

    for (path, contents) in entries {
        let mut header = tar::Header::new_gnu();
        header.set_path(path).unwrap();
        header.set_size(contents.len() as u64);
        header.set_cksum();
        let mut contents = Cursor::new(*contents);
        tar.append(&header, &mut contents).unwrap();
    }

    let enc = tar.into_inner().unwrap();
    enc.finish().unwrap();
    backup_path
}

fn write_raw_path_backup_archive(
    config_path: &Path,
    filename: &str,
    entry_path: &[u8],
    contents: &[u8],
) -> PathBuf {
    let backup_dir = BackupManager::backup_dir(Some(config_path));
    fs::create_dir_all(&backup_dir).unwrap();
    let backup_path = backup_dir.join(filename);

    let tar_gz = fs::File::create(&backup_path).unwrap();
    let enc = GzEncoder::new(tar_gz, Compression::default());
    let mut tar = tar::Builder::new(enc);
    let mut header = tar::Header::new_gnu();

    header.set_entry_type(tar::EntryType::Regular);
    header.as_gnu_mut().unwrap().name[..entry_path.len()].copy_from_slice(entry_path);
    header.set_size(contents.len() as u64);
    header.set_cksum();

    let mut contents = Cursor::new(contents);
    tar.append(&header, &mut contents).unwrap();
    let enc = tar.into_inner().unwrap();
    enc.finish().unwrap();

    backup_path
}

fn write_link_backup_archive(config_path: &Path, filename: &str) -> PathBuf {
    let backup_dir = BackupManager::backup_dir(Some(config_path));
    fs::create_dir_all(&backup_dir).unwrap();
    let backup_path = backup_dir.join(filename);

    let tar_gz = fs::File::create(&backup_path).unwrap();
    let enc = GzEncoder::new(tar_gz, Compression::default());
    let mut tar = tar::Builder::new(enc);
    let mut header = tar::Header::new_gnu();

    header.set_entry_type(tar::EntryType::Symlink);
    header.set_size(0);
    tar.append_link(
        &mut header,
        crate::common::constants::config::FILENAME,
        "/tmp/evil-config.json",
    )
    .unwrap();
    let enc = tar.into_inner().unwrap();
    enc.finish().unwrap();

    backup_path
}

fn append_raw_tar_entry<W: Write, R: Read>(
    writer: &mut W,
    path: &str,
    entry_type: tar::EntryType,
    size: u64,
    mut contents: R,
) -> std::io::Result<()> {
    let mut header = tar::Header::new_gnu();
    header.set_path(path)?;
    header.set_entry_type(entry_type);
    header.set_size(size);
    header.set_mode(0o600);
    header.set_cksum();
    writer.write_all(header.as_bytes())?;

    let copied = std::io::copy(&mut contents.by_ref().take(size), writer)?;
    if copied != size {
        return Err(std::io::Error::new(
            std::io::ErrorKind::UnexpectedEof,
            "raw tar entry contents are shorter than its header size",
        ));
    }

    write_tar_padding(writer, size)
}

fn write_tar_padding<W: Write>(writer: &mut W, size: u64) -> std::io::Result<()> {
    let remainder = size % TAR_BLOCK_BYTES as u64;
    if remainder == 0 {
        return Ok(());
    }

    let padding = TAR_BLOCK_BYTES as u64 - remainder;
    writer.write_all(&[0; TAR_BLOCK_BYTES][..padding as usize])
}

fn pax_record(key: &str, value: &str) -> Vec<u8> {
    let payload = format!("{}={}\n", key, value);
    let mut length_digits = 1;

    loop {
        let record_length = length_digits + 1 + payload.len();
        let next_length_digits = record_length.to_string().len();
        if next_length_digits == length_digits {
            return format!("{} {}", record_length, payload).into_bytes();
        }
        length_digits = next_length_digits;
    }
}

fn write_pax_size_override_archive(config_path: &Path, filename: &str) -> Result<PathBuf> {
    let backup_dir = BackupManager::backup_dir(Some(config_path));
    fs::create_dir_all(&backup_dir)?;
    let backup_path = backup_dir.join(filename);

    let tar_gz = fs::File::create(&backup_path)?;
    let mut enc = GzEncoder::new(tar_gz, Compression::default());
    let oversized_size = MAX_RESTORE_CONFIG_BYTES + 1;
    let pax_size = pax_record("size", &oversized_size.to_string());

    append_raw_tar_entry(
        &mut enc,
        "PaxHeaders/config.json",
        tar::EntryType::XHeader,
        pax_size.len() as u64,
        Cursor::new(pax_size),
    )?;

    // PAX supplies the effective size for this otherwise zero-sized entry.
    append_raw_tar_entry(
        &mut enc,
        crate::common::constants::config::FILENAME,
        tar::EntryType::Regular,
        0,
        std::io::empty(),
    )?;
    std::io::copy(&mut std::io::repeat(b'x').take(oversized_size), &mut enc)?;
    write_tar_padding(&mut enc, oversized_size)?;
    enc.write_all(&[0; TAR_BLOCK_BYTES * 2])?;
    enc.finish()?;

    Ok(backup_path)
}

fn write_gnu_long_name_archive(config_path: &Path, filename: &str) -> Result<PathBuf> {
    let backup_dir = BackupManager::backup_dir(Some(config_path));
    fs::create_dir_all(&backup_dir)?;
    let backup_path = backup_dir.join(filename);

    let tar_gz = fs::File::create(&backup_path)?;
    let mut enc = GzEncoder::new(tar_gz, Compression::default());
    let long_name = format!("{}\0", crate::common::constants::config::FILENAME);

    append_raw_tar_entry(
        &mut enc,
        "././@LongLink",
        tar::EntryType::GNULongName,
        long_name.len() as u64,
        Cursor::new(long_name),
    )?;
    append_raw_tar_entry(
        &mut enc,
        "ignored-name",
        tar::EntryType::Regular,
        2,
        Cursor::new(b"{}"),
    )?;
    enc.write_all(&[0; TAR_BLOCK_BYTES * 2])?;
    enc.finish()?;

    Ok(backup_path)
}

#[test]
fn test_backup_logic() {
    // Setup temp environment
    let temp_dir = tempfile::tempdir().unwrap();
    let app_dir = temp_dir.path().join("eve-preview-manager");
    fs::create_dir_all(&app_dir).unwrap();

    let config_path = app_dir.join("config.json");
    let mut file = fs::File::create(&config_path).unwrap();
    file.write_all(b"{\"test\": true}").unwrap();

    // 1. Test Creation
    let backup_path = BackupManager::create_backup(false, Some(&config_path)).unwrap();
    assert!(backup_path.exists());
    jiff::civil::DateTime::strptime(
        "auto_backup_%Y%m%d_%H%M%S.tar.gz",
        backup_path.file_name().unwrap().to_str().unwrap(),
    )
    .unwrap();

    // Sleep to ensure unique timestamp
    std::thread::sleep(std::time::Duration::from_millis(1100));

    // Manual backup
    let manual_backup = BackupManager::create_backup(true, Some(&config_path)).unwrap();
    jiff::civil::DateTime::strptime(
        "manual_backup_%Y%m%d_%H%M%S.tar.gz",
        manual_backup.file_name().unwrap().to_str().unwrap(),
    )
    .unwrap();

    // 2. Test Listing
    let list = BackupManager::list_backups(Some(&config_path)).unwrap();
    assert_eq!(list.len(), 2);
    assert!(list[0].timestamp >= list[1].timestamp); // Sorted newest first

    // 3. Test Restoration
    // Modify config first
    {
        let mut f = fs::File::create(&config_path).unwrap();
        f.write_all(b"{\"modified\": true}").unwrap();
    }

    // Delete the modified file to ensure restore recreates it
    fs::remove_file(&config_path).unwrap();

    BackupManager::restore_backup(&list[0].filename, Some(&config_path)).unwrap();
    let content = fs::read_to_string(&config_path).unwrap();
    assert_eq!(content, "{\"test\": true}");
    assert_eq!(fs::read_dir(&app_dir).unwrap().count(), 2);

    // 4. Test Pruning
    // Sleep between creations because backup filenames have one-second resolution.
    std::thread::sleep(std::time::Duration::from_millis(1100));
    for _ in 0..5 {
        BackupManager::create_backup(false, Some(&config_path)).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(1100));
    }
    let list_before = BackupManager::list_backups(Some(&config_path)).unwrap();
    // Total: 2 initial (1 manual, 1 auto) + 5 new auto = 7 total. 6 auto.

    let auto_count = list_before.iter().filter(|b| !b.is_manual).count();
    assert_eq!(auto_count, 6);

    // Retention 3
    BackupManager::prune_backups(3, Some(&config_path)).unwrap();

    let list_after = BackupManager::list_backups(Some(&config_path)).unwrap();
    let auto_after = list_after.iter().filter(|b| !b.is_manual).count();
    assert_eq!(auto_after, 3);

    // Manual backup should still exist
    assert!(list_after.iter().any(|b| b.is_manual));

    // 5. Test Deletion
    let target = &list_after[0].filename;
    BackupManager::delete_backup(target, Some(&config_path)).unwrap();
    let list_final = BackupManager::list_backups(Some(&config_path)).unwrap();
    assert!(!list_final.iter().any(|b| b.filename == *target));
}

#[test]
fn restore_atomically_replaces_existing_config() {
    use std::os::unix::fs::PermissionsExt;

    let old_config = Config::default();
    let old_contents = serde_json::to_vec(&old_config).unwrap();
    let (_temp_dir, config_path) = setup_config(&old_contents);
    fs::set_permissions(&config_path, fs::Permissions::from_mode(0o640)).unwrap();
    let mut old_handle = fs::File::open(&config_path).unwrap();

    let mut restored_config = old_config;
    restored_config.profiles[0].profile_name = "restored".to_string();
    restored_config.global.selected_profile = "restored".to_string();
    let restored_contents = serde_json::to_vec(&restored_config).unwrap();
    let filename = "manual_backup_atomic_restore.tar.gz";
    write_backup_archive(
        &config_path,
        filename,
        &[(
            crate::common::constants::config::FILENAME,
            &restored_contents,
        )],
    );

    BackupManager::restore_backup(filename, Some(&config_path)).unwrap();

    old_handle.rewind().unwrap();
    let mut contents_from_old_handle = Vec::new();
    old_handle
        .read_to_end(&mut contents_from_old_handle)
        .unwrap();
    assert_eq!(contents_from_old_handle, old_contents);

    let loaded = Config::load_from(&config_path).unwrap();
    assert_eq!(loaded.global.selected_profile, "restored");
    assert_eq!(
        fs::metadata(&config_path).unwrap().permissions().mode() & 0o777,
        0o640
    );
    assert_eq!(
        fs::read_dir(config_path.parent().unwrap()).unwrap().count(),
        2
    );
}

#[test]
fn restore_rejects_backup_filename_path_components() {
    let (_temp_dir, config_path) = setup_config(b"{\"original\": true}");

    let err =
        BackupManager::restore_backup("../manual_backup.tar.gz", Some(&config_path)).unwrap_err();

    assert!(err.to_string().contains("Invalid backup filename"));
    assert_eq!(
        fs::read_to_string(&config_path).unwrap(),
        "{\"original\": true}"
    );
}

#[test]
fn delete_rejects_backup_filename_path_components() {
    let (_temp_dir, config_path) = setup_config(b"{\"original\": true}");
    fs::create_dir_all(BackupManager::backup_dir(Some(&config_path))).unwrap();

    let err = BackupManager::delete_backup("../config.json", Some(&config_path)).unwrap_err();

    assert!(err.to_string().contains("Invalid backup filename"));
    assert_eq!(
        fs::read_to_string(&config_path).unwrap(),
        "{\"original\": true}"
    );
}

#[cfg(unix)]
#[test]
fn list_backups_ignores_symlinks() {
    let (_temp_dir, config_path) = setup_config(b"{\"original\": true}");
    let backup_dir = BackupManager::backup_dir(Some(&config_path));
    fs::create_dir_all(&backup_dir).unwrap();
    std::os::unix::fs::symlink(
        &config_path,
        backup_dir.join("manual_backup_symlink.tar.gz"),
    )
    .unwrap();

    let backups = BackupManager::list_backups(Some(&config_path)).unwrap();

    assert!(backups.is_empty());
}

#[test]
fn create_backup_rejects_non_regular_config_without_leaving_archive() {
    let temp_dir = tempfile::tempdir().unwrap();
    let app_dir = temp_dir.path().join("eve-preview-manager");
    fs::create_dir_all(&app_dir).unwrap();
    let config_path = app_dir.join(crate::common::constants::config::FILENAME);
    fs::create_dir(&config_path).unwrap();

    let err = BackupManager::create_backup(true, Some(&config_path))
        .expect_err("a directory cannot be archived as the config file");

    assert!(err.to_string().contains("not a regular file"));
    let backups = BackupManager::list_backups(Some(&config_path)).unwrap();
    assert!(backups.is_empty());
}

/// A process killed while writing leaves only what `write` could see here.
#[test]
fn a_backup_appears_only_once_it_is_complete() {
    let (_temp_dir, config_path) = setup_config(b"{}");
    let backup_dir = BackupManager::backup_dir(Some(&config_path));
    fs::create_dir(&backup_dir).unwrap();
    let path = backup_dir.join("auto_backup_20260101_000000.tar.gz");
    let listed = || {
        BackupManager::list_backups(Some(&config_path))
            .unwrap()
            .len()
    };
    let files = || fs::read_dir(&backup_dir).unwrap().count();

    let error = BackupManager::publish_new_file(&path, |file| {
        file.write_all(b"partial")?;
        assert!(!path.exists());
        assert_eq!((listed(), files()), (0, 1));
        anyhow::bail!("disk full")
    })
    .unwrap_err();
    assert!(error.to_string().contains("disk full"));
    assert_eq!(files(), 0, "a failed write must clean up");

    BackupManager::publish_new_file(&path, |file| Ok(file.write_all(b"first")?)).unwrap();
    // A second backup within the same second keeps the first one.
    assert!(BackupManager::publish_new_file(&path, |file| Ok(file.write_all(b"second")?)).is_err());
    assert_eq!(fs::read(&path).unwrap(), b"first");
    assert_eq!((listed(), files()), (1, 1));
}

#[test]
fn an_incomplete_archive_neither_counts_as_a_backup_nor_displaces_a_good_one() {
    let config = serde_json::to_vec(&Config::default()).unwrap();
    let (_temp_dir, config_path) = setup_config(&config);
    let entries = [("config.json", config.as_slice())];
    let archive = |name: &str, age_in_days: u64, complete: bool| {
        let path = write_backup_archive(&config_path, name, &entries);
        let file = fs::File::options().write(true).open(&path).unwrap();
        if !complete {
            file.set_len(file.metadata().unwrap().len() / 2).unwrap();
        }
        let age = std::time::Duration::from_secs(age_in_days * 86400);
        file.set_modified(SystemTime::now() - age).unwrap();
    };
    let is_due = |days| BackupManager::should_run_auto_backup(days, Some(&config_path));
    let kept_by_pruning = || {
        BackupManager::prune_backups(1, Some(&config_path)).unwrap();
        let backups = BackupManager::list_backups(Some(&config_path)).unwrap();
        let mut names: Vec<_> = backups.into_iter().map(|backup| backup.filename).collect();
        names.sort();
        names
    };
    archive("auto_backup_oldest.tar.gz", 5, true);
    archive("auto_backup_good.tar.gz", 3, true);
    archive("auto_backup_partial.tar.gz", 0, false);
    archive("manual_backup_kept.tar.gz", 9, true);

    assert!(is_due(1) && !is_due(4));
    assert_eq!(
        kept_by_pruning(),
        [
            "auto_backup_good.tar.gz",
            "auto_backup_partial.tar.gz",
            "manual_backup_kept.tar.gz"
        ]
    );
    BackupManager::restore_backup("auto_backup_good.tar.gz", Some(&config_path)).unwrap();

    // The next complete backup takes over, and the leftovers go.
    archive("auto_backup_newest.tar.gz", 0, true);
    assert_eq!(
        kept_by_pruning(),
        ["auto_backup_newest.tar.gz", "manual_backup_kept.tar.gz"]
    );
    assert!(!is_due(1));
}

#[test]
fn restore_rejects_parent_path_archive_entry() {
    let (temp_dir, config_path) = setup_config(b"{\"original\": true}");
    let filename = "manual_backup_parent.tar.gz";
    write_raw_path_backup_archive(
        &config_path,
        filename,
        b"../config.json",
        b"{\"escaped\": true}",
    );

    let err = BackupManager::restore_backup(filename, Some(&config_path)).unwrap_err();

    assert!(err.to_string().contains("unexpected entry"));
    assert_eq!(
        fs::read_to_string(&config_path).unwrap(),
        "{\"original\": true}"
    );
    assert!(!temp_dir.path().join("config.json").exists());
}

#[test]
fn restore_rejects_archive_with_extra_entries_without_modifying_config() {
    let (_temp_dir, config_path) = setup_config(b"{\"original\": true}");
    let filename = "manual_backup_extra.tar.gz";
    write_backup_archive(
        &config_path,
        filename,
        &[
            (
                crate::common::constants::config::FILENAME,
                b"{\"restored\": true}",
            ),
            ("extra.json", b"{\"extra\": true}"),
        ],
    );

    let err = BackupManager::restore_backup(filename, Some(&config_path)).unwrap_err();

    assert!(err.to_string().contains("unexpected entry"));
    assert_eq!(
        fs::read_to_string(&config_path).unwrap(),
        "{\"original\": true}"
    );
    assert!(!config_path.parent().unwrap().join("extra.json").exists());
}

#[test]
fn restore_rejects_archive_link_entry() {
    let (_temp_dir, config_path) = setup_config(b"{\"original\": true}");
    let filename = "manual_backup_link.tar.gz";
    write_link_backup_archive(&config_path, filename);

    let err = BackupManager::restore_backup(filename, Some(&config_path)).unwrap_err();

    assert!(err.to_string().contains("non-file entry"));
    assert_eq!(
        fs::read_to_string(&config_path).unwrap(),
        "{\"original\": true}"
    );
}

#[test]
fn restore_rejects_pax_size_override_without_modifying_config() -> Result<()> {
    let (_temp_dir, config_path) = setup_config(b"{\"original\": true}");
    let filename = "manual_backup_pax_size.tar.gz";
    write_pax_size_override_archive(&config_path, filename)?;

    let err = BackupManager::restore_backup(filename, Some(&config_path))
        .expect_err("PAX metadata entries must not be accepted during restore");

    assert!(err.to_string().contains("unexpected entry"));
    assert_eq!(fs::read_to_string(&config_path)?, "{\"original\": true}");
    Ok(())
}

#[test]
fn restore_rejects_gnu_long_name_extension_without_modifying_config() -> Result<()> {
    let (_temp_dir, config_path) = setup_config(b"{\"original\": true}");
    let filename = "manual_backup_long_name.tar.gz";
    write_gnu_long_name_archive(&config_path, filename)?;

    let err = BackupManager::restore_backup(filename, Some(&config_path))
        .expect_err("GNU metadata entries must not be accepted during restore");

    assert!(err.to_string().contains("unexpected entry"));
    assert_eq!(fs::read_to_string(&config_path)?, "{\"original\": true}");
    Ok(())
}

#[test]
fn restore_rejects_invalid_config_without_modifying_current_config() -> Result<()> {
    let (_temp_dir, config_path) = setup_config(b"{\"original\": true}");
    let filename = "manual_backup_invalid_config.tar.gz";
    write_backup_archive(
        &config_path,
        filename,
        &[(crate::common::constants::config::FILENAME, b"not json")],
    );

    BackupManager::restore_backup(filename, Some(&config_path))
        .expect_err("invalid configuration JSON must not be restored");

    assert_eq!(fs::read_to_string(&config_path)?, "{\"original\": true}");
    Ok(())
}

#[test]
fn restore_rejects_config_without_profiles_without_modifying_current_config() -> Result<()> {
    let (_temp_dir, config_path) = setup_config(b"{\"original\": true}");
    let filename = "manual_backup_no_profiles.tar.gz";
    write_backup_archive(
        &config_path,
        filename,
        &[(
            crate::common::constants::config::FILENAME,
            b"{\"profiles\": []}",
        )],
    );

    BackupManager::restore_backup(filename, Some(&config_path))
        .expect_err("a configuration without profiles must not be restored");

    assert_eq!(fs::read_to_string(&config_path)?, "{\"original\": true}");
    Ok(())
}

#[test]
fn restore_rejects_invalid_gzip_checksum_without_modifying_config() -> Result<()> {
    let (_temp_dir, config_path) = setup_config(b"{\"original\": true}");
    let filename = "manual_backup_bad_checksum.tar.gz";
    let backup_path = write_backup_archive(
        &config_path,
        filename,
        &[(crate::common::constants::config::FILENAME, b"{}")],
    );
    let mut archive_bytes = fs::read(&backup_path)?;
    let checksum_byte = archive_bytes
        .len()
        .checked_sub(8)
        .context("test archive is missing its gzip footer")?;
    archive_bytes[checksum_byte] ^= 0xff;
    fs::write(&backup_path, archive_bytes)?;

    BackupManager::restore_backup(filename, Some(&config_path))
        .expect_err("a corrupt gzip checksum must not be accepted");

    assert_eq!(fs::read_to_string(&config_path)?, "{\"original\": true}");
    Ok(())
}

#[test]
fn restore_rejects_appended_gzip_member_without_modifying_config() -> Result<()> {
    let (_temp_dir, config_path) = setup_config(b"{\"original\": true}");
    let filename = "manual_backup_appended_member.tar.gz";
    let valid_config = serde_json::to_vec(&Config::default())?;
    let backup_path = write_backup_archive(
        &config_path,
        filename,
        &[(crate::common::constants::config::FILENAME, &valid_config)],
    );

    let mut extra_encoder = GzEncoder::new(Vec::new(), Compression::default());
    extra_encoder.write_all(b"unexpected second gzip member")?;
    let extra_member = extra_encoder.finish()?;
    let mut backup_file = fs::OpenOptions::new().append(true).open(&backup_path)?;
    backup_file.write_all(&extra_member)?;

    BackupManager::restore_backup(filename, Some(&config_path))
        .expect_err("data after the expected gzip stream must not be accepted");

    assert_eq!(fs::read_to_string(&config_path)?, "{\"original\": true}");
    Ok(())
}

#[test]
fn test_pruning_priority() {
    // Setup temp environment
    let temp_dir = tempfile::tempdir().unwrap();
    let app_dir = temp_dir.path().join("eve-preview-manager");
    fs::create_dir_all(&app_dir).unwrap();
    let config_path = app_dir.join("config.json");
    let mut file = fs::File::create(&config_path).unwrap();
    file.write_all(b"{}").unwrap();

    // 1. Create a Manual Backup (Oldest)
    let manual = BackupManager::create_backup(true, Some(&config_path)).unwrap();
    // Sleep to ensure timestamp diff
    std::thread::sleep(std::time::Duration::from_millis(1100));

    // 2. Create 5 Auto Backups (Newer)
    for _ in 0..5 {
        BackupManager::create_backup(false, Some(&config_path)).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(1100));
    }

    // 3. Prune with retention 2
    // Should keep 2 newest autos, plus the manual one. Total 3.
    BackupManager::prune_backups(2, Some(&config_path)).unwrap();

    let list = BackupManager::list_backups(Some(&config_path)).unwrap();

    // Check counts
    let auto_count = list.iter().filter(|b| !b.is_manual).count();
    let manual_count = list.iter().filter(|b| b.is_manual).count();

    assert_eq!(auto_count, 2, "Should have 2 auto backups");
    assert_eq!(manual_count, 1, "Should preserve manual backup");

    // Verify the manual backup is the one we created
    let manual_filename = manual.file_name().unwrap().to_str().unwrap();
    assert!(
        list.iter().any(|b| b.filename == manual_filename),
        "Original manual backup should be preserved"
    );
}
