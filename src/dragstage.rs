//! Stage folders for dragged files.
//!
//! The OS drag has to point at files before their bytes have arrived, so each batch gets empty
//! placeholders in `items/`; the files are received into `incoming/` and then moved into the
//! placeholders, which stay the same files and folders the drag holds.

use crate::protocol::DragItem;
use crate::xfile;
use std::collections::HashSet;
use std::fs::{self, File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// How long a batch is kept: the drop target may read the files long after the drop.
pub const KEEP: Duration = Duration::from_secs(7 * 24 * 3600);

/// Where the engine puts its batches.
pub fn base_dir() -> PathBuf {
    std::env::temp_dir().join("LocalKVM-drag")
}

/// The folder of one batch of dragged files.
pub struct Stage {
    dir: PathBuf,
    /// Safe name of each item, and whether it is a folder.
    items: Vec<(String, bool)>,
}

impl Stage {
    /// Makes a new batch folder below `base` with an empty placeholder per item, under the name
    /// its files are received as (`xfile::safe_components`).
    pub fn create(base: &Path, items: &[DragItem]) -> io::Result<Stage> {
        let items: Vec<(String, bool)> = items.iter().map(|i| (xfile::safe_component(&i.name), i.dir)).collect();
        let mut seen = HashSet::new();
        if items.is_empty() || !items.iter().all(|(name, _)| seen.insert(name.to_lowercase())) {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "no items, or two with the same name"));
        }
        fs::create_dir_all(base)?;
        if !is_real_dir(base) {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "the stage base is not a folder"));
        }
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos();
        let stage = Stage { dir: xfile::claim_dir(base, &format!("{}-{nanos}", std::process::id()))?, items };
        match stage.make_placeholders() {
            Ok(()) => Ok(stage),
            Err(e) => {
                stage.discard();
                Err(e)
            }
        }
    }

    fn make_placeholders(&self) -> io::Result<()> {
        fs::create_dir(self.dir.join("items"))?;
        fs::create_dir(self.incoming())?;
        for (path, dir) in self.items() {
            if dir {
                fs::create_dir(path)?;
            } else {
                File::create_new(path)?;
            }
        }
        Ok(())
    }

    /// The placeholder of each item, and whether it is a folder.
    pub fn items(&self) -> Vec<(PathBuf, bool)> {
        let root = self.dir.join("items");
        self.items.iter().map(|(name, dir)| (root.join(name), *dir)).collect()
    }

    /// Where the batch is received, each item under its safe name.
    pub fn incoming(&self) -> PathBuf {
        self.dir.join("incoming")
    }

    /// Moves what was received into the placeholders. The OS drag holds the placeholders
    /// themselves, so files are written into and never replaced. On error some placeholders may
    /// already be filled, so the caller must `discard` the batch.
    pub fn fill(&self) -> io::Result<()> {
        for ((name, _), (to, dir)) in self.items.iter().zip(self.items()) {
            let from = self.incoming().join(name);
            if dir {
                for child in fs::read_dir(from)? {
                    let child = child?;
                    fs::rename(child.path(), to.join(child.file_name()))?;
                }
            } else {
                let mut source = File::open(from)?;
                io::copy(&mut source, &mut OpenOptions::new().write(true).truncate(true).open(to)?)?;
            }
        }
        Ok(())
    }

    /// Removes the batch folder; what cannot be removed now is left to `clean_old`.
    pub fn discard(self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

/// Whether `path` is a folder itself, not a symbolic link or junction to one.
fn is_real_dir(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|m| m.is_dir())
}

/// Removes the batch folders below `base` that are older than `keep` at `now`. Does nothing
/// if `base` is a link, which would let whoever made it choose what is removed.
pub fn clean_old(base: &Path, now: SystemTime, keep: Duration) {
    if !is_real_dir(base) {
        return;
    }
    let Ok(entries) = fs::read_dir(base) else { return };
    for entry in entries.flatten() {
        let old = entry
            .metadata()
            .and_then(|m| m.modified())
            .is_ok_and(|t| now.duration_since(t).is_ok_and(|age| age > keep));
        if old {
            let _ = fs::remove_dir_all(entry.path());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::xfile::test_dir;

    fn item(name: &str, dir: bool) -> DragItem {
        DragItem { name: name.into(), dir }
    }

    #[test]
    fn placeholders_are_empty_then_filled_in_place() {
        let s = Stage::create(&test_dir("stage-fill"), &[item("a.txt", false), item("d", true)]).unwrap();
        let [(file, false), (folder, true)] = &s.items()[..] else { panic!() };
        assert_eq!(std::fs::metadata(file).unwrap().len(), 0);
        assert_eq!(std::fs::read_dir(folder).unwrap().count(), 0);
        #[cfg(unix)]
        let inode = std::os::unix::fs::MetadataExt::ino(&std::fs::metadata(file).unwrap());
        std::fs::write(s.incoming().join("a.txt"), "abc").unwrap();
        std::fs::create_dir_all(s.incoming().join("d/sub")).unwrap();
        std::fs::write(s.incoming().join("d/sub/b"), "b").unwrap();
        s.fill().unwrap();
        assert_eq!(std::fs::read_to_string(file).unwrap(), "abc");
        assert_eq!(std::fs::read_to_string(folder.join("sub/b")).unwrap(), "b");
        #[cfg(unix)]
        assert_eq!(std::os::unix::fs::MetadataExt::ino(&std::fs::metadata(file).unwrap()), inode);
    }

    #[test]
    fn a_missing_item_fails_the_fill() {
        for dir in [false, true] {
            let s = Stage::create(&test_dir("stage-missing"), &[item("a.txt", dir)]).unwrap();
            assert!(s.fill().is_err());
        }
    }

    #[test]
    fn colliding_names_are_refused() {
        let base = test_dir("stage-collide");
        assert!(Stage::create(&base, &[item("A", false), item("a", false)]).is_err());
        assert!(Stage::create(&base, &[]).is_err());
        assert_eq!(std::fs::read_dir(&base).unwrap().count(), 0);
    }

    #[test]
    fn an_item_is_staged_under_the_name_it_is_received_as() {
        for name in ["a\\b", "a:b.txt", "CON", "x. "] {
            let s = Stage::create(&test_dir("stage-names"), &[item(name, false)]).unwrap();
            let received = xfile::safe_components(name).unwrap();
            assert_eq!(s.items()[0].0.file_name().unwrap(), received[0].as_str());
        }
    }

    #[test]
    fn names_cannot_leave_the_stage() {
        let s = Stage::create(&test_dir("stage-escape"), &[item("../x", false)]).unwrap();
        assert_eq!(s.items()[0].0.parent().unwrap(), s.dir.join("items"));
    }

    #[test]
    fn discard_removes_the_batch_folder() {
        let base = test_dir("stage-discard");
        Stage::create(&base, &[item("a", false)]).unwrap().discard();
        assert_eq!(std::fs::read_dir(&base).unwrap().count(), 0);
    }

    #[test]
    fn only_old_batches_are_cleaned() {
        let base = test_dir("stage-clean");
        Stage::create(&base, &[item("a", false)]).unwrap();
        let now = SystemTime::now();
        clean_old(&base, now, KEEP);
        assert_eq!(std::fs::read_dir(&base).unwrap().count(), 1);
        clean_old(&base, now + KEEP + Duration::from_secs(1), KEEP);
        assert_eq!(std::fs::read_dir(&base).unwrap().count(), 0);
    }

    #[cfg(unix)]
    #[test]
    fn a_linked_base_is_not_cleaned() {
        let target = test_dir("stage-link-clean");
        Stage::create(&target, &[item("a", false)]).unwrap();
        let link = test_dir("stage-link-clean-at").join("base");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        clean_old(&link, SystemTime::now() + KEEP + Duration::from_secs(1), KEEP);
        assert_eq!(std::fs::read_dir(&target).unwrap().count(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn a_linked_base_is_refused() {
        let target = test_dir("stage-link-create");
        let link = test_dir("stage-link-create-at").join("base");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        assert!(Stage::create(&link, &[item("a", false)]).is_err());
        assert_eq!(std::fs::read_dir(&target).unwrap().count(), 0);
    }
}
