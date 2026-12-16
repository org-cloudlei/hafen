//! Go's `path/filepath` on Unix, on byte paths: Docker's archive API is defined by what Moby's Go
//! code does with the client's path (cleaning, trailing `/` and `/.`, `Base`, `Split`), and the
//! names in an archive follow from it. Pure logic, tested on the host.

/// Go's `filepath.Clean`: the shortest lexically equivalent path. `..` at the root stays at the
/// root; an empty result is `.`.
#[must_use]
pub fn clean(path: &[u8]) -> Vec<u8> {
    let rooted = path.first() == Some(&b'/');
    let mut parts: Vec<&[u8]> = Vec::new();
    for part in path.split(|&b| b == b'/') {
        match part {
            b"" | b"." => {}
            b".." => {
                if parts.last().is_some_and(|last| *last != b"..") {
                    parts.pop();
                } else if !rooted {
                    parts.push(part);
                }
            }
            name => parts.push(name),
        }
    }
    let mut out = Vec::with_capacity(path.len());
    if rooted {
        out.push(b'/');
    }
    out.extend_from_slice(&parts.join(&b'/'));
    if out.is_empty() {
        out.push(b'.');
    }
    out
}

/// Go's `filepath.Join` of two elements: empty elements are ignored, the result is cleaned.
#[must_use]
pub fn join(a: &[u8], b: &[u8]) -> Vec<u8> {
    match (a.is_empty(), b.is_empty()) {
        (true, true) => Vec::new(),
        (true, false) => clean(b),
        (false, true) => clean(a),
        (false, false) => {
            let mut joined = a.to_vec();
            joined.push(b'/');
            joined.extend_from_slice(b);
            clean(&joined)
        }
    }
}

/// Go's `filepath.Base`: the last element, trailing slashes removed; `.` for an empty path, `/`
/// for the root.
#[must_use]
pub fn base(path: &[u8]) -> Vec<u8> {
    if path.is_empty() {
        return b".".to_vec();
    }
    let trimmed = trim_trailing_slashes(path);
    if trimmed.is_empty() {
        return b"/".to_vec();
    }
    match trimmed.iter().rposition(|&b| b == b'/') {
        Some(at) => trimmed[at + 1..].to_vec(),
        None => trimmed.to_vec(),
    }
}

/// Go's `filepath.Dir`: everything but the last element, cleaned.
#[must_use]
pub fn dir(path: &[u8]) -> Vec<u8> {
    match path.iter().rposition(|&b| b == b'/') {
        Some(at) => clean(&path[..=at]),
        None => b".".to_vec(),
    }
}

/// Go's `filepath.Split`: the directory part (with its trailing slash) and the file name.
#[must_use]
pub fn split(path: &[u8]) -> (&[u8], &[u8]) {
    match path.iter().rposition(|&b| b == b'/') {
        Some(at) => (&path[..=at], &path[at + 1..]),
        None => (&[], path),
    }
}

fn trim_trailing_slashes(path: &[u8]) -> &[u8] {
    let end = path.iter().rposition(|&b| b != b'/').map_or(0, |at| at + 1);
    &path[..end]
}

/// Does `path` end with a separator?
#[must_use]
pub fn has_trailing_separator(path: &[u8]) -> bool {
    path.last() == Some(&b'/')
}

/// Moby's `specifiesCurrentDir`: is the last element `.` (trailing slashes ignored)?
#[must_use]
pub fn specifies_current_dir(path: &[u8]) -> bool {
    base(path) == b"."
}

/// Moby's `archive.PreserveTrailingDotOrSeparator`: `cleaned` with the trailing `/.` or `/` of
/// `original` put back, so the path still asks for a directory.
#[must_use]
pub fn preserve_trailing_dot_or_separator(cleaned: &[u8], original: &[u8]) -> Vec<u8> {
    let mut out = cleaned.to_vec();
    if !specifies_current_dir(&out) && specifies_current_dir(original) {
        if !has_trailing_separator(&out) {
            out.push(b'/');
        }
        out.push(b'.');
    }
    if !has_trailing_separator(&out) && has_trailing_separator(original) {
        out.push(b'/');
    }
    out
}

/// `Join("/", path)` with its trailing `/.` or `/` kept: the absolute path Moby's archive
/// endpoints work on.
#[must_use]
pub fn absolute(path: &[u8]) -> Vec<u8> {
    preserve_trailing_dot_or_separator(&join(b"/", path), path)
}

/// Is clean absolute `path` `root` itself or below it (`filepath.Rel` does not start with `..`)?
#[must_use]
pub fn within(root: &[u8], path: &[u8]) -> bool {
    root == b"/" || path == root || (path.starts_with(root) && path.get(root.len()) == Some(&b'/'))
}

/// Renders a byte path for messages, like Go prints a string.
#[must_use]
pub fn display(path: &[u8]) -> String {
    String::from_utf8_lossy(path).into_owned()
}

/// Renders a byte path quoted, like Go's `%q`.
#[must_use]
pub fn quoted(path: &[u8]) -> String {
    format!("{:?}", display(path))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(bytes: Vec<u8>) -> String {
        String::from_utf8(bytes).expect("utf-8")
    }

    #[test]
    fn clean_matches_go() {
        for (input, expected) in [
            ("", "."),
            ("/", "/"),
            ("//a//b/", "/a/b"),
            ("a/./b/../c", "a/c"),
            ("/../..", "/"),
            ("../../x", "../../x"),
            ("a/../..", ".."),
            ("./", "."),
            ("/a/b/..", "/a"),
        ] {
            assert_eq!(s(clean(input.as_bytes())), expected, "{input:?}");
        }
    }

    #[test]
    fn join_base_dir_split_match_go() {
        assert_eq!(s(join(b"/", b"some/path/")), "/some/path");
        assert_eq!(s(join(b"/", b"../../../etc")), "/etc");
        assert_eq!(s(join(b"/dest", b"/abs")), "/dest/abs");
        assert_eq!(s(join(b"", b"")), "");
        assert_eq!(s(base(b"/a/b/")), "b");
        assert_eq!(s(base(b"/")), "/");
        assert_eq!(s(base(b"")), ".");
        assert_eq!(s(base(b"/a/.")), ".");
        assert_eq!(s(dir(b"/a/b")), "/a");
        assert_eq!(s(dir(b"/a")), "/");
        assert_eq!(s(dir(b"a")), ".");
        assert_eq!(split(b"/etc/passwd"), (&b"/etc/"[..], &b"passwd"[..]));
        assert_eq!(split(b"name"), (&b""[..], &b"name"[..]));
    }

    #[test]
    fn absolute_keeps_what_asks_for_a_directory() {
        for (input, expected) in [
            ("/", "/"),
            (".", "/."),
            ("/.", "/."),
            ("./", "/./"),
            ("/./", "/./"),
            ("bar/quux/./", "/bar/quux/./"),
            ("bar/quux", "/bar/quux"),
            ("bar/quux/", "/bar/quux/"),
            ("bar/quux/.", "/bar/quux/."),
            ("/bar/root/", "/bar/root/"),
            ("../../../../some/path/test", "/some/path/test"),
            ("/etc/passwd/", "/etc/passwd/"),
        ] {
            assert_eq!(s(absolute(input.as_bytes())), expected, "{input:?}");
        }
    }

    #[test]
    fn within_compares_whole_elements() {
        assert!(within(b"/", b"/anything"));
        assert!(within(b"/a", b"/a"));
        assert!(within(b"/a", b"/a/b"));
        assert!(!within(b"/a", b"/ab"));
        assert!(!within(b"/a/b", b"/a"));
    }

    #[test]
    fn quoting_reads_like_go() {
        assert_eq!(quoted(b"/a b"), "\"/a b\"");
        assert_eq!(quoted(b"x\"y"), "\"x\\\"y\"");
    }
}
