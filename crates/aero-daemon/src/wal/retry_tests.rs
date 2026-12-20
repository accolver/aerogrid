use super::*;
use aero_platform::HideMethod;

fn snapshot(seq: u64) -> io::Result<WalDocument> {
    let mut payload = tests::sample_payload(seq);
    payload.updated_at_ms += seq;
    payload.entries[0].hide_method = HideMethod::X11UnmapMarked([1, 2, 3, 4]);
    payload.entries[0].parked_corner_pos = None;
    WalDocument::seal(payload).map_err(io::Error::other)
}

#[test]
fn reuse_fences_delayed_writes_but_preserves_physical_recovery() -> io::Result<()> {
    let tmp = tempfile::tempdir()?;
    let writer = DiskWalWriter::new(tmp.path().join("state/recovery.json"));
    let original = snapshot(9)?;
    writer.write_wal(&original)?;
    let bytes = fs::read(writer.path())?;
    let trace = WalPublication::default();
    writer.write_x11_retry(&snapshot(11)?, Some(&trace))?;
    assert_eq!(fs::read(writer.path())?, bytes);
    assert_eq!(trace.reused.get(), Some(&true));
    assert!(trace.locked.get().is_some() && trace.rename.get().is_none());
    writer.write_x11_retry(&snapshot(12)?, None)?;
    let stale = snapshot(10)?;
    assert!(writer.write_wal(&stale).is_err());
    assert!(writer.prune_wal(&stale).is_err());
    assert!(writer.write_x11_retry(&stale, None).is_err());
    assert_eq!(writer.finish_sequence()?, Some(9));
    assert!(writer.write_x11_retry(&snapshot(13)?, None).is_err());
    assert_eq!(
        read_and_verify_wal(writer.path()).map_err(io::Error::other)?,
        Some(original)
    );
    Ok(())
}

fn assert_published(writer: &DiskWalWriter, doc: &WalDocument) -> io::Result<()> {
    let trace = WalPublication::default();
    writer.write_x11_retry(doc, Some(&trace))?;
    assert_eq!(trace.reused.get(), Some(&false));
    assert!(trace.result.get().is_some_and(|(_, ok)| *ok));
    assert_eq!(
        read_and_verify_wal(writer.path())
            .map_err(io::Error::other)?
            .as_ref(),
        Some(doc)
    );
    Ok(())
}

#[test]
fn equal_sequence_prune_replaces_reusable_coverage() -> io::Result<()> {
    let tmp = tempfile::tempdir()?;
    let writer = DiskWalWriter::new(tmp.path().join("state/recovery.json"));
    writer.write_wal(&snapshot(1)?)?;
    writer.write_x11_retry(&snapshot(2)?, None)?;
    let mut prune = snapshot(2)?.payload;
    prune.entries.clear();
    writer.prune_wal(&WalDocument::seal(prune).map_err(io::Error::other)?)?;
    assert_published(&writer, &snapshot(3)?)?;
    let mut changed = snapshot(4)?.payload;
    changed.entries[0].hide_method = HideMethod::X11UnmapMarked([1, 2, 3, 5]);
    assert_published(
        &writer,
        &WalDocument::seal(changed.clone()).map_err(io::Error::other)?,
    )?;
    changed.wal_seq += 1;
    changed.monitors[0].display_id.push('b');
    assert_published(
        &writer,
        &WalDocument::seal(changed).map_err(io::Error::other)?,
    )?;
    writer.begin_close();
    assert!(writer.write_x11_retry(&snapshot(6)?, None).is_err());
    assert_eq!(writer.finish_sequence()?, Some(5));
    Ok(())
}

#[test]
fn missing_corrupt_or_unrecognized_journal_requires_real_publication() -> io::Result<()> {
    use std::os::unix::fs::{PermissionsExt, symlink};

    let tmp = tempfile::tempdir()?;
    let writer = DiskWalWriter::new(tmp.path().join("state/recovery.json"));
    writer.write_wal(&snapshot(1)?)?;
    fs::remove_file(writer.path())?;
    assert_published(&writer, &snapshot(2)?)?;
    fs::write(writer.path(), b"{")?;
    assert_published(&writer, &snapshot(3)?)?;
    // Valid and equivalent, but not the image this writer published.
    let mut other = snapshot(3)?.payload;
    other.updated_at_ms += 10;
    fs::write(
        writer.path(),
        serde_json::to_vec(&WalDocument::seal(other).map_err(io::Error::other)?)?,
    )?;
    assert_published(&writer, &snapshot(4)?)?;
    fs::set_permissions(writer.path(), fs::Permissions::from_mode(0o644))?;
    assert_published(&writer, &snapshot(5)?)?;
    let target = tmp.path().join("target");
    fs::rename(writer.path(), &target)?;
    symlink(&target, writer.path())?;
    assert_published(&writer, &snapshot(6)?)?;
    assert_eq!(fs::read(target)?, serde_json::to_vec(&snapshot(5)?)?);
    Ok(())
}

#[test]
fn failed_fallback_does_not_authorize_or_advance_sequence() -> io::Result<()> {
    let tmp = tempfile::tempdir()?;
    let writer = DiskWalWriter::new(tmp.path().join("state/recovery.json"));
    writer.write_wal(&snapshot(1)?)?;
    let mut invalid = snapshot(3)?;
    invalid.blake3_hex.clear();
    assert!(writer.write_x11_retry(&invalid, None).is_err());
    fs::write(writer.path(), b"torn")?;
    let collision = writer
        .path()
        .with_file_name(format!(".recovery.json.tmp.{}.2", std::process::id()));
    fs::write(&collision, b"foreign")?;
    assert!(writer.write_x11_retry(&snapshot(3)?, None).is_err());
    assert_eq!(fs::read(&collision)?, b"foreign");
    assert_published(&writer, &snapshot(2)?)?;
    Ok(())
}
