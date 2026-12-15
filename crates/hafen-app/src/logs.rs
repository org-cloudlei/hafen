//! Turns a container's raw log chunks (`ContainerService.Logs`) into lines for the log view.
//!
//! Chunks carry the bytes of one stream and may end mid-line; each stream keeps its own partial
//! line, so interleaved stdout and stderr never mix within a line.

use hafen_ui::log_view::{Level, Line};

/// The log tab shows at most this many lines (the oldest go first).
pub(crate) const CAPACITY: usize = 5_000;
/// Entries requested from the end of the log when the tab opens.
pub(crate) const TAIL: u32 = 1_000;
/// A partial line longer than this is shown as a line of its own.
const MAX_PARTIAL: usize = 64 * 1024;

/// Joins chunks into lines, per stream.
#[derive(Debug, Default)]
pub(crate) struct Assembler {
    /// Unfinished line of stdout (0) and stderr (1).
    partial: [Vec<u8>; 2],
}

impl Assembler {
    /// The complete lines in `data`, after what earlier chunks of the same stream left over.
    pub(crate) fn push(&mut self, data: &[u8], stderr: bool) -> Vec<Line> {
        let partial = &mut self.partial[usize::from(stderr)];
        let mut out = Vec::new();
        let mut rest = data;
        while let Some(end) = rest.iter().position(|&b| b == b'\n') {
            partial.extend_from_slice(&rest[..end]);
            out.push(line(partial, stderr));
            partial.clear();
            rest = &rest[end + 1..];
        }
        partial.extend_from_slice(rest);
        if partial.len() > MAX_PARTIAL {
            out.push(line(partial, stderr));
            partial.clear();
        }
        out
    }

    /// What is left without a final newline (the stream ended).
    pub(crate) fn finish(&mut self) -> Vec<Line> {
        let mut out = Vec::new();
        for (i, partial) in self.partial.iter_mut().enumerate() {
            if !partial.is_empty() {
                out.push(line(partial, i == 1));
                partial.clear();
            }
        }
        out
    }
}

fn line(bytes: &[u8], stderr: bool) -> Line {
    let bytes = bytes.strip_suffix(b"\r").unwrap_or(bytes);
    // Tabs would be drawn as nothing in a single-line row.
    let text = String::from_utf8_lossy(bytes).replace('\t', "    ");
    Line {
        time: "".into(),
        level: if stderr { Level::Stderr } else { Level::Stdout },
        text: text.into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn texts(lines: &[Line]) -> Vec<(String, Level)> {
        lines
            .iter()
            .map(|l| (l.text.to_string(), l.level))
            .collect()
    }

    #[test]
    fn joins_split_lines_per_stream() {
        let mut a = Assembler::default();
        assert_eq!(a.push(b"hel", false).len(), 0);
        assert_eq!(a.push(b"oops ", true).len(), 0);
        assert_eq!(
            texts(&a.push(b"lo\r\nworld\npart", false)),
            [
                ("hello".to_owned(), Level::Stdout),
                ("world".to_owned(), Level::Stdout)
            ]
        );
        assert_eq!(
            texts(&a.push(b"failed\n", true)),
            [("oops failed".to_owned(), Level::Stderr)]
        );
        assert_eq!(texts(&a.finish()), [("part".to_owned(), Level::Stdout)]);
        assert_eq!(a.finish().len(), 0);
    }

    #[test]
    fn invalid_utf8_and_tabs_are_shown_and_huge_lines_are_cut() {
        let mut a = Assembler::default();
        assert_eq!(
            texts(&a.push(b"a\tb \xff\n", false)),
            [("a    b \u{fffd}".to_owned(), Level::Stdout)]
        );
        let big = vec![b'x'; MAX_PARTIAL + 1];
        let lines = a.push(&big, false);
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].text.len(), MAX_PARTIAL + 1);
    }
}
