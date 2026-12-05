use std::io::Write;

use tempfile::TempDir;

use crate::config::PathConfig;
use crate::domain::TaskId;

use super::PathCapabilities;

struct Fixture {
    _directory: TempDir,
    root: std::path::PathBuf,
    capabilities: PathCapabilities,
}

impl Fixture {
    fn new() -> Result<Self, Box<dyn std::error::Error>> {
        let directory = TempDir::new()?;
        let root = directory.path().join("output");
        let data_root = directory.path().join("data");
        let temp_root = directory.path().join("temp");
        for path in [&root, &data_root, &temp_root] {
            std::fs::create_dir(path)?;
        }
        let capabilities = PathCapabilities::open(&PathConfig {
            input_roots: vec![root.clone()],
            output_roots: vec![root.clone()],
            data_root,
            temp_root,
        })?;
        Ok(Self {
            _directory: directory,
            root,
            capabilities,
        })
    }

    fn source(&self) -> Result<super::TempArtifact, Box<dyn std::error::Error>> {
        let workspace = self
            .capabilities
            .temp_workspace(TaskId::random(), true)?
            .ok_or_else(|| std::io::Error::other("temporary workspace was not created"))?;
        let source = workspace.artifact("output.bin.verified")?;
        source.create_truncated()?.write_all(b"durable bytes")?;
        Ok(source)
    }
}

// Only Linux renames through the retained parent handle; Windows renames by path and
// does not let the held parent directory be renamed.
#[cfg(target_os = "linux")]
#[test]
fn destination_parent_replacement_cannot_redirect_publication(
) -> Result<(), Box<dyn std::error::Error>> {
    let fixture = Fixture::new()?;
    let parent = fixture.root.join("created");
    let output = fixture
        .capabilities
        .reopen_output(parent.join("final.bin"))?;
    let source = fixture.source()?;
    let finalizer = output.prepare_publication(&source)?;
    std::fs::rename(&parent, fixture.root.join("original"))?;
    std::fs::create_dir(&parent)?;

    finalizer.rename_noreplace()?;

    assert!(!parent.join("final.bin").exists());
    assert_eq!(
        std::fs::read(fixture.root.join("original/final.bin"))?,
        b"durable bytes"
    );
    Ok(())
}

#[cfg(unix)]
#[test]
fn durability_sync_uses_retained_source_and_destination_directories(
) -> Result<(), Box<dyn std::error::Error>> {
    let fixture = Fixture::new()?;
    let parent = fixture.root.join("parent");
    std::fs::create_dir(&parent)?;
    let output = fixture
        .capabilities
        .reopen_output(parent.join("final.bin"))?;
    let source = fixture.source()?;
    let finalizer = output.prepare_publication(&source)?;
    finalizer.rename_noreplace()?;
    std::fs::rename(&parent, fixture.root.join("original-parent"))?;
    std::os::unix::fs::symlink("missing-parent", &parent)?;

    finalizer.sync_parents()?;

    assert_eq!(
        std::fs::read(fixture.root.join("original-parent/final.bin"))?,
        b"durable bytes"
    );
    Ok(())
}

#[test]
fn external_output_publication_has_only_complete_final_entry(
) -> Result<(), Box<dyn std::error::Error>> {
    let fixture = Fixture::new()?;
    let media = TempDir::new()?;
    let destination = media.path().join("E08.AI.mp4");
    let output = fixture.capabilities.open_output(&destination)?;
    let source = fixture.source()?;
    let finalizer = output.prepare_publication(&source)?;
    assert_eq!(std::fs::read_dir(media.path())?.count(), 0);
    finalizer.rename_noreplace()?;
    finalizer.sync_parents()?;
    assert_eq!(std::fs::read(&destination)?, b"durable bytes");
    assert_eq!(std::fs::read_dir(media.path())?.count(), 1);
    // A competing final destination is never replaced, even after preparation.
    let second = fixture.source()?;
    assert!(fixture
        .capabilities
        .reopen_output(&destination)?
        .prepare_publication(&second)?
        .rename_noreplace()
        .is_err());
    assert_eq!(std::fs::read(&destination)?, b"durable bytes");
    Ok(())
}

#[cfg(target_os = "linux")]
#[test]
fn cross_filesystem_rename_is_typed_and_leaves_media_empty(
) -> Result<(), Box<dyn std::error::Error>> {
    let fixture = Fixture::new()?;
    let media = TempDir::new_in("/dev/shm")?;
    let destination = media.path().join("E08.AI.mp4");
    // Recovery can reach finalization even if a mount relationship changed since intake.
    let output = fixture.capabilities.reopen_output(&destination)?;
    let source = fixture.source()?;
    let finalizer = output.prepare_publication(&source)?;
    assert!(
        matches!(finalizer.rename_noreplace(), Err(super::PathError::CrossFilesystemPublication { destination: actual, .. }) if actual == destination)
    );
    assert_eq!(std::fs::read_dir(media.path())?.count(), 0);
    Ok(())
}

#[cfg(target_os = "linux")]
#[test]
fn cross_filesystem_rename_reports_the_created_destination_parent(
) -> Result<(), Box<dyn std::error::Error>> {
    let fixture = Fixture::new()?;
    let media = TempDir::new_in("/dev/shm")?;
    let destination = media.path().join("season1/E08.AI.mp4");
    let output = fixture.capabilities.reopen_output(&destination)?;
    let source = fixture.source()?;
    let finalizer = output.prepare_publication(&source)?;
    assert!(
        matches!(finalizer.rename_noreplace(), Err(super::PathError::CrossFilesystemPublication { destination: actual, .. }) if actual == destination)
    );
    Ok(())
}

#[test]
fn publication_into_a_missing_parent_lands_in_that_parent() -> Result<(), Box<dyn std::error::Error>>
{
    let fixture = Fixture::new()?;
    let destination = fixture.root.join("season1/final.bin");
    let output = fixture.capabilities.reopen_output(&destination)?;
    let source = fixture.source()?;
    let finalizer = output.prepare_publication(&source)?;
    finalizer.rename_noreplace()?;
    finalizer.sync_parents()?;
    assert_eq!(std::fs::read(&destination)?, b"durable bytes");
    assert!(!fixture.root.join("final.bin").exists());
    Ok(())
}

#[test]
fn empty_copy_rollback_preserves_nonempty_and_replaced_files(
) -> Result<(), Box<dyn std::error::Error>> {
    // Synthetic local files exercise rollback ownership without any network or media service.
    for replacement in [false, true] {
        let fixture = Fixture::new()?;
        let path = fixture.root.join("final.bin");
        let output = fixture.capabilities.reopen_output(&path)?;
        let destination = output.open_copy(None)?;
        if replacement {
            std::fs::rename(&path, fixture.root.join("original.bin"))?;
            std::fs::write(&path, [])?;
        } else {
            destination
                .file()
                .try_clone()?
                .write_all(b"partial output")?;
        }
        drop(destination);
        if replacement {
            assert_eq!(std::fs::metadata(&path)?.len(), 0);
        } else {
            assert_eq!(std::fs::read(&path)?, b"partial output");
        }
    }
    Ok(())
}

#[test]
fn empty_copy_rollback_never_removes_preexisting_owned_files(
) -> Result<(), Box<dyn std::error::Error>> {
    let fixture = Fixture::new()?;
    let path = fixture.root.join("final.bin");
    std::fs::write(&path, [])?;
    let file = cap_std::fs::File::from_std(std::fs::File::open(&path)?);
    let identity = super::RootedOutput::copy_identity(&file)?;
    let output = fixture.capabilities.reopen_output(&path)?;
    drop(output.open_copy(Some(identity))?);
    assert_eq!(std::fs::metadata(&path)?.len(), 0);
    Ok(())
}

#[cfg(unix)]
#[test]
fn empty_copy_rollback_never_follows_replacement_symlinks() -> Result<(), Box<dyn std::error::Error>>
{
    let fixture = Fixture::new()?;
    let path = fixture.root.join("final.bin");
    let output = fixture.capabilities.reopen_output(&path)?;
    let destination = output.open_copy(None)?;
    std::fs::rename(&path, fixture.root.join("original.bin"))?;
    let external = fixture.root.join("external.bin");
    std::fs::write(&external, [])?;
    std::os::unix::fs::symlink(&external, &path)?;
    drop(destination);
    assert!(std::fs::symlink_metadata(&path)?.file_type().is_symlink());
    assert!(external.exists());
    Ok(())
}

#[test]
fn copy_publication_tolerates_stale_parent_identity_for_the_same_visible_file(
) -> Result<(), Box<dyn std::error::Error>> {
    // Synthetic metadata drift: only the saved parent identity is changed.
    let fixture = Fixture::new()?;
    let mut output = fixture
        .capabilities
        .reopen_output(fixture.root.join("copy.bin"))?;
    let destination = output.open_copy(None)?;
    output.parent_identity.inode = output.parent_identity.inode.wrapping_add(1);
    assert!(matches!(
        output.open_final(),
        Err(super::PathError::OutputParentChanged { .. })
    ));
    destination.sync_parent()?;
    destination.validate_visible(&output)?;
    Ok(())
}

#[cfg(unix)]
#[test]
fn retained_copy_directory_sync_does_not_follow_a_replacement_parent_link(
) -> Result<(), Box<dyn std::error::Error>> {
    let fixture = Fixture::new()?;
    let parent = fixture.root.join("copy-parent");
    std::fs::create_dir(&parent)?;
    let output = fixture
        .capabilities
        .reopen_output(parent.join("copy.bin"))?;
    let destination = output.open_copy(None)?;
    std::fs::rename(&parent, fixture.root.join("original-copy-parent"))?;
    std::os::unix::fs::symlink("original-copy-parent", &parent)?;
    destination.sync_parent()?;
    assert!(matches!(
        destination.validate_visible(&output),
        Err(super::PathError::SymlinkComponent { .. })
    ));
    drop(destination);
    assert!(!fixture.root.join("original-copy-parent/copy.bin").exists());
    Ok(())
}

// Windows directory handles cannot be flushed, so directory sync must not fail there.
#[tokio::test]
async fn temp_artifact_parent_sync_and_rename_succeed() -> Result<(), Box<dyn std::error::Error>> {
    let fixture = Fixture::new()?;
    let workspace = fixture
        .capabilities
        .temp_workspace(TaskId::random(), true)?
        .ok_or_else(|| std::io::Error::other("temporary workspace was not created"))?;
    let part = workspace.artifact("output.bin.part")?;
    part.create_truncated()?.write_all(b"durable bytes")?;
    part.sync_parent().await?;
    let verified = workspace.artifact("output.bin.verified")?;
    part.rename_to(&verified).await?;
    assert_eq!(
        verified.open_read()?.map(|(_, metadata)| metadata.len()),
        Some(13)
    );
    assert!(part.open_read()?.is_none());
    Ok(())
}

// Windows refuses to delete a directory while its own handle is still open.
#[tokio::test]
async fn temp_workspace_removal_deletes_its_directory() -> Result<(), Box<dyn std::error::Error>> {
    let fixture = Fixture::new()?;
    let task = TaskId::random();
    let workspace = fixture
        .capabilities
        .temp_workspace(task, true)?
        .ok_or_else(|| std::io::Error::other("temporary workspace was not created"))?;
    let artifact = workspace.artifact("output.bin.part")?;
    artifact.create_truncated()?.write_all(b"partial")?;
    drop(artifact);

    workspace.remove_all().await?;

    assert!(fixture.capabilities.temp_workspace(task, false)?.is_none());
    Ok(())
}

#[test]
fn copy_destination_created_by_someone_else_is_an_existing_output(
) -> Result<(), Box<dyn std::error::Error>> {
    let fixture = Fixture::new()?;
    let path = fixture.root.join("final.bin");
    let output = fixture.capabilities.reopen_output(&path)?;
    std::fs::write(&path, b"foreign")?;

    let result = output.open_copy(None);

    // The error names the resolved path, which differs from a Windows runner's
    // 8.3 short %TEMP% spelling.
    let expected = super::normalize_resolved(std::fs::canonicalize(&path)?);
    match result {
        Err(super::PathError::OutputExists { path: actual }) => assert_eq!(actual, expected),
        Err(other) => panic!("expected OutputExists, got {other:?}"),
        Ok(_) => panic!("a copy destination opened over a foreign file"),
    }
    assert_eq!(std::fs::read(&path)?, b"foreign");
    Ok(())
}
