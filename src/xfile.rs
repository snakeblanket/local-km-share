//! Where received files go and what they are called.
//!
//! The name of a received file comes from the other machine, so it is never used as it is:
//! `sanitize_name` keeps only a safe last path component, and `claim_final` picks a free name
//! in the download folder.

use std::fs::OpenOptions;
use std::io;
use std::path::{Path, PathBuf};

/// Longest file name kept (bytes), well under the 255 of common file systems.
pub const MAX_NAME: usize = 120;
/// Longest extension kept whole when a name is cut short.
pub const MAX_EXT: usize = 16;
/// Suffix of a file still being received.
const PART_SUFFIX: &str = ".lkvm-part";
const PART_PREFIX: &str = ".localkvm-";

const RESERVED: [&str; 22] = [
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8", "COM9", "LPT1", "LPT2",
    "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
];

/// A safe file name made from `name`: only the last path component (either separator),
/// without control characters or `<>:"|?*`, without trailing dots and spaces, not a Windows
/// device name, at most `MAX_NAME` bytes with the extension kept. `"file"` if nothing is left.
pub fn sanitize_name(name: &str) -> String {
    let last = name.rsplit(['/', '\\']).next().unwrap_or("");
    let cleaned: String =
        last.chars().map(|c| if c.is_control() || "<>:\"|?*".contains(c) { '_' } else { c }).collect();
    let cleaned = cleaned.trim_end_matches(['.', ' ']);
    if cleaned.is_empty() {
        return "file".into();
    }
    let stem = cleaned.split('.').next().unwrap_or("").trim_end();
    let mut out = if is_device(stem) { format!("_{cleaned}") } else { cleaned.to_string() };
    if out.len() > MAX_NAME {
        let (stem, ext) = split_ext(&out);
        let ext = if ext.len() <= MAX_EXT { ext } else { "" };
        let mut end = MAX_NAME - ext.len();
        while !stem.is_char_boundary(end) {
            end -= 1;
        }
        out = format!("{}{ext}", &stem[..end]);
    }
    out
}

/// Whether `stem` (a name without its extension) is a Windows device name, which opens the
/// device instead of making a file: `CON`, `COM1`, `COM¹`, `CONIN$`...
fn is_device(stem: &str) -> bool {
    let base = stem.trim_end_matches(['\u{b9}', '\u{b2}', '\u{b3}']);
    let superscript = base.len() != stem.len();
    RESERVED.iter().any(|r| r.eq_ignore_ascii_case(stem))
        || ["CONIN$", "CONOUT$"].iter().any(|r| r.eq_ignore_ascii_case(stem))
        || (superscript && ["COM", "LPT"].iter().any(|r| r.eq_ignore_ascii_case(base)))
}

/// `("name", ".ext")`; a leading dot alone does not start an extension.
pub fn split_ext(name: &str) -> (&str, &str) {
    match name.rfind('.') {
        Some(i) if i > 0 => name.split_at(i),
        _ => (name, ""),
    }
}

/// The folder received files go to: the Downloads folder, else the home folder, else the
/// temp folder.
pub fn receive_dir() -> PathBuf {
    let home = std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" }).map(PathBuf::from);
    if let Some(home) = home.filter(|h| h.is_dir()) {
        let downloads = home.join("Downloads");
        return if downloads.is_dir() { downloads } else { home };
    }
    std::env::temp_dir()
}

/// Creates an empty file called `name` in `dir`, or `name (1)`, `name (2)`... if that is
/// taken, and returns its path. The empty file keeps the name until the real one replaces it.
pub fn claim_final(dir: &Path, name: &str) -> io::Result<PathBuf> {
    let (stem, ext) = split_ext(name);
    for n in 0..1000 {
        let candidate = if n == 0 { name.to_string() } else { format!("{stem} ({n}){ext}") };
        let path = dir.join(candidate);
        match OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(_) => return Ok(path),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::new(io::ErrorKind::AlreadyExists, "no free file name"))
}

/// `name`, one component of a path from the other machine, made safe with `sanitize_name` (which
/// also turns colons into underscores). A backslash is turned into one here: it never splits a
/// name.
pub fn safe_component(name: &str) -> String {
    sanitize_name(&name.replace('\\', "_"))
}

/// The path components of a relative path from the other machine (`/` separated), each
/// made safe with `safe_component`; `None` if the path is empty, has an
/// empty, `.` or `..` component, or is deeper than `MAX_PATH_DEPTH`.
pub fn safe_components(rel: &str) -> Option<Vec<String>> {
    let parts: Vec<&str> = rel.split('/').collect();
    if parts.len() > crate::protocol::MAX_PATH_DEPTH {
        return None;
    }
    let bad = |p: &&str| p.is_empty() || *p == "." || *p == "..";
    if parts.iter().any(bad) {
        return None;
    }
    Some(parts.iter().map(|p| safe_component(p)).collect())
}

/// Creates a folder called `name` in `parent`, or `name (1)`, `name (2)`... if that is
/// taken, and returns its path. Creating it is what claims the name.
pub fn claim_dir(parent: &Path, name: &str) -> io::Result<PathBuf> {
    for n in 0..1000 {
        let path = parent.join(if n == 0 { name.to_string() } else { format!("{name} ({n})") });
        match std::fs::create_dir(&path) {
            Ok(()) => return Ok(path),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::new(io::ErrorKind::AlreadyExists, "no free folder name"))
}

/// Makes the folders `comps` below `root` (those that exist already are fine, but a file
/// or a symbolic link in the way is an error) and returns the innermost one.
#[cfg(test)]
pub fn ensure_subdir(root: &Path, comps: &[String]) -> io::Result<PathBuf> {
    ensure_subdir_n(root, comps).map(|(p, _)| p)
}

/// Like `ensure_subdir`, and says how many folders it had to make.
pub fn ensure_subdir_n(root: &Path, comps: &[String]) -> io::Result<(PathBuf, usize)> {
    let mut cur = root.to_path_buf();
    let mut made = 0;
    for c in comps {
        cur.push(c);
        match std::fs::symlink_metadata(&cur) {
            Ok(m) if m.is_dir() => {}
            Ok(_) => return Err(io::Error::new(io::ErrorKind::AlreadyExists, "not a folder")),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                std::fs::create_dir(&cur)?;
                made += 1;
            }
            Err(e) => return Err(e),
        }
    }
    Ok((cur, made))
}

/// Names of files that are never sent along with a folder.
pub fn is_junk(name: &str) -> bool {
    [".DS_Store", "Thumbs.db", "desktop.ini"].iter().any(|j| j.eq_ignore_ascii_case(name))
}

/// The temporary file transfer `id` is received into.
pub fn temp_path(dir: &Path, id: u32) -> PathBuf {
    dir.join(format!("{PART_PREFIX}{id}{PART_SUFFIX}"))
}

/// Deletes unfinished received files left in `dir` (only ours: `.localkvm-*.lkvm-part`).
pub fn clean_stale(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for e in entries.flatten() {
        let name = e.file_name();
        let name = name.to_string_lossy();
        if name.starts_with(PART_PREFIX) && name.ends_with(PART_SUFFIX) {
            let _ = std::fs::remove_file(e.path());
        }
    }
}

/// Where files that arrive with the clipboard are kept until they are pasted.
pub fn clip_staging_dir() -> PathBuf {
    std::env::temp_dir().join("LocalKVM-clip")
}

/// Deletes everything in the clipboard staging folder `dir` (the folder itself too).
pub fn clean_clip_staging(dir: &Path) {
    let _ = std::fs::remove_dir_all(dir);
}

/// `p` with links resolved as far as it exists (a file that is gone still has a folder), so
/// two names of one place compare equal: the system hands paths back as `/private/var/...`
/// where the temp folder is `/var/...`.
fn normalize(p: &Path) -> PathBuf {
    let mut rest = Vec::new();
    let mut cur = p.to_path_buf();
    loop {
        if let Ok(mut c) = std::fs::canonicalize(&cur) {
            c.extend(rest.iter().rev());
            return c;
        }
        match (cur.parent().map(Path::to_path_buf), cur.file_name().map(|n| n.to_os_string())) {
            (Some(parent), Some(name)) => {
                rest.push(name);
                cur = parent;
            }
            _ => return p.to_path_buf(),
        }
    }
}

/// A Windows path as it is compared: without the `\\?\` prefix, in lower case, with `\`.
#[cfg_attr(not(windows), allow(dead_code))]
fn windows_key(path: &str) -> String {
    path.trim_start_matches(r"\\?\").replace('/', "\\").to_lowercase()
}

/// Whether `p` is `dir` or below it (by path components, not by text prefix), whichever way
/// the two are spelled (links, and on Windows case and the `\\?\` prefix).
pub fn is_inside(p: &Path, dir: &Path) -> bool {
    if p.starts_with(dir) {
        return true;
    }
    let (p, dir) = (normalize(p), normalize(dir));
    if p.starts_with(&dir) {
        return true;
    }
    cfg!(windows) && PathBuf::from(windows_key(&p.to_string_lossy())).starts_with(windows_key(&dir.to_string_lossy()))
}

/// Whether `p` is in the clipboard staging folder.
pub fn in_clip_staging(p: &Path) -> bool {
    is_inside(p, &clip_staging_dir())
}

#[cfg(test)]
pub fn test_dir(name: &str) -> PathBuf {
    use std::sync::atomic::{AtomicU32, Ordering};
    static N: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "lkvm-xfile-{name}-{}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::SeqCst)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unsafe_paths_keep_only_the_last_part() {
        assert_eq!(sanitize_name("../../x"), "x");
        assert_eq!(sanitize_name("C:\\a\\b.txt"), "b.txt");
        assert_eq!(sanitize_name("/etc/passwd"), "passwd");
        assert_eq!(sanitize_name("dir/"), "file");
    }

    #[test]
    fn dots_spaces_and_empty_names() {
        assert_eq!(sanitize_name("a. "), "a");
        assert_eq!(sanitize_name(""), "file");
        assert_eq!(sanitize_name(".."), "file");
        assert_eq!(sanitize_name("."), "file");
        assert_eq!(sanitize_name(".bashrc"), ".bashrc");
    }

    #[test]
    fn device_names_and_bad_characters() {
        assert_eq!(sanitize_name("CON"), "_CON");
        assert_eq!(sanitize_name("con.txt"), "_con.txt");
        assert_eq!(sanitize_name("Lpt3.tar.gz"), "_Lpt3.tar.gz");
        assert_eq!(sanitize_name("console.txt"), "console.txt");
        assert_eq!(sanitize_name("a\u{0}b\nc<d>e:f\"g|h?i*j"), "a_b_c_d_e_f_g_h_i_j");
    }

    #[test]
    fn long_names_are_cut_but_keep_the_extension() {
        let long = format!("{}.pdf", "a".repeat(200));
        let out = sanitize_name(&long);
        assert!(out.len() <= MAX_NAME, "{}", out.len());
        assert!(out.ends_with(".pdf"));
        // Korean letters are 3 bytes: the cut must fall between letters.
        let korean = format!("{}.hwp", "한".repeat(100));
        let out = sanitize_name(&korean);
        assert!(out.len() <= MAX_NAME && out.ends_with(".hwp"));
        assert!(out.starts_with('한'));
    }

    #[test]
    fn claim_final_numbers_clashes() {
        let dir = test_dir("claim");
        let names: Vec<_> = (0..3).map(|_| claim_final(&dir, "a.pdf").unwrap()).collect();
        let names: Vec<_> = names.iter().map(|p| p.file_name().unwrap().to_string_lossy().into_owned()).collect();
        assert_eq!(names, ["a.pdf", "a (1).pdf", "a (2).pdf"]);
        assert!(dir.join("a (2).pdf").exists());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn claim_final_without_extension() {
        let dir = test_dir("claim-noext");
        claim_final(&dir, "README").unwrap();
        assert_eq!(claim_final(&dir, "README").unwrap().file_name().unwrap(), "README (1)");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn clean_stale_removes_only_our_parts() {
        let dir = test_dir("stale");
        std::fs::write(temp_path(&dir, 7), b"x").unwrap();
        std::fs::write(dir.join("notes.txt"), b"x").unwrap();
        std::fs::write(dir.join("other.lkvm-part"), b"x").unwrap();
        clean_stale(&dir);
        assert!(!temp_path(&dir, 7).exists());
        assert!(dir.join("notes.txt").exists());
        assert!(dir.join("other.lkvm-part").exists());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn safe_components_rejects_traversal_and_odd_paths() {
        for bad in ["", "..", "a/../b", "../a", "/abs/x", "a//b", "a/./b", "a/", "."] {
            assert_eq!(safe_components(bad), None, "{bad:?}");
        }
        let deep = vec!["d"; crate::protocol::MAX_PATH_DEPTH + 1].join("/");
        assert_eq!(safe_components(&deep), None);
        let ok = vec!["d"; crate::protocol::MAX_PATH_DEPTH].join("/");
        assert_eq!(safe_components(&ok).map(|v| v.len()), Some(crate::protocol::MAX_PATH_DEPTH));
        assert_eq!(safe_components("a/b/c.txt"), Some(vec!["a".into(), "b".into(), "c.txt".into()]));
        assert_eq!(safe_components("사진 폴더/문서.pdf"), Some(vec!["사진 폴더".into(), "문서.pdf".into()]));
    }

    #[test]
    fn colons_and_backslashes_are_replaced_not_refused() {
        // macOS stores a Finder name "2026/12/13 회의.pdf" with colons.
        assert_eq!(safe_components("2026:12:13 회의.pdf"), Some(vec!["2026_12_13 회의.pdf".into()]));
        assert_eq!(safe_components("a\\b/c"), Some(vec!["a_b".into(), "c".into()]));
        assert_eq!(
            safe_components("C:/x"),
            Some(vec!["C_".into(), "x".into()]),
            "a drive letter is just a folder name"
        );
    }

    #[test]
    fn safe_components_sanitizes_each_component() {
        assert_eq!(safe_components("CON/aux.txt"), Some(vec!["_CON".into(), "_aux.txt".into()]));
        assert_eq!(safe_components("a/b?.txt"), Some(vec!["a".into(), "b_.txt".into()]));
    }

    #[test]
    fn claim_dir_never_reuses_an_existing_folder() {
        let dir = test_dir("claimdir");
        let first = claim_dir(&dir, "d").unwrap();
        let second = claim_dir(&dir, "d").unwrap();
        let third = claim_dir(&dir, "d").unwrap();
        assert_eq!(first, dir.join("d"));
        assert_eq!(second, dir.join("d (1)"));
        assert_eq!(third, dir.join("d (2)"));
        assert!(first.is_dir() && second.is_dir() && third.is_dir());
        std::fs::write(dir.join("f"), b"x").unwrap();
        assert_eq!(claim_dir(&dir, "f").unwrap(), dir.join("f (1)"), "a file of that name counts too");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn ensure_subdir_creates_nested_folders_inside_root() {
        let root = test_dir("subdir");
        let p = ensure_subdir(&root, &["a".into(), "b".into()]).unwrap();
        assert_eq!(p, root.join("a").join("b"));
        assert!(p.is_dir());
        assert_eq!(ensure_subdir(&root, &["a".into(), "b".into()]).unwrap(), p, "existing folders are fine");
        assert_eq!(ensure_subdir(&root, &[]).unwrap(), root);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn ensure_subdir_n_counts_the_folders_it_made() {
        let root = test_dir("subdir-n");
        let (p, n) = ensure_subdir_n(&root, &["a".into(), "b".into()]).unwrap();
        assert_eq!((p, n), (root.join("a/b"), 2));
        assert_eq!(ensure_subdir_n(&root, &["a".into(), "c".into(), "d".into()]).unwrap().1, 2, "a existed");
        assert_eq!(ensure_subdir_n(&root, &["a".into(), "b".into()]).unwrap().1, 0);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn ensure_subdir_refuses_a_file_in_the_way() {
        let root = test_dir("subdir-file");
        std::fs::write(root.join("a"), b"x").unwrap();
        assert!(ensure_subdir(&root, &["a".into(), "b".into()]).is_err());
        let _ = std::fs::remove_dir_all(root);
    }

    #[cfg(unix)]
    #[test]
    fn ensure_subdir_refuses_a_symlink() {
        let root = test_dir("subdir-link");
        let outside = test_dir("subdir-outside");
        std::os::unix::fs::symlink(&outside, root.join("a")).unwrap();
        assert!(ensure_subdir(&root, &["a".into(), "b".into()]).is_err());
        assert!(!outside.join("b").exists(), "nothing was created through the link");
        let _ = std::fs::remove_dir_all(root);
        let _ = std::fs::remove_dir_all(outside);
    }

    #[test]
    fn more_windows_device_names_are_caught() {
        for bad in ["CONIN$", "conout$.txt", "COM\u{b9}", "LPT\u{b2}.log", "CON .txt", "aux  "] {
            assert!(sanitize_name(bad).starts_with('_'), "{bad:?} -> {:?}", sanitize_name(bad));
        }
        assert_eq!(sanitize_name("CONSOLE.txt"), "CONSOLE.txt");
        assert_eq!(sanitize_name("COM10"), "COM10");
    }

    #[test]
    fn staging_membership_is_by_path_component() {
        let base = std::path::Path::new("/t/LocalKVM-clip");
        assert!(is_inside(base, base));
        assert!(is_inside(&base.join("clip/a.txt"), base));
        assert!(!is_inside(std::path::Path::new("/t/LocalKVM-clip-other/x"), base));
        assert!(!is_inside(std::path::Path::new("/t/x"), base));
        assert!(in_clip_staging(&clip_staging_dir().join("clip")));
        assert!(!in_clip_staging(std::path::Path::new("/definitely/elsewhere")));
    }

    #[cfg(unix)]
    #[test]
    fn staging_membership_survives_links_and_deleted_files() {
        // On macOS the temp folder is /var/... but the system hands paths back as /private/var/...
        let d = test_dir("clip-links");
        let real = d.join("real/stage");
        std::fs::create_dir_all(real.join("clip")).unwrap();
        std::os::unix::fs::symlink(d.join("real"), d.join("alias")).unwrap();
        let via_alias = d.join("alias/stage/clip/a.txt");
        assert!(is_inside(&via_alias, &real), "the same place by another name, file not even there");
        std::fs::write(real.join("clip/a.txt"), b"x").unwrap();
        assert!(is_inside(&via_alias, &real));
        assert!(!is_inside(&d.join("alias/other/a.txt"), &real));
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn windows_paths_compare_without_case_and_the_verbatim_prefix() {
        assert_eq!(windows_key(r"\\?\C:\Users\JiHwan\Temp"), windows_key(r"c:\users\jihwan\temp"));
        assert_ne!(windows_key(r"C:\a"), windows_key(r"C:\b"));
    }

    #[test]
    fn cleaning_the_staging_folder_removes_it_all() {
        let d = test_dir("clip-clean");
        std::fs::create_dir_all(d.join("clip/sub")).unwrap();
        std::fs::write(d.join("clip/sub/a"), b"x").unwrap();
        clean_clip_staging(&d);
        assert!(!d.exists());
        clean_clip_staging(&d); // already gone: fine
    }

    #[test]
    fn is_junk_ignores_case() {
        for j in [".DS_Store", "thumbs.db", "Thumbs.DB", "DESKTOP.INI"] {
            assert!(is_junk(j), "{j}");
        }
        assert!(!is_junk("a.txt") && !is_junk(".gitignore"));
    }
}
