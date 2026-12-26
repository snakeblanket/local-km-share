//! Listing what to send: the files the user picked, or everything inside a picked folder.
//!
//! Symbolic links are not followed (they are counted; a drag with any is refused), junk files
//! such as `.DS_Store` are left out of folders, and the limits of a batch
//! (`protocol::MAX_BATCH_*`) are checked here, before anything is offered to the other machine.

use crate::protocol::{
    DragItem, MAX_BATCH_BYTES, MAX_BATCH_DIRS, MAX_BATCH_DIRS_TOTAL, MAX_BATCH_FILES, MAX_FILE, MAX_OFFER_DIR_BYTES,
    MAX_PATH_DEPTH,
};
use crate::xfile::{self, is_junk};
use std::path::{Path, PathBuf};

/// One file to send.
#[derive(Debug, Clone, PartialEq)]
pub struct Item {
    pub path: PathBuf,
    /// Its path inside the batch, `/` separated.
    pub rel: String,
    pub len: u64,
}

#[derive(Debug, PartialEq)]
pub struct Scan {
    /// The folder's name, when a folder is sent.
    pub root: Option<String>,
    /// Sorted by `rel`.
    pub items: Vec<Item>,
    /// Empty folders (paths inside the root).
    pub empty_dirs: Vec<String>,
    pub total: u64,
    pub skipped_links: u32,
    /// Entries of a folder that are no file, folder or link, such as sockets (they are not sent).
    pub skipped_special: u32,
    /// Folders that could not be listed (what is in them is not sent).
    pub unreadable_dirs: u32,
    /// Entries of a folder that could not be read or examined (they are not sent).
    pub unreadable_entries: u32,
    /// Folders walked below the root, and the bytes of the empty-folder paths so far.
    dirs_seen: usize,
    dir_bytes: usize,
}

#[derive(Debug, PartialEq)]
pub enum ScanError {
    Unreadable,
    /// A drag has symbolic links or special files in it: all of it goes, or nothing.
    Links,
    TooMany,
    /// A file over `MAX_FILE` (its name).
    TooLarge(String),
}

#[derive(Clone, Copy)]
pub struct Limits {
    pub files: usize,
    pub dirs: usize,
    pub bytes: u64,
    pub file: u64,
    pub depth: usize,
    /// All folders, empty or not.
    pub dirs_total: usize,
    /// Bytes the empty-folder paths may add up to.
    pub dir_bytes: usize,
}

impl Default for Limits {
    fn default() -> Limits {
        Limits {
            files: MAX_BATCH_FILES,
            dirs: MAX_BATCH_DIRS,
            bytes: MAX_BATCH_BYTES,
            file: MAX_FILE,
            depth: MAX_PATH_DEPTH,
            dirs_total: MAX_BATCH_DIRS_TOTAL,
            dir_bytes: MAX_OFFER_DIR_BYTES,
        }
    }
}

/// Lists `paths`: with `folder` the first one is a folder to send whole, else each is a file.
pub fn scan(paths: &[PathBuf], folder: bool) -> Result<Scan, ScanError> {
    scan_with(paths, folder, Limits::default())
}

pub fn scan_with(paths: &[PathBuf], folder: bool, lim: Limits) -> Result<Scan, ScanError> {
    let mut out = Scan {
        root: None,
        items: Vec::new(),
        empty_dirs: Vec::new(),
        total: 0,
        skipped_links: 0,
        skipped_special: 0,
        unreadable_dirs: 0,
        unreadable_entries: 0,
        dirs_seen: 0,
        dir_bytes: 0,
    };
    if folder {
        let dir = paths.first().ok_or(ScanError::Unreadable)?;
        if !std::fs::metadata(dir).map_err(|_| ScanError::Unreadable)?.is_dir() {
            return Err(ScanError::Unreadable);
        }
        out.root = Some(dir.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default());
        walk(dir, "", 0, &mut out, &lim)?;
    } else {
        if paths.is_empty() {
            return Err(ScanError::Unreadable);
        }
        for p in paths {
            let meta = std::fs::metadata(p).map_err(|_| ScanError::Unreadable)?;
            if !meta.is_file() {
                return Err(ScanError::Unreadable);
            }
            let name = p.file_name().map(|n| n.to_string_lossy().into_owned()).ok_or(ScanError::Unreadable)?;
            add(&mut out, p.clone(), name, meta.len(), &lim)?;
        }
    }
    sort(&mut out);
    Ok(out)
}

/// Lists a copied file list: `paths` are files and folders in any mix, and each becomes a
/// top-level item of one root folder called `clip`. Names that repeat become `name (1)`.
pub fn scan_clip(paths: &[PathBuf]) -> Result<Scan, ScanError> {
    scan_clip_with(paths, Limits::default())
}

pub fn scan_clip_with(paths: &[PathBuf], lim: Limits) -> Result<Scan, ScanError> {
    let mut out = scan_list("clip", top_level(paths)?, &lim)?;
    if out.items.is_empty() && out.empty_dirs.is_empty() {
        return Err(ScanError::Unreadable);
    }
    sort(&mut out);
    Ok(out)
}

/// Lists dragged files and folders like a copied list, in a root folder called `drag` and under
/// the names of `drag_items`. Unlike there, nothing may be left out but junk.
pub fn scan_drag(paths: &[PathBuf]) -> Result<Scan, ScanError> {
    let mut out = scan_list("drag", drag_top_level(paths)?, &Limits::default())?;
    if out.skipped_links + out.skipped_special > 0 {
        return Err(ScanError::Links);
    }
    sort(&mut out);
    Ok(out)
}

fn sort(out: &mut Scan) {
    out.items.sort_by(|a, b| a.rel.cmp(&b.rel));
    out.empty_dirs.sort();
}

/// The files of `top`, and of the folders in it, below `root`.
fn scan_list(root: &str, (top, skipped_links): (Vec<TopLevel>, u32), lim: &Limits) -> Result<Scan, ScanError> {
    let mut out = Scan {
        root: Some(root.into()),
        items: Vec::new(),
        empty_dirs: Vec::new(),
        total: 0,
        skipped_links: 0,
        skipped_special: 0,
        unreadable_dirs: 0,
        unreadable_entries: 0,
        dirs_seen: 0,
        dir_bytes: 0,
    };
    out.skipped_links = skipped_links;
    for t in top {
        if t.meta.is_dir() {
            out.dirs_seen += 1;
            walk(t.path, &t.name, 1, &mut out, lim)?;
        } else {
            add(&mut out, t.path.to_path_buf(), t.name, t.meta.len(), lim)?;
        }
    }
    Ok(out)
}

/// The top-level files and folders of a drag, under the names `scan_drag` gives them. No file
/// is opened and no folder is listed.
pub fn drag_items(paths: &[PathBuf]) -> Result<Vec<DragItem>, ScanError> {
    let (top, _) = drag_top_level(paths)?;
    Ok(top.into_iter().map(|t| DragItem { dir: t.meta.is_dir(), name: t.name }).collect())
}

/// One of the paths of a copied or dragged list.
struct TopLevel<'a> {
    path: &'a Path,
    name: String,
    meta: std::fs::Metadata,
}

/// The files and folders of `paths` under names that do not repeat, and the number of symbolic
/// links left out.
fn top_level(paths: &[PathBuf]) -> Result<(Vec<TopLevel<'_>>, u32), ScanError> {
    top_level_as(paths, unique_name, ScanError::Unreadable)
}

/// Like `top_level`, for a drag: links are an error, and the names are those the other machine
/// will use, as it stages a file for each before they arrive.
fn drag_top_level(paths: &[PathBuf]) -> Result<(Vec<TopLevel<'_>>, u32), ScanError> {
    let (top, links) = top_level_as(paths, unique_safe_name, ScanError::Links)?;
    if links > 0 {
        return Err(ScanError::Links);
    }
    if top.is_empty() {
        return Err(ScanError::Unreadable);
    }
    Ok((top, links))
}

/// `unique` makes the names; `special` is the error for what is no file, folder or link.
fn top_level_as(
    paths: &[PathBuf],
    unique: fn(&str, &[String]) -> String,
    special: ScanError,
) -> Result<(Vec<TopLevel<'_>>, u32), ScanError> {
    let (mut out, mut links) = (Vec::new(), 0);
    let mut used: Vec<String> = Vec::new();
    for p in paths {
        let meta = std::fs::symlink_metadata(p).map_err(|_| ScanError::Unreadable)?;
        if meta.file_type().is_symlink() {
            links += 1;
            continue;
        }
        if !meta.is_dir() && !meta.is_file() {
            return Err(special);
        }
        let name = p.file_name().map(|n| n.to_string_lossy().into_owned()).ok_or(ScanError::Unreadable)?;
        let name = unique(&name, &used);
        used.push(name.to_lowercase());
        out.push(TopLevel { path: p, name, meta });
    }
    Ok((out, links))
}

/// `name`, or `stem (n).ext` for the first n that is not in `used` (lower case).
fn unique_name(name: &str, used: &[String]) -> String {
    if !used.contains(&name.to_lowercase()) {
        return name.to_string();
    }
    let (stem, ext) = match name.rfind('.') {
        Some(i) if i > 0 => name.split_at(i),
        _ => (name, ""),
    };
    (1..)
        .map(|n| format!("{stem} ({n}){ext}"))
        .find(|c| !used.contains(&c.to_lowercase()))
        .expect("an unbounded range has a free name")
}

/// `name` as `xfile::safe_component` leaves it, or that with ` (n)` like `unique_name`, and short
/// enough that making it safe again changes nothing.
fn unique_safe_name(name: &str, used: &[String]) -> String {
    // Twice: a name cut short may end in a space or dot.
    let name = xfile::safe_component(&xfile::safe_component(name));
    if !used.contains(&name.to_lowercase()) {
        return name;
    }
    let (stem, ext) = match xfile::split_ext(&name) {
        (stem, ext) if ext.len() <= xfile::MAX_EXT => (stem, ext),
        _ => (name.as_str(), ""),
    };
    (1..)
        .map(|n| {
            let end = format!(" ({n}){ext}");
            let mut room = stem.len().min(xfile::MAX_NAME - end.len());
            while !stem.is_char_boundary(room) {
                room -= 1;
            }
            format!("{}{end}", &stem[..room])
        })
        .find(|c| !used.contains(&c.to_lowercase()))
        .expect("an unbounded range has a free name")
}

fn add(out: &mut Scan, path: PathBuf, rel: String, len: u64, lim: &Limits) -> Result<(), ScanError> {
    if len > lim.file {
        return Err(ScanError::TooLarge(rel.rsplit('/').next().unwrap_or("").to_string()));
    }
    out.total += len;
    if out.total > lim.bytes {
        return Err(ScanError::TooMany);
    }
    if out.items.len() + 1 > lim.files {
        return Err(ScanError::TooMany);
    }
    out.items.push(Item { path, rel, len });
    Ok(())
}

/// Lists `dir` (`rel` is its path inside the root, `depth` its number of components).
/// A sub-folder that cannot be read is left out, and counted.
fn walk(dir: &Path, rel: &str, depth: usize, out: &mut Scan, lim: &Limits) -> Result<(), ScanError> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        out.unreadable_dirs += 1;
        return Ok(());
    };
    let mut any = false; // something below it is sent: it is not an empty folder
    for e in entries {
        let Ok(e) = e else {
            out.unreadable_entries += 1;
            continue;
        };
        let name = e.file_name().to_string_lossy().into_owned();
        let Ok(meta) = std::fs::symlink_metadata(e.path()) else {
            out.unreadable_entries += 1;
            continue;
        };
        let child = if rel.is_empty() { name.clone() } else { format!("{rel}/{name}") };
        if meta.file_type().is_symlink() {
            out.skipped_links += 1;
        } else if meta.is_dir() {
            if depth + 1 > lim.depth {
                return Err(ScanError::TooMany);
            }
            any = true;
            out.dirs_seen += 1;
            if out.dirs_seen > lim.dirs_total {
                return Err(ScanError::TooMany);
            }
            walk(&e.path(), &child, depth + 1, out, lim)?;
        } else if meta.is_file() && !is_junk(&name) {
            if depth + 1 > lim.depth {
                return Err(ScanError::TooMany);
            }
            any = true;
            add(out, e.path(), child, meta.len(), lim)?;
        } else if !meta.is_file() {
            out.skipped_special += 1;
        }
    }
    if !any && !rel.is_empty() {
        if out.empty_dirs.len() + 1 > lim.dirs {
            return Err(ScanError::TooMany);
        }
        out.dir_bytes += rel.len() + 8;
        if out.dir_bytes > lim.dir_bytes {
            return Err(ScanError::TooMany);
        }
        out.empty_dirs.push(rel.to_string());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::xfile::test_dir;
    use std::fs;

    fn put(dir: &Path, rel: &str, len: usize) -> PathBuf {
        let p = dir.join(rel);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(&p, vec![7u8; len]).unwrap();
        p
    }

    #[cfg(unix)]
    #[test]
    fn a_folder_that_cannot_be_read_is_counted() {
        use std::os::unix::fs::PermissionsExt;
        let d = test_dir("scan-unreadable-dir");
        put(&d, "f/a.txt", 1);
        fs::create_dir_all(d.join("f/locked")).unwrap();
        fs::set_permissions(d.join("f/locked"), fs::Permissions::from_mode(0o000)).unwrap();
        let s = scan(&[d.join("f")], true);
        fs::set_permissions(d.join("f/locked"), fs::Permissions::from_mode(0o755)).unwrap();
        let s = s.unwrap();
        assert_eq!((s.items.len(), s.unreadable_dirs), (1, 1));
        let _ = fs::remove_dir_all(d);
    }

    #[test]
    fn scan_clip_takes_files_and_folders_as_top_level_items() {
        let d = test_dir("scan-clip");
        put(&d, "b.txt", 3);
        put(&d, "dir/inner/c.bin", 2);
        fs::create_dir_all(d.join("dir/leer")).unwrap();
        let s = scan_clip(&[d.join("dir"), d.join("b.txt")]).unwrap();
        assert_eq!(s.root.as_deref(), Some("clip"));
        let rels: Vec<_> = s.items.iter().map(|i| i.rel.as_str()).collect();
        assert_eq!(rels, ["b.txt", "dir/inner/c.bin"]);
        assert_eq!(s.empty_dirs, ["dir/leer"]);
        assert_eq!(s.total, 5);
        let _ = fs::remove_dir_all(d);
    }

    #[test]
    fn scan_clip_renames_repeated_top_level_names() {
        let d = test_dir("scan-clip-dup");
        let (a, b) = (put(&d, "x/a.txt", 1), put(&d, "y/a.txt", 2));
        put(&d, "z/f/q", 1);
        put(&d, "w/f/q", 1);
        let s = scan_clip(&[a, b, d.join("z/f"), d.join("w/f")]).unwrap();
        let rels: Vec<_> = s.items.iter().map(|i| i.rel.as_str()).collect();
        assert_eq!(rels, ["a (1).txt", "a.txt", "f (1)/q", "f/q"]);
        let _ = fs::remove_dir_all(d);
    }

    #[test]
    fn scan_clip_of_one_empty_folder() {
        let d = test_dir("scan-clip-empty");
        fs::create_dir_all(d.join("leer")).unwrap();
        let s = scan_clip(&[d.join("leer")]).unwrap();
        assert!(s.items.is_empty());
        assert_eq!(s.empty_dirs, ["leer"]);
        let _ = fs::remove_dir_all(d);
    }

    #[test]
    fn scan_clip_errors() {
        let d = test_dir("scan-clip-err");
        assert_eq!(scan_clip(&[d.join("nope")]), Err(ScanError::Unreadable));
        assert_eq!(scan_clip(&[]), Err(ScanError::Unreadable));
        let _ = fs::remove_dir_all(d);
    }

    #[cfg(unix)]
    #[test]
    fn scan_clip_skips_a_top_level_link() {
        let d = test_dir("scan-clip-link");
        let a = put(&d, "a.txt", 1);
        std::os::unix::fs::symlink(&a, d.join("ln")).unwrap();
        let s = scan_clip(&[d.join("ln"), a]).unwrap();
        assert_eq!((s.items.len(), s.skipped_links), (1, 1));
        assert_eq!(scan_clip(&[d.join("ln")]), Err(ScanError::Unreadable), "nothing is left to send");
        let _ = fs::remove_dir_all(d);
    }

    #[test]
    fn scan_files_without_root() {
        let d = test_dir("scan-files");
        let (a, b) = (put(&d, "b.txt", 3), put(&d, "a.txt", 5));
        let s = scan(&[a.clone(), b.clone()], false).unwrap();
        assert_eq!(s.root, None);
        assert_eq!(s.total, 8);
        let expected = [Item { path: b, rel: "a.txt".into(), len: 5 }, Item { path: a, rel: "b.txt".into(), len: 3 }];
        assert_eq!(s.items, expected);
        let _ = fs::remove_dir_all(d);
    }

    #[test]
    fn scan_folder_keeps_relative_paths_sorted() {
        let d = test_dir("scan-folder");
        put(&d, "사진/b.jpg", 2);
        put(&d, "사진/sub/a.jpg", 1);
        put(&d, "사진/a.jpg", 4);
        let s = scan(&[d.join("사진")], true).unwrap();
        assert_eq!(s.root.as_deref(), Some("사진"));
        let rels: Vec<_> = s.items.iter().map(|i| i.rel.as_str()).collect();
        assert_eq!(rels, ["a.jpg", "b.jpg", "sub/a.jpg"]);
        assert_eq!(s.total, 7);
        let _ = fs::remove_dir_all(d);
    }

    #[cfg(unix)]
    #[test]
    fn scan_skips_symlinks_and_counts_them() {
        let d = test_dir("scan-links");
        put(&d, "f/real.txt", 1);
        std::os::unix::fs::symlink(d.join("f/real.txt"), d.join("f/link.txt")).unwrap();
        std::os::unix::fs::symlink(&d, d.join("f/loop")).unwrap();
        let s = scan(&[d.join("f")], true).unwrap();
        assert_eq!(s.items.len(), 1);
        assert_eq!(s.skipped_links, 2);
        let _ = fs::remove_dir_all(d);
    }

    #[test]
    fn scan_leaves_out_junk_files_in_folders_only() {
        let d = test_dir("scan-junk");
        put(&d, "f/.DS_Store", 1);
        put(&d, "f/Thumbs.db", 1);
        put(&d, "f/a.txt", 1);
        let s = scan(&[d.join("f")], true).unwrap();
        assert_eq!(s.items.len(), 1);
        let picked = scan(&[d.join("f/.DS_Store")], false).unwrap();
        assert_eq!(picked.items.len(), 1, "a file the user picked is sent whatever its name");
        let _ = fs::remove_dir_all(d);
    }

    #[test]
    fn scan_reports_empty_folders() {
        let d = test_dir("scan-empty");
        put(&d, "f/a.txt", 1);
        fs::create_dir_all(d.join("f/empty/deeper")).unwrap();
        fs::create_dir_all(d.join("f/also")).unwrap();
        let s = scan(&[d.join("f")], true).unwrap();
        assert_eq!(s.empty_dirs, ["also", "empty/deeper"]);
        let _ = fs::remove_dir_all(d);
    }

    #[test]
    fn a_folder_holding_only_junk_or_links_is_reported_as_empty() {
        let d = test_dir("scan-junkdir");
        put(&d, "f/a.txt", 1);
        put(&d, "f/only-junk/.DS_Store", 1);
        let s = scan(&[d.join("f")], true).unwrap();
        assert_eq!(s.empty_dirs, ["only-junk"]);
        assert_eq!(s.items.len(), 1);
        let _ = fs::remove_dir_all(d);
    }

    #[test]
    fn scan_folder_that_is_a_file_is_unreadable_and_so_is_a_missing_path() {
        let d = test_dir("scan-bad");
        let f = put(&d, "a.txt", 1);
        assert_eq!(scan(std::slice::from_ref(&f), true), Err(ScanError::Unreadable));
        assert_eq!(
            scan(std::slice::from_ref(&d), false),
            Err(ScanError::Unreadable),
            "a folder where files are expected"
        );
        assert_eq!(scan(&[d.join("nope")], false), Err(ScanError::Unreadable));
        assert_eq!(scan(&[], false), Err(ScanError::Unreadable));
        let _ = fs::remove_dir_all(d);
    }

    #[test]
    fn scan_too_many_files_or_folders() {
        let d = test_dir("scan-many");
        for i in 0..4 {
            put(&d, &format!("f/{i}.txt"), 1);
        }
        let lim = Limits { files: 3, ..Limits::default() };
        assert_eq!(scan_with(&[d.join("f")], true, lim), Err(ScanError::TooMany));
        let d2 = test_dir("scan-many-dirs");
        for i in 0..3 {
            fs::create_dir_all(d2.join(format!("f/e{i}"))).unwrap();
        }
        let lim = Limits { dirs: 2, ..Limits::default() };
        assert_eq!(scan_with(&[d2.join("f")], true, lim), Err(ScanError::TooMany));
        let _ = fs::remove_dir_all(d);
        let _ = fs::remove_dir_all(d2);
    }

    #[test]
    fn scan_file_or_total_over_the_limit_is_too_large() {
        let d = test_dir("scan-large");
        let big = d.join("big.bin");
        fs::File::create(&big).unwrap().set_len(MAX_FILE + 1).unwrap(); // sparse
        assert_eq!(scan(&[big], false), Err(ScanError::TooLarge("big.bin".into())));
        put(&d, "f/a", 6);
        put(&d, "f/b", 6);
        let lim = Limits { bytes: 10, ..Limits::default() };
        assert_eq!(
            scan_with(&[d.join("f")], true, lim),
            Err(ScanError::TooMany),
            "reads as 'too many files or too big'"
        );
        let _ = fs::remove_dir_all(d);
    }

    #[test]
    fn scan_counts_every_folder_not_only_empty_ones() {
        let d = test_dir("scan-alldirs");
        put(&d, "f/a/1.txt", 1);
        put(&d, "f/b/1.txt", 1);
        put(&d, "f/c/1.txt", 1);
        let lim = Limits { dirs_total: 2, ..Limits::default() };
        assert_eq!(scan_with(&[d.join("f")], true, lim), Err(ScanError::TooMany));
        let lim = Limits { dirs_total: 3, ..Limits::default() };
        assert!(scan_with(&[d.join("f")], true, lim).is_ok());
        let _ = fs::remove_dir_all(d);
    }

    #[test]
    fn scan_refuses_an_offer_that_would_not_fit_a_message() {
        let d = test_dir("scan-offerbytes");
        for i in 0..3 {
            fs::create_dir_all(d.join(format!("f/{i}-{}", "x".repeat(20)))).unwrap();
        }
        let lim = Limits { dir_bytes: 50, ..Limits::default() };
        assert_eq!(scan_with(&[d.join("f")], true, lim), Err(ScanError::TooMany));
        let _ = fs::remove_dir_all(d);
    }

    #[test]
    fn scan_too_deep() {
        let d = test_dir("scan-deep");
        put(&d, "f/a/b/c.txt", 1);
        let lim = Limits { depth: 2, ..Limits::default() };
        assert_eq!(scan_with(&[d.join("f")], true, lim), Err(ScanError::TooMany), "a/b/c.txt is 3 deep");
        let lim = Limits { depth: 3, ..Limits::default() };
        assert!(scan_with(&[d.join("f")], true, lim).is_ok());
        let _ = fs::remove_dir_all(d);
    }

    #[test]
    fn drag_items_match_the_scan() {
        let d = test_dir("drag-items");
        let (a, b) = (put(&d, "x/a.txt", 1), put(&d, "y/a.txt", 2));
        fs::create_dir_all(d.join("x/d")).unwrap(); // empty: it must still be one of the names
        let paths = [a, b, d.join("x/d")];
        let items = drag_items(&paths).unwrap();
        let got: Vec<_> = items.iter().map(|i| (i.name.as_str(), i.dir)).collect();
        assert_eq!(got, [("a.txt", false), ("a (1).txt", false), ("d", true)]);
        let s = scan_drag(&paths).unwrap();
        assert_eq!(s.root.as_deref(), Some("drag"));
        let scanned: std::collections::BTreeSet<&str> = s
            .items
            .iter()
            .map(|i| i.rel.as_str())
            .chain(s.empty_dirs.iter().map(String::as_str))
            .map(|r| r.split('/').next().unwrap())
            .collect();
        assert_eq!(scanned, items.iter().map(|i| i.name.as_str()).collect());
        assert_eq!(drag_items(&[d.join("nope")]), Err(ScanError::Unreadable));
        assert_eq!(drag_items(&[]), Err(ScanError::Unreadable));
        let _ = fs::remove_dir_all(d);
    }

    #[cfg(unix)]
    #[test]
    fn a_drag_with_a_link_or_special_file_is_refused_whole() {
        let d = test_dir("drag-lnk");
        let a = put(&d, "a.txt", 1);
        put(&d, "f/b", 1);
        std::os::unix::fs::symlink(&a, d.join("ln")).unwrap();
        let _socket = std::os::unix::net::UnixListener::bind(d.join("s")).unwrap();
        for special in ["ln", "s"] {
            let paths = [a.clone(), d.join(special)];
            assert_eq!(drag_items(&paths), Err(ScanError::Links), "{special}");
            assert_eq!(scan_drag(&paths), Err(ScanError::Links), "{special}");
        }
        assert!(scan_drag(&[d.join("f")]).is_ok());
        std::os::unix::fs::symlink(&a, d.join("f/ln")).unwrap();
        assert!(drag_items(&[d.join("f")]).is_ok(), "the early look does not list folders");
        assert_eq!(scan_drag(&[d.join("f")]), Err(ScanError::Links));
        fs::remove_file(d.join("f/ln")).unwrap();
        let _inner = std::os::unix::net::UnixListener::bind(d.join("f/s")).unwrap();
        assert_eq!(scan_drag(&[d.join("f")]), Err(ScanError::Links));
        // Copied files still go without them.
        assert_eq!(scan_clip(&[d.join("f")]).unwrap().items.len(), 1);
        let _ = fs::remove_dir_all(d);
    }

    #[test]
    fn dragged_names_are_unique_once_cleaned() {
        let mut used: Vec<String> = Vec::new();
        let long = "n".repeat(200);
        let spaced = format!("{}{}", "s".repeat(xfile::MAX_NAME - 1), " tail");
        let wide = format!("{}.txt", "가".repeat(100));
        let exts = format!("x.{}", "e".repeat(200));
        for name in
            ["a\\b", "a_b", "A:b", "CON", "_CON", "a.txt", "a.txt", &long, &long, &spaced, &wide, &wide, &exts, &exts]
        {
            let name = unique_safe_name(name, &used);
            assert_eq!(xfile::safe_component(&name), name, "the other machine keeps it");
            assert!(!used.contains(&name.to_lowercase()), "{name}");
            used.push(name.to_lowercase());
        }
        assert_eq!(used[..7], ["a_b", "a_b (1)", "a_b (2)", "_con", "_con (1)", "a.txt", "a (1).txt"]);
    }
}
