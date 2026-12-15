//! Detach keys: the key sequence that ends an attach (or exec) session with a terminal while the
//! process keeps running (`ctrl-p,ctrl-q` by default), as Moby parses (`term.ToBytes`) and
//! scans for them.

/// Moby's default detach keys.
pub const DEFAULT: &str = "ctrl-p,ctrl-q";

/// The `ctrl-` keys in the order of their codes (`ctrl-@` is 0, `ctrl-a` 1, …, `ctrl-_` 31).
const CTRL_KEYS: &[&str] = &[
    "ctrl-@", "ctrl-a", "ctrl-b", "ctrl-c", "ctrl-d", "ctrl-e", "ctrl-f", "ctrl-g", "ctrl-h",
    "ctrl-i", "ctrl-j", "ctrl-k", "ctrl-l", "ctrl-m", "ctrl-n", "ctrl-o", "ctrl-p", "ctrl-q",
    "ctrl-r", "ctrl-s", "ctrl-t", "ctrl-u", "ctrl-v", "ctrl-w", "ctrl-x", "ctrl-y", "ctrl-z",
    "ctrl-[", "ctrl-\\", "ctrl-]", "ctrl-^", "ctrl-_",
];

/// Parses a detach key specification (`ctrl-p,ctrl-q`, `a,ctrl-c`, …) into the bytes to look
/// for. Empty means the default.
pub fn parse(keys: &str) -> Result<Vec<u8>, String> {
    let keys = if keys.is_empty() { DEFAULT } else { keys };
    keys.split(',')
        .map(|key| {
            if let &[byte] = key.as_bytes() {
                return Ok(byte);
            }
            CTRL_KEYS
                .iter()
                .position(|ctrl| *ctrl == key)
                .and_then(|code| u8::try_from(code).ok())
                .ok_or_else(|| format!("Invalid detach keys ({keys}) provided"))
        })
        .collect()
}

/// Finds detach keys in a client's input. Bytes that may start the sequence are held back until
/// it is clear whether they do; if not, they are passed on.
#[derive(Debug, Clone)]
pub struct Scanner {
    keys: Vec<u8>,
    /// How many bytes of `keys` the input matched last.
    matched: usize,
}

/// What [`Scanner::feed`] found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Scanned {
    /// The input to pass on to the process.
    pub forward: Vec<u8>,
    /// The complete sequence was typed: detach (after forwarding `forward`).
    pub detach: bool,
}

impl Scanner {
    #[must_use]
    pub fn new(keys: Vec<u8>) -> Self {
        Self { keys, matched: 0 }
    }

    pub fn feed(&mut self, input: &[u8]) -> Scanned {
        let mut forward = Vec::with_capacity(input.len());
        if self.keys.is_empty() {
            forward.extend_from_slice(input);
            return Scanned {
                forward,
                detach: false,
            };
        }
        for &byte in input {
            if byte == self.keys[self.matched] {
                self.matched += 1;
                if self.matched == self.keys.len() {
                    self.matched = 0;
                    return Scanned {
                        forward,
                        detach: true,
                    };
                }
                continue;
            }
            // Not the sequence after all: pass on what was held back.
            forward.extend_from_slice(&self.keys[..self.matched]);
            self.matched = 0;
            if byte == self.keys[0] {
                self.matched = 1;
                if self.keys.len() == 1 {
                    self.matched = 0;
                    return Scanned {
                        forward,
                        detach: true,
                    };
                }
            } else {
                forward.push(byte);
            }
        }
        Scanned {
            forward,
            detach: false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_like_moby() {
        assert_eq!(parse(""), Ok(vec![16, 17]));
        assert_eq!(parse("ctrl-p,ctrl-q"), Ok(vec![16, 17]));
        assert_eq!(parse("a,ctrl-@,ctrl-\\,ctrl-_"), Ok(vec![b'a', 0, 28, 31]));
        assert_eq!(parse("ctrl-x,x"), Ok(vec![24, b'x']));
        assert_eq!(
            parse("ctrl-P"),
            Err("Invalid detach keys (ctrl-P) provided".to_owned())
        );
        assert!(parse("ctrl-p,").is_err());
        assert!(parse("ab").is_err());
    }

    #[test]
    fn detaches_on_the_sequence_across_reads() {
        let mut scanner = Scanner::new(parse("").expect("default"));
        assert_eq!(
            scanner.feed(b"ls\x10"),
            Scanned {
                forward: b"ls".to_vec(),
                detach: false
            }
        );
        assert_eq!(
            scanner.feed(b"\x11rest"),
            Scanned {
                forward: Vec::new(),
                detach: true
            }
        );
    }

    #[test]
    fn passes_on_a_partial_sequence() {
        let mut scanner = Scanner::new(parse("").expect("default"));
        assert_eq!(scanner.feed(b"\x10").forward, b"");
        assert_eq!(
            scanner.feed(b"x"),
            Scanned {
                forward: b"\x10x".to_vec(),
                detach: false
            }
        );
        // A repeated first key starts the match again.
        assert_eq!(scanner.feed(b"\x10\x10").forward, b"\x10");
        assert!(scanner.feed(b"\x11").detach);
    }

    #[test]
    fn single_key_sequences() {
        let mut scanner = Scanner::new(parse("ctrl-a").expect("valid"));
        assert_eq!(
            scanner.feed(b"ab\x01c"),
            Scanned {
                forward: b"ab".to_vec(),
                detach: true
            }
        );
    }
}
