//! RTF on the system clipboard, the one format arboard cannot carry.
//!
//! `read_rtf` returns the RTF of the current clipboard item, if it has one. `append_rtf` adds
//! an RTF form to the item that was just written, without clearing the formats already there.

/// Windows terminates the clipboard's RTF text with NUL bytes; they are not part of the RTF.
#[allow(dead_code)] // only Windows needs it
pub fn trim_trailing_nuls(data: &[u8]) -> &[u8] {
    let end = data.iter().rposition(|b| *b != 0).map_or(0, |i| i + 1);
    &data[..end]
}

#[cfg(windows)]
mod imp {
    use clipboard_win::{raw, Clipboard};

    const ATTEMPTS: usize = 10; // another program may hold the clipboard for a moment

    fn format() -> Result<u32, String> {
        raw::register_format("Rich Text Format").map(|f| f.get()).ok_or_else(|| "cannot register the RTF format".into())
    }

    pub fn read_rtf() -> Option<Vec<u8>> {
        let fmt = format().ok()?;
        let _open = Clipboard::new_attempts(ATTEMPTS).ok()?;
        if !raw::is_format_avail(fmt) {
            return None;
        }
        let mut out = Vec::new();
        raw::get_vec(fmt, &mut out).ok()?;
        let rtf = super::trim_trailing_nuls(&out);
        (!rtf.is_empty()).then(|| rtf.to_vec())
    }

    pub fn append_rtf(data: &[u8]) -> Result<(), String> {
        let fmt = format()?;
        let _open = Clipboard::new_attempts(ATTEMPTS).map_err(|e| e.to_string())?;
        let mut bytes = data.to_vec();
        bytes.push(0);
        raw::set_without_clear(fmt, &bytes).map_err(|e| e.to_string())
    }
}

#[cfg(target_os = "macos")]
mod imp {
    use objc2::rc::autoreleasepool;
    use objc2_app_kit::{NSPasteboard, NSPasteboardTypeRTF};
    use objc2_foundation::{NSArray, NSData};

    // The clipboard worker is a long-lived thread without a pool of its own: without these,
    // what Cocoa autoreleases here would pile up until the thread ends.
    pub fn read_rtf() -> Option<Vec<u8>> {
        autoreleasepool(|_| {
            let pb = NSPasteboard::generalPasteboard();
            let data = unsafe { pb.dataForType(NSPasteboardTypeRTF) }?;
            let rtf = data.to_vec();
            (!rtf.is_empty()).then_some(rtf)
        })
    }

    pub fn append_rtf(data: &[u8]) -> Result<(), String> {
        autoreleasepool(|_| append(data))
    }

    fn append(data: &[u8]) -> Result<(), String> {
        let pb = NSPasteboard::generalPasteboard();
        // Add the type to the current item; `setData:forType:` alone would also work only
        // once the type is declared, and declaring through `addTypes` keeps the others.
        let types = unsafe { NSArray::from_slice(&[NSPasteboardTypeRTF]) };
        unsafe { pb.addTypes_owner(&types, None) };
        let bytes = NSData::with_bytes(data);
        if unsafe { pb.setData_forType(Some(&bytes), NSPasteboardTypeRTF) } {
            Ok(())
        } else {
            Err("the pasteboard refused the RTF data".into())
        }
    }
}

#[cfg(not(any(windows, target_os = "macos")))]
mod imp {
    pub fn read_rtf() -> Option<Vec<u8>> {
        None
    }
    pub fn append_rtf(_: &[u8]) -> Result<(), String> {
        Err("unsupported".into())
    }
}

pub use imp::{append_rtf, read_rtf};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trim_trailing_nuls_removes_only_trailing_zeros() {
        assert_eq!(trim_trailing_nuls(b"{\\rtf1}\0\0"), b"{\\rtf1}");
        assert_eq!(trim_trailing_nuls(b"a\0b"), b"a\0b");
        assert_eq!(trim_trailing_nuls(b"\0\0"), b"");
        assert_eq!(trim_trailing_nuls(b""), b"");
    }

    /// Needs a real clipboard (and changes it): run by hand with `cargo test -- --ignored`.
    #[test]
    #[ignore]
    fn rtf_roundtrip_through_the_real_clipboard() {
        let mut cb = arboard::Clipboard::new().unwrap();
        // The order the clipboard worker uses: text and HTML first, then RTF added.
        cb.set().html("<b>hi</b>", Some("plain")).unwrap();
        let rtf: &[u8] = br"{\rtf1\ansi hi}";
        append_rtf(rtf).unwrap();
        assert_eq!(read_rtf().as_deref(), Some(rtf));
        assert_eq!(cb.get_text().unwrap(), "plain", "the text survived the RTF being added");
        assert!(cb.get().html().unwrap().contains("<b>hi</b>"), "so did the HTML");
    }
}
