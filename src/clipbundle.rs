//! A clipboard item as it travels: the text plus its HTML and RTF forms, with the limits
//! and the conversions to and from the wire items. No clipboard access here.

use crate::protocol::{ClipItem, Msg, FMT_HTML, FMT_RTF, FMT_TEXT, MAX_CLIPBOARD, MAX_CLIPBOARD_RICH};

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Bundle {
    pub text: String,
    /// An HTML fragment (the inside of `<body>`), never a whole document.
    pub html: Option<String>,
    /// RTF as raw bytes (not necessarily UTF-8).
    pub rtf: Option<Vec<u8>>,
}

impl Bundle {
    /// Whether there is any formatting besides the text.
    pub fn is_rich(&self) -> bool {
        self.html.is_some() || self.rtf.is_some()
    }

    /// Applies the limits: `None` if the text is empty or over `MAX_CLIPBOARD`; empty HTML and
    /// RTF count as absent; over `MAX_CLIPBOARD_RICH` in total, only the text stays.
    pub fn fit(mut self) -> Option<Bundle> {
        if self.text.is_empty() || self.text.len() > MAX_CLIPBOARD {
            return None;
        }
        self.html = self.html.filter(|h| !h.is_empty());
        self.rtf = self.rtf.filter(|r| !r.is_empty());
        let total =
            self.text.len() + self.html.as_ref().map_or(0, |h| h.len()) + self.rtf.as_ref().map_or(0, |r| r.len());
        if total > MAX_CLIPBOARD_RICH {
            self.html = None;
            self.rtf = None;
        }
        Some(self)
    }

    /// The message to send: the plain one without formatting, else `ClipboardRich` (text first).
    pub fn to_msg(&self) -> Msg {
        if !self.is_rich() {
            return Msg::Clipboard { text: self.text.clone() };
        }
        let mut items = vec![ClipItem { format: FMT_TEXT.into(), data: self.text.clone().into_bytes() }];
        if let Some(h) = &self.html {
            items.push(ClipItem { format: FMT_HTML.into(), data: h.clone().into_bytes() });
        }
        if let Some(r) = &self.rtf {
            items.push(ClipItem { format: FMT_RTF.into(), data: r.clone() });
        }
        Msg::ClipboardRich { items }
    }

    /// Reads the wire items: unknown formats are ignored, the first of a repeated format wins,
    /// a missing or unusable text rejects the whole bundle.
    pub fn from_items(items: &[ClipItem]) -> Option<Bundle> {
        let find = |name: &str| items.iter().find(|i| i.format == name).map(|i| i.data.as_slice());
        let text = String::from_utf8(find(FMT_TEXT)?.to_vec()).ok()?;
        let html = find(FMT_HTML).and_then(|d| String::from_utf8(d.to_vec()).ok());
        let rtf = find(FMT_RTF).map(|d| d.to_vec());
        Bundle { text, html, rtf }.fit()
    }
}

/// The inside of `<body ...>` ... `</body>` of an HTML document, with the `<style>` blocks of
/// the part before `<body` put in front (writers like TextEdit keep the formatting there);
/// the input itself when it has no `<body`. Without a closing tag everything after the opening
/// tag is taken.
pub fn html_fragment(doc: &str) -> String {
    let lower = doc.to_ascii_lowercase(); // same byte offsets: only ASCII letters change
    let Some(open) = lower.find("<body") else { return doc.to_string() };
    let Some(gt) = lower[open..].find('>') else { return doc.to_string() };
    let start = open + gt + 1;
    let end = lower[start..].rfind("</body>").map_or(doc.len(), |i| start + i);
    let mut out = String::new();
    let mut at = 0;
    while let Some(i) = lower[at..open].find("<style") {
        let from = at + i;
        let Some(j) = lower[from..open].find("</style>") else { break };
        at = from + j + "</style>".len();
        out.push_str(&doc[from..at]);
    }
    out.push_str(&doc[start..end]);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(t: &str) -> Bundle {
        Bundle { text: t.into(), ..Default::default() }
    }

    #[test]
    fn fit_rejects_empty_and_oversize_text() {
        assert_eq!(text("").fit(), None);
        assert_eq!(text(&"x".repeat(MAX_CLIPBOARD + 1)).fit(), None);
        assert_eq!(text("a").fit(), Some(text("a")));
    }

    #[test]
    fn fit_drops_formats_over_the_rich_limit_but_keeps_text() {
        let b = Bundle { text: "a".into(), html: Some("h".repeat(MAX_CLIPBOARD_RICH)), rtf: Some(vec![1]) };
        assert_eq!(b.fit(), Some(text("a")));
    }

    #[test]
    fn fit_normalizes_empty_html_and_rtf_to_none() {
        let b = Bundle { text: "a".into(), html: Some(String::new()), rtf: Some(vec![]) };
        assert_eq!(b.fit(), Some(text("a")));
    }

    #[test]
    fn to_msg_uses_the_plain_message_without_formats() {
        assert_eq!(text("hi").to_msg(), Msg::Clipboard { text: "hi".into() });
    }

    #[test]
    fn to_msg_uses_rich_with_text_first() {
        let b = Bundle { text: "t".into(), html: Some("<b>t</b>".into()), rtf: Some(vec![0x7b, 0x7d]) };
        let Msg::ClipboardRich { items } = b.to_msg() else { panic!("not rich") };
        let names: Vec<&str> = items.iter().map(|i| i.format.as_str()).collect();
        assert_eq!(names, ["text", "html", "rtf"]);
        assert_eq!(Bundle::from_items(&items), Some(b));
    }

    fn item(f: &str, d: &[u8]) -> ClipItem {
        ClipItem { format: f.into(), data: d.to_vec() }
    }

    #[test]
    fn from_items_requires_text() {
        assert_eq!(Bundle::from_items(&[item("html", b"<b>x</b>")]), None);
        assert_eq!(Bundle::from_items(&[item("text", b""), item("html", b"x")]), None);
        assert_eq!(Bundle::from_items(&[item("text", &[0xff, 0xfe])]), None, "text must be UTF-8");
    }

    #[test]
    fn from_items_ignores_unknown_and_keeps_the_first_duplicate() {
        let b = Bundle::from_items(&[
            item("future", b"?"),
            item("text", b"one"),
            item("text", b"two"),
            item("html", b"<i>a</i>"),
        ])
        .unwrap();
        assert_eq!(b, Bundle { text: "one".into(), html: Some("<i>a</i>".into()), rtf: None });
    }

    #[test]
    fn from_items_keeps_binary_rtf_untouched() {
        let rtf = [0x7b, 0x5c, 0xff, 0x00, 0x7d];
        let b = Bundle::from_items(&[item("text", b"a"), item("rtf", &rtf)]).unwrap();
        assert_eq!(b.rtf.as_deref(), Some(&rtf[..]));
    }

    #[test]
    fn from_items_applies_the_rich_limit() {
        let big = vec![b'x'; MAX_CLIPBOARD_RICH];
        let b = Bundle::from_items(&[item("text", b"a"), item("rtf", &big)]).unwrap();
        assert_eq!(b, text("a"));
    }

    #[test]
    fn html_fragment_takes_the_inside_of_body() {
        let doc =
            "<html><head><meta charset=\"utf-8\"><title>t</title></head><body class=\"a\">안녕 <b>x</b></body></html>";
        assert_eq!(html_fragment(doc), "안녕 <b>x</b>");
    }

    #[test]
    fn html_fragment_keeps_the_style_blocks_of_the_head() {
        // TextEdit and similar writers put the formatting in classes defined in the head.
        let doc = "<html><head><meta charset=\"utf-8\"><STYLE type=\"text/css\">p.p1 {color: red}</STYLE>\
                   <style>span.s1 {font-weight: bold}</style></head><body><p class=\"p1\">x</p></body></html>";
        assert_eq!(
            html_fragment(doc),
            "<STYLE type=\"text/css\">p.p1 {color: red}</STYLE><style>span.s1 {font-weight: bold}</style><p class=\"p1\">x</p>"
        );
    }

    #[test]
    fn html_fragment_is_stable_when_the_system_wraps_it_again() {
        // arboard wraps what it is given in a new document; reading that back must give the
        // same fragment, or the clipboard would look changed and travel back to the sender.
        let doc = "<html><head><style>p {color: red}</style></head><body><p>x</p></body></html>";
        let first = html_fragment(doc);
        let wrapped = format!("<html><head><meta charset=\"utf-8\"></head><body>{first}</body></html>");
        assert_eq!(html_fragment(&wrapped), first);
    }

    #[test]
    fn html_fragment_is_case_insensitive() {
        assert_eq!(html_fragment("<HTML><BODY>x</BODY></HTML>"), "x");
    }

    #[test]
    fn html_fragment_without_body_is_unchanged() {
        assert_eq!(html_fragment("<b>x</b>"), "<b>x</b>");
    }

    #[test]
    fn html_fragment_without_closing_tag_takes_the_rest() {
        assert_eq!(html_fragment("<body>abc"), "abc");
    }
}
