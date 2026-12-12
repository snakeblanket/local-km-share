//! Where received files go and what they are called.
//!
//! The name of a received file comes from the other machine, so it is never used as it is:
//! `sanitize_name` keeps only a safe last path component, and `claim_final` picks a free name
//! in the download folder.

use std::fs::OpenOptions;
use std::io;
use std::path::{Path, PathBuf};

/// Longest file name kept (bytes), well under the 255 of common file systems.
const MAX_NAME: usize = 120;
/// Longest extension kept whole when a name is cut short.
const MAX_EXT: usize = 16;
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
    let stem = cleaned.split('.').next().unwrap_or("");
    let mut out =
        if RESERVED.iter().any(|r| r.eq_ignore_ascii_case(stem)) { format!("_{cleaned}") } else { cleaned.to_string() };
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

/// `("name", ".ext")`; a leading dot alone does not start an extension.
fn split_ext(name: &str) -> (&str, &str) {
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
}
