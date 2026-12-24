//! Throwaway: does the drag and drop design work on this OS?
//! `dragspike read` | `dragspike drag [--delay <seconds>]`

#[cfg(target_os = "macos")]
#[path = "mac.rs"]
mod os;
#[cfg(windows)]
#[path = "win.rs"]
mod os;

use std::path::PathBuf;

/// The two items of a test drag. Nothing is created here: that is the point of the test.
fn planned_paths() -> (PathBuf, PathBuf) {
    let run = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
    let dir = std::env::temp_dir().join("dragspike").join(run.to_string());
    (dir.join("late.txt"), dir.join("late-folder"))
}

/// What the transfer would have written by the time the drop is let through.
fn create_files(file: &std::path::Path, folder: &std::path::Path) -> std::io::Result<()> {
    std::fs::create_dir_all(folder)?;
    std::fs::write(file, "dragspike: this file was created after the drag started\n")?;
    std::fs::write(folder.join("inside.txt"), "dragspike: inside the folder\n")
}

/// Ctrl+C, a closed terminal or a panic must not leave the injected button down.
fn lift_on_exit() {
    ctrlc::set_handler(|| {
        os::lift();
        std::process::exit(1);
    })
    .expect("signal handler");
    let before = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        os::lift();
        before(info);
    }));
}

static EARLY: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// The paths of this drag; created already in a `--early` run.
fn prepared_paths() -> (PathBuf, PathBuf) {
    let (file, folder) = planned_paths();
    if EARLY.load(std::sync::atomic::Ordering::SeqCst) {
        create_files(&file, &folder).expect("create");
    } else if std::env::args().any(|a| a == "--placeholder") {
        // Empty stand-ins while hovering; the contents arrive before the drop.
        std::fs::create_dir_all(&folder).expect("folder");
        std::fs::write(&file, "").expect("file");
    }
    (file, folder)
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let delay = args
        .iter()
        .position(|a| a == "--delay")
        .and_then(|i| args.get(i + 1))
        .and_then(|s| s.parse().ok())
        .unwrap_or(0u64);
    match args.first().map(String::as_str) {
        Some("read") => os::read(),
        Some("drag") => {
            lift_on_exit();
            // Control run: the files are there from the start.
            EARLY.store(args.iter().any(|a| a == "--early"), std::sync::atomic::Ordering::SeqCst);
            os::drag(delay)
        }
        _ => eprintln!("usage: dragspike read | dragspike drag [--delay <seconds>]"),
    }
}
