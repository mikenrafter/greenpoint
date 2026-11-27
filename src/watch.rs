use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, SystemTime};

pub fn snapshot(
    root: &Path,
    extensions: &[OsString],
    log: Option<&Path>,
    is_metadata: impl Fn(&Path) -> bool,
) -> io::Result<BTreeMap<PathBuf, SystemTime>> {
    let mut modified = BTreeMap::new();
    let mut directories = vec![root.to_owned()];
    while let Some(directory) = directories.pop() {
        if is_metadata(&directory) {
            continue;
        }
        let Some(entries) = if_present(fs::read_dir(directory))? else {
            continue;
        };
        for entry in entries {
            let Some(entry) = if_present(entry)? else {
                continue;
            };
            let name = entry.file_name();
            let path = entry.path();
            if name == ".git" || name == "target" || is_metadata(&path) || log == Some(&path) {
                continue;
            }
            let Some(metadata) = if_present(entry.metadata())? else {
                continue;
            };
            if metadata.is_dir() {
                directories.push(path);
            } else if metadata.is_file()
                && (extensions.is_empty()
                    || extensions
                        .iter()
                        .any(|ext| path.extension() == Some(OsStr::new(ext))))
            {
                modified.insert(path, metadata.modified()?);
            }
        }
    }
    Ok(modified)
}

pub fn retry<T>(interval: Duration, mut operation: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    let limit = Duration::from_secs(5);
    let mut delay = interval.clamp(Duration::from_millis(100), limit);
    loop {
        match operation() {
            Ok(value) => return Ok(value),
            Err(error) if error.kind() == io::ErrorKind::InvalidData => return Err(error),
            Err(error) => eprintln!("greenpoint: {error}"),
        }
        thread::sleep(delay);
        delay = delay.saturating_mul(2).min(limit);
    }
}

fn if_present<T>(entry: io::Result<T>) -> io::Result<Option<T>> {
    match entry {
        Ok(entry) => Ok(Some(entry)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::{File, FileTimes};
    use std::time::UNIX_EPOCH;

    // why: comparison must detect every eligible path and ignore generated output.
    // catches: looking only at the first watched file, or missing creates and deletes.
    #[test]
    fn snapshots_cover_creates_edits_and_deletes() -> io::Result<()> {
        let root = std::env::temp_dir().join(format!("greenpoint-watch-{}", std::process::id()));
        fs::create_dir(&root)?;
        let _cleanup = Cleanup(&root);
        let git = root.join(".git");
        let target = root.join("target");
        let log = root.join("events.rs");
        for directory in [&git, &target] {
            fs::create_dir(directory)?;
            File::create(directory.join("skip.rs"))?;
        }
        let first = root.join("first.rs");
        let second = root.join("second.rs");
        let removed = root.join("removed.toml");
        let added = root.join("added.toml");
        let ignored = root.join("none.txt");
        let time = UNIX_EPOCH
            .checked_add(Duration::from_secs(1))
            .ok_or_else(|| io::Error::other("invalid timestamp"))?;
        let later = UNIX_EPOCH
            .checked_add(Duration::from_secs(2))
            .ok_or_else(|| io::Error::other("invalid timestamp"))?;
        for path in [&first, &second, &removed, &ignored, &log] {
            File::create(path)?.set_times(FileTimes::new().set_modified(time))?;
        }
        let extensions = ["rs".into(), "toml".into()];
        let before = snapshot(&root, &extensions, Some(&log), |path| path == git)?;
        File::open(&second)?.set_times(FileTimes::new().set_modified(later))?;
        fs::remove_file(&removed)?;
        File::create(&added)?.set_times(FileTimes::new().set_modified(later))?;
        let after = snapshot(&root, &extensions, Some(&log), |path| path == git)?;
        assert_eq!(
            before,
            BTreeMap::from([
                (first.clone(), time),
                (second.clone(), time),
                (removed, time)
            ])
        );
        assert_eq!(
            after,
            BTreeMap::from([(first, time), (second, later), (added, later)])
        );
        Ok(())
    }

    struct Cleanup<'a>(&'a Path);

    impl Drop for Cleanup<'_> {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(self.0);
        }
    }
}
