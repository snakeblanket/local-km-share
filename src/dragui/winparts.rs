//! The parts of the Windows drag window that need no Windows, so that they are tested anywhere.

use super::{Listing, Reply};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

/// The size of a `DROPFILES`.
const HEADER: u32 = 20;

/// The contents of a `CF_HDROP` block: a `DROPFILES`, then each path (UTF-16) with a NUL, and
/// one more NUL.
pub fn hdrop(paths: impl IntoIterator<Item = Vec<u16>>) -> Vec<u8> {
    // pFiles, pt.x, pt.y, fNC, fWide
    let mut block: Vec<u8> = [HEADER, 0, 0, 0, 1].iter().flat_map(|field| field.to_le_bytes()).collect();
    for path in paths {
        block.extend(path.iter().chain(&[0]).flat_map(|unit| unit.to_le_bytes()));
    }
    block.extend([0, 0]);
    block
}

/// The paths in a `CF_HDROP` block; `None` if they are not UTF-16. In one pass: `DragQueryFileW`
/// looks for each path from the start again, which takes too long for thousands.
pub fn hdrop_paths(block: &[u8]) -> Option<Vec<Vec<u16>>> {
    let field = |at: usize| Some(u32::from_le_bytes(block.get(at..at + 4)?.try_into().ok()?));
    if field(16)? == 0 {
        return None;
    }
    let names = block.get(field(0)? as usize..)?;
    let units: Vec<u16> = names.as_chunks().0.iter().map(|unit| u16::from_le_bytes(*unit)).collect();
    Some(units.split(|&unit| unit == 0).take_while(|path| !path.is_empty()).map(<[u16]>::to_vec).collect())
}

/// What becomes of the drag at a change of the mouse or the keyboard.
#[derive(Debug, PartialEq)]
pub enum Next {
    GoOn,
    Drop,
    Cancel,
}

/// `wanted`: the window is neither cancelled nor replaced. A replaced one may not drop either:
/// the cursor is by now where the next drag begins.
pub fn next(wanted: bool, escape: bool, button_down: bool) -> Next {
    if !wanted || escape {
        Next::Cancel
    } else if button_down {
        Next::GoOn
    } else {
        Next::Drop
    }
}

/// Whether the files were dropped, and so must stay. `performed`: the drag ended in a drop, which
/// the target says had this `effect`. It may name another than the copy allowed and still read the
/// files.
pub fn taken(performed: bool, effect: u32) -> bool {
    performed && effect != 0 // DROPEFFECT_NONE
}

/// A small horizontal step from `x` that a screen from `left` to `right` has room for.
pub fn step(x: i32, left: i32, right: i32) -> i32 {
    if x - left < right - x {
        2
    } else {
        -2
    }
}

/// The reply to a probe, given once by whoever comes first.
#[derive(Clone)]
pub struct Answer(Arc<Mutex<Option<Reply>>>);

impl Answer {
    /// Without an answer before, it is `None` after `wait`, whatever the drag window's thread is
    /// doing: the application dragged from provides the files, and may hang.
    pub fn within(wait: Duration, reply: Reply) -> Answer {
        let answer = Answer(Arc::new(Mutex::new(Some(reply))));
        let late = answer.clone();
        let timer = thread::Builder::new().name("drag-probe-end".into()).spawn(move || {
            thread::sleep(wait);
            late.give(None);
        });
        if timer.is_err() {
            answer.give(None);
        }
        answer
    }

    /// Whether this was the answer.
    pub fn give(&self, found: Option<Vec<PathBuf>>) -> bool {
        // All paths are there already.
        let found = found.and_then(|paths| {
            Some(Listing { first: paths.first()?.clone(), count: paths.len(), paths: Box::new(|| Some(paths)) })
        });
        let reply = self.0.lock().unwrap().take();
        reply.map(|reply| reply(found)).is_some()
    }

    pub fn awaited(&self) -> bool {
        self.0.lock().unwrap().is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    #[test]
    fn hdrop_layout() {
        let wide = |s: &str| s.encode_utf16().collect::<Vec<u16>>();
        let block = hdrop([wide("C:\\가"), wide("D")]);
        assert_eq!(block[..20], [20, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0]);
        let units: Vec<u16> = block[20..].chunks(2).map(|b| u16::from_le_bytes([b[0], b[1]])).collect();
        assert_eq!(String::from_utf16(&units).unwrap(), "C:\\가\0D\0\0");
    }

    #[test]
    fn hdrop_is_read_back() {
        let wide = |s: &str| s.encode_utf16().collect::<Vec<u16>>();
        let paths = vec![wide("C:\\가 나\\a.txt"), wide("D")];
        let block = hdrop(paths.clone());
        assert_eq!(hdrop_paths(&block), Some(paths.clone()));
        let longer = [block.clone(), vec![7; 9]].concat(); // memory is rounded up
        assert_eq!(hdrop_paths(&longer), Some(paths));
        assert_eq!(hdrop_paths(&hdrop([])), Some(vec![]));
        assert_eq!(hdrop_paths(&block[..10]), None);
        let mut ansi = block;
        ansi[16] = 0;
        assert_eq!(hdrop_paths(&ansi), None);
    }

    #[test]
    fn thousands_of_files_are_read_well_within_the_wait() {
        let block = hdrop((0..5_000).map(|_| vec![0x61; 200]));
        let start = std::time::Instant::now();
        assert_eq!(hdrop_paths(&block).unwrap().len(), 5_000);
        assert!(start.elapsed() < Duration::from_millis(1000), "{:?}", start.elapsed());
    }

    #[test]
    fn a_drag_ends_with_the_button_or_when_unwanted() {
        assert_eq!(next(true, false, true), Next::GoOn);
        assert_eq!(next(true, false, false), Next::Drop);
        assert_eq!(next(true, true, true), Next::Cancel);
        // Esc and the button's release seen at once: nothing is dropped.
        assert_eq!(next(true, true, false), Next::Cancel);
        assert_eq!(next(false, false, true), Next::Cancel);
        assert_eq!(next(false, false, false), Next::Cancel);
    }

    #[test]
    fn a_performed_drop_is_taken_whatever_its_effect() {
        for effect in [1, 2, 4, 0x8000_0000] {
            assert!(taken(true, effect), "{effect}");
            assert!(!taken(false, effect), "{effect}");
        }
        assert!(!taken(true, 0));
    }

    #[test]
    fn a_step_stays_on_the_screen() {
        for (x, left, right) in [(0, 0, 1920), (1919, 0, 1920), (-1920, -1920, 0), (-1, -1920, 0), (960, 0, 1920)] {
            let to = x + step(x, left, right);
            assert!(to != x && (left..right).contains(&to), "{x}");
        }
    }

    #[test]
    fn an_answer_is_given_once_and_in_time() {
        let (tx, rx) = mpsc::channel();
        let ask = |wait| {
            let tx = tx.clone();
            Answer::within(
                Duration::from_millis(wait),
                Box::new(move |found| tx.send(found.and_then(|l| (l.paths)())).unwrap()),
            )
        };
        let found = Some(vec![PathBuf::from("/a")]);
        let answer = ask(100);
        assert!(answer.awaited());
        assert!(answer.give(found.clone()));
        assert!(!answer.awaited() && !answer.give(None));
        assert_eq!(rx.recv_timeout(Duration::from_secs(5)), Ok(found.clone()));
        assert!(rx.recv_timeout(Duration::from_millis(300)).is_err());

        let answer = ask(50);
        assert_eq!(rx.recv_timeout(Duration::from_secs(5)), Ok(None));
        assert!(!answer.give(found));
        assert!(rx.recv_timeout(Duration::from_millis(100)).is_err());
    }
}
