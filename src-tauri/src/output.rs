use crate::converter::CollisionPolicy;
use std::{
    fs, io,
    path::{Path, PathBuf},
};

fn rename_noreplace(source: &Path, destination: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::{ffi::CString, os::unix::ffi::OsStrExt};
        let from = CString::new(source.as_os_str().as_bytes())?;
        let to = CString::new(destination.as_os_str().as_bytes())?;
        #[cfg(target_os = "linux")]
        let result = unsafe {
            libc::renameat2(
                libc::AT_FDCWD,
                from.as_ptr(),
                libc::AT_FDCWD,
                to.as_ptr(),
                libc::RENAME_NOREPLACE,
            )
        };
        #[cfg(target_os = "macos")]
        let result = unsafe { libc::renamex_np(from.as_ptr(), to.as_ptr(), libc::RENAME_EXCL) };
        if result == 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::Storage::FileSystem::MoveFileW;

        let source: Vec<u16> = source
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let destination: Vec<u16> = destination
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        // Unlike std::fs::rename on Windows, MoveFileW has no replace flag and
        // therefore preserves the same atomic no-clobber contract as Unix.
        if unsafe { MoveFileW(source.as_ptr(), destination.as_ptr()) } != 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }
}

/// Give an input a predictable name inside the private workspace, without copying if possible.
/// Engines then never have to parse a user-chosen path.
pub fn stage_input(input: &Path, work_dir: &Path, extension: &str) -> Result<String, String> {
    let name = format!("input.{extension}");
    let staged = work_dir.join(&name);
    #[cfg(unix)]
    let linked = std::os::unix::fs::symlink(input, &staged);
    #[cfg(windows)]
    let linked = fs::hard_link(input, &staged);
    if linked.is_err() {
        fs::copy(input, &staged).map_err(|e| format!("Cannot stage input: {e}"))?;
    }
    Ok(name)
}

/// Claim `destination` without replacing anything, preferring an atomic hard link.
fn place_file_noreplace(source: &Path, destination: &Path) -> io::Result<()> {
    match fs::hard_link(source, destination) {
        Err(e)
            if !matches!(
                e.kind(),
                io::ErrorKind::AlreadyExists | io::ErrorKind::NotFound
            ) =>
        {
            place_file_without_links(source, destination)
        }
        result => result,
    }
}

/// FAT/exFAT drives and many network shares have no hard links.
fn place_file_without_links(source: &Path, destination: &Path) -> io::Result<()> {
    match rename_noreplace(source, destination) {
        Err(e) if e.kind() != io::ErrorKind::AlreadyExists => (),
        result => return result,
    }
    // create_new is atomic everywhere, so an existing file still cannot be replaced.
    let mut output = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(destination)?;
    let copied = fs::File::open(source)
        .and_then(|mut input| io::copy(&mut input, &mut output))
        .and_then(|_| output.sync_all());
    if copied.is_err() {
        drop(output);
        let _ = fs::remove_file(destination);
    }
    copied
}

fn place_directory_noreplace(source: &Path, destination: &Path) -> io::Result<()> {
    match rename_noreplace(source, destination) {
        Err(e) if e.kind() != io::ErrorKind::AlreadyExists => {
            move_directory_contents(source, destination)
        }
        result => result,
    }
}

/// Fallback for filesystems without an atomic no-replace rename: create_dir claims the name.
fn move_directory_contents(source: &Path, destination: &Path) -> io::Result<()> {
    fs::create_dir(destination)?;
    for entry in fs::read_dir(source)? {
        let entry = entry?;
        fs::rename(entry.path(), destination.join(entry.file_name()))?;
    }
    fs::remove_dir(source)
}

fn output_path(root: &Path, stem: &str, extension: &str, index: usize) -> PathBuf {
    let suffix = if index == 0 {
        String::new()
    } else {
        format!("_{index}")
    };
    root.join(if extension == "folder" {
        format!("{stem}_extracted{suffix}")
    } else {
        format!("{stem}_converted{suffix}.{extension}")
    })
}

/// The existing output that a non-replacing policy would stop at, so that hours of work are
/// not spent on a result that cannot be published. Publication still decides atomically.
pub fn existing_output(root: &Path, stem: &str, extension: &str) -> Option<PathBuf> {
    let path = output_path(root, stem, extension, 0);
    fs::symlink_metadata(&path).is_ok().then_some(path)
}

pub const ALREADY_EXISTS: &str = "Output already exists. Choose auto-rename, skip or overwrite.";

/// Publish a completed artifact in the same filesystem. Never copy over a live destination.
pub fn publish(
    source: &Path,
    root: &Path,
    stem: &str,
    extension: &str,
    policy: &CollisionPolicy,
) -> Result<(PathBuf, bool), String> {
    let metadata = fs::symlink_metadata(source).map_err(|e| format!("Missing output: {e}"))?;
    let directory = extension == "folder";
    if metadata.file_type().is_symlink()
        || (directory && !metadata.is_dir())
        || (!directory && !metadata.is_file())
    {
        return Err("Engine output has an invalid file type".into());
    }
    if !directory {
        if metadata.len() == 0 {
            return Err("Conversion produced an empty file".into());
        }
        fs::OpenOptions::new()
            .write(true)
            .open(source)
            .and_then(|f| f.sync_all())
            .map_err(|e| format!("Cannot flush output: {e}"))?;
    }
    for index in 0..10_000 {
        let dest = output_path(root, stem, extension, index);
        if matches!(policy, CollisionPolicy::Overwrite) {
            if directory {
                return Err("Replacing extracted folders is disabled. Choose auto-rename to preserve existing contents.".into());
            }
            if let Ok(meta) = fs::symlink_metadata(&dest) {
                if !meta.is_file() || meta.file_type().is_symlink() {
                    return Err("Refusing to overwrite a symlink or non-regular output".into());
                }
            }
            // TempPath::persist atomically replaces the directory entry, never follows its symlink.
            tempfile::TempPath::try_from_path(source.to_path_buf())
                .map_err(|e| e.to_string())?
                .persist(&dest)
                .map_err(|e| format!("Cannot publish output: {e}"))?;
            return Ok((dest, false));
        }
        let result = if directory {
            place_directory_noreplace(source, &dest)
        } else {
            place_file_noreplace(source, &dest)
        };
        match result {
            Ok(()) => return Ok((dest, false)),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => match policy {
                CollisionPolicy::AutoRename => continue,
                CollisionPolicy::Skip => return Ok((dest, true)),
                _ => return Err(ALREADY_EXISTS.into()),
            },
            Err(e) => return Err(format!("Cannot publish output safely: {e}")),
        }
    }
    Err("Too many output name collisions".into())
}

pub fn copy_new(source: &Path, destination: &Path) -> Result<(), String> {
    if !source.is_file() {
        return Err("Source must be a regular file".into());
    }
    let parent = destination
        .parent()
        .ok_or("Destination must have a parent directory")?
        .canonicalize()
        .map_err(|e| e.to_string())?;
    let destination = parent.join(
        destination
            .file_name()
            .ok_or("Missing destination filename")?,
    );
    let mut temporary = tempfile::NamedTempFile::new_in(parent).map_err(|e| e.to_string())?;
    let mut input = fs::File::open(source).map_err(|e| e.to_string())?;
    io::copy(&mut input, &mut temporary).map_err(|e| e.to_string())?;
    temporary.as_file().sync_all().map_err(|e| e.to_string())?;
    temporary
        .persist_noclobber(destination)
        .map_err(|e| format!("Cannot export without overwriting: {e}"))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn concurrent_publication_never_overwrites() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("work");
        fs::write(&source, "complete").unwrap();
        std::thread::scope(|scope| {
            let handles: Vec<_> = (0..12)
                .map(|_| {
                    scope.spawn(|| {
                        publish(
                            &source,
                            dir.path(),
                            "name",
                            "txt",
                            &CollisionPolicy::AutoRename,
                        )
                        .unwrap()
                        .0
                    })
                })
                .collect();
            let paths: std::collections::HashSet<_> =
                handles.into_iter().map(|h| h.join().unwrap()).collect();
            assert_eq!(paths.len(), 12);
        });
        assert_eq!(
            fs::read_to_string(dir.path().join("name_converted.txt")).unwrap(),
            "complete"
        );
    }
    #[test]
    fn filesystems_without_hard_links_still_publish_without_replacing() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("work");
        let taken = dir.path().join("taken");
        let free = dir.path().join("free");
        fs::write(&source, "new").unwrap();
        fs::write(&taken, "original").unwrap();
        let error = place_file_without_links(&source, &taken).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(fs::read_to_string(&taken).unwrap(), "original");
        place_file_without_links(&source, &free).unwrap();
        assert_eq!(fs::read_to_string(&free).unwrap(), "new");

        let folder = dir.path().join("folder");
        fs::create_dir_all(folder.join("nested")).unwrap();
        fs::write(folder.join("nested/file"), "x").unwrap();
        let moved = dir.path().join("moved");
        move_directory_contents(&folder, &moved).unwrap();
        assert_eq!(fs::read_to_string(moved.join("nested/file")).unwrap(), "x");
        assert!(!folder.exists());
        fs::create_dir(&folder).unwrap();
        assert!(move_directory_contents(&folder, &moved).is_err());
    }
    #[test]
    fn extraction_never_replaces_an_existing_directory() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("work");
        fs::create_dir(&source).unwrap();
        fs::create_dir(dir.path().join("name_extracted")).unwrap();
        assert!(publish(&source, dir.path(), "name", "folder", &CollisionPolicy::Ask).is_err());
        assert!(source.exists());
        assert!(publish(
            &source,
            dir.path(),
            "name",
            "folder",
            &CollisionPolicy::Overwrite
        )
        .is_err());
        assert!(publish(
            &source,
            dir.path(),
            "name",
            "folder",
            &CollisionPolicy::AutoRename
        )
        .unwrap()
        .0
        .ends_with("name_extracted_1"));
    }
    #[cfg(unix)]
    #[test]
    fn dangling_symlink_and_export_do_not_clobber() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("work");
        fs::write(&source, "new").unwrap();
        let victim = dir.path().join("victim");
        let destination = dir.path().join("name_converted.txt");
        std::os::unix::fs::symlink(&victim, &destination).unwrap();
        assert!(publish(
            &source,
            dir.path(),
            "name",
            "txt",
            &CollisionPolicy::Overwrite
        )
        .is_err());
        assert!(copy_new(&source, &destination).is_err());
        assert!(!victim.exists());
    }
}
