//! Request bodies decoded the way Moby decodes them: one JSON value read with Go's
//! `json.Decoder`, then `Decoder.More` (`httputils.ReadJSON`, `runconfig.loadJSON`).
//!
//! Clients and Moby's integration tests match the error texts, so syntax errors carry the
//! messages of Go's `encoding/json` scanner (`invalid character 'i' looking for beginning of
//! object key string`) and content after the value is `unexpected content after JSON`. The
//! value itself is then deserialized with `serde_json`; type errors keep its wording.

use serde::de::DeserializeOwned;

/// Why a body could not be decoded. `Display` is the message Moby answers with (status 400).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub(crate) enum BodyError {
    /// Nothing but whitespace (Go's `io.EOF`).
    #[error("invalid JSON: got EOF while reading request body")]
    Eof,
    /// A syntax error or a value of the wrong type.
    #[error("invalid JSON: {0}")]
    Invalid(String),
    /// Another value (or anything but `]`/`}`) follows the first one.
    #[error("unexpected content after JSON")]
    Trailing,
}

/// Decodes `body` as Moby does. An empty or whitespace-only body is [`BodyError::Eof`].
pub(crate) fn decode<T: DeserializeOwned>(body: &[u8]) -> Result<T, BodyError> {
    let end = scan_value(body)?;
    // `Decoder.More`: anything after the value except `]` or `}` is more content.
    if let Some(&next) = body[end..].iter().find(|b| !is_space(**b))
        && next != b']'
        && next != b'}'
    {
        return Err(BodyError::Trailing);
    }
    serde_json::from_slice(&body[..end]).map_err(|error| BodyError::Invalid(error.to_string()))
}

fn is_space(byte: u8) -> bool {
    matches!(byte, b' ' | b'\t' | b'\r' | b'\n')
}

/// Go's `quoteChar`: the byte in single quotes, escaped as `strconv.Quote` would.
fn quote_char(byte: u8) -> String {
    match byte {
        b'\'' => r"'\''".to_owned(),
        b'"' => "'\"'".to_owned(),
        b'\x07' => r"'\a'".to_owned(),
        b'\x08' => r"'\b'".to_owned(),
        b'\x0c' => r"'\f'".to_owned(),
        b'\n' => r"'\n'".to_owned(),
        b'\r' => r"'\r'".to_owned(),
        b'\t' => r"'\t'".to_owned(),
        b'\x0b' => r"'\v'".to_owned(),
        b'\\' => r"'\\'".to_owned(),
        0x20..=0x7e => format!("'{}'", char::from(byte)),
        0x00..=0x1f | 0x7f => format!(r"'\x{byte:02x}'"),
        // Go converts the byte to the rune U+0080..U+00FF; those below U+00A0 are not printable.
        0x80..=0x9f => format!(r"'\u{:04x}'", u32::from(byte)),
        _ => format!("'{}'", char::from(byte)),
    }
}

fn syntax(byte: u8, context: &str) -> BodyError {
    BodyError::Invalid(format!("invalid character {} {context}", quote_char(byte)))
}

/// Go's maximum nesting depth (`maxNestingDepth`).
const MAX_DEPTH: usize = 10_000;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Container {
    Object,
    Array,
}

#[derive(Clone, Copy)]
enum State {
    BeginValue,
    BeginValueOrEmpty,
    BeginStringOrEmpty,
    BeginString,
    EndValue,
    InString,
    InStringEsc,
    InStringEscU(u8),
    Neg,
    One,
    Zero,
    Dot,
    Dot0,
    E,
    ESign,
    E0,
    Literal(&'static [u8], usize),
}

/// The scanner of Go's `encoding/json` for one value.
struct Scanner {
    stack: Vec<Container>,
    /// Inside an object: whether the value that just ended was a key.
    after_key: bool,
    /// Whether the string being read is an object key.
    in_key: bool,
}

/// What a byte did.
enum Step {
    /// Consumed; go on with the next byte.
    Next(State),
    /// Not consumed: the byte ends a number; scan it again in this state.
    Again(State),
    /// The top-level value ends before this byte's offset (`index + 1` if consumed).
    Done { consumed: bool },
}

impl Scanner {
    /// A value ended; `Done` at the top level, `EndValue` inside a container.
    fn value_end(&mut self, consumed: bool, is_key: bool) -> Step {
        if self.stack.is_empty() {
            return Step::Done { consumed };
        }
        self.after_key = is_key;
        if consumed {
            Step::Next(State::EndValue)
        } else {
            Step::Again(State::EndValue)
        }
    }

    fn push(&mut self, container: Container) -> Result<(), BodyError> {
        if self.stack.len() >= MAX_DEPTH {
            return Err(BodyError::Invalid("exceeded max depth".to_owned()));
        }
        self.stack.push(container);
        Ok(())
    }

    fn close(&mut self) -> Step {
        self.stack.pop();
        self.value_end(true, false)
    }

    fn begin_value(&mut self, byte: u8) -> Result<Step, BodyError> {
        Ok(Step::Next(match byte {
            b'{' => {
                self.push(Container::Object)?;
                State::BeginStringOrEmpty
            }
            b'[' => {
                self.push(Container::Array)?;
                State::BeginValueOrEmpty
            }
            b'"' => {
                self.in_key = false;
                State::InString
            }
            b'-' => State::Neg,
            b'0' => State::Zero,
            b'1'..=b'9' => State::One,
            b't' => State::Literal(b"true", 1),
            b'f' => State::Literal(b"false", 1),
            b'n' => State::Literal(b"null", 1),
            _ => return Err(syntax(byte, "looking for beginning of value")),
        }))
    }

    fn end_value(&mut self, byte: u8) -> Result<Step, BodyError> {
        match self.stack.last() {
            Some(Container::Object) if self.after_key => {
                if byte != b':' {
                    return Err(syntax(byte, "after object key"));
                }
                self.after_key = false;
                Ok(Step::Next(State::BeginValue))
            }
            Some(Container::Object) => match byte {
                b',' => Ok(Step::Next(State::BeginString)),
                b'}' => Ok(self.close()),
                _ => Err(syntax(byte, "after object key:value pair")),
            },
            Some(Container::Array) => match byte {
                b',' => Ok(Step::Next(State::BeginValue)),
                b']' => Ok(self.close()),
                _ => Err(syntax(byte, "after array element")),
            },
            None => Ok(Step::Done { consumed: false }),
        }
    }

    #[expect(
        clippy::too_many_lines,
        reason = "one arm per state of Go's scanner, kept together"
    )]
    fn step(&mut self, state: State, byte: u8) -> Result<Step, BodyError> {
        let space = is_space(byte);
        match state {
            State::BeginValue
            | State::BeginValueOrEmpty
            | State::BeginString
            | State::BeginStringOrEmpty
            | State::EndValue
                if space =>
            {
                Ok(Step::Next(state))
            }
            State::BeginValueOrEmpty if byte == b']' => Ok(self.close()),
            State::BeginValue | State::BeginValueOrEmpty => self.begin_value(byte),
            State::BeginStringOrEmpty if byte == b'}' => Ok(self.close()),
            State::BeginString | State::BeginStringOrEmpty => {
                if byte != b'"' {
                    return Err(syntax(byte, "looking for beginning of object key string"));
                }
                self.in_key = true;
                Ok(Step::Next(State::InString))
            }
            State::EndValue => self.end_value(byte),
            State::InString => match byte {
                b'"' => Ok(self.value_end(true, self.in_key)),
                b'\\' => Ok(Step::Next(State::InStringEsc)),
                0x00..=0x1f => Err(syntax(byte, "in string literal")),
                _ => Ok(Step::Next(State::InString)),
            },
            State::InStringEsc => match byte {
                b'b' | b'f' | b'n' | b'r' | b't' | b'\\' | b'/' | b'"' => {
                    Ok(Step::Next(State::InString))
                }
                b'u' => Ok(Step::Next(State::InStringEscU(0))),
                _ => Err(syntax(byte, "in string escape code")),
            },
            State::InStringEscU(seen) => {
                if !byte.is_ascii_hexdigit() {
                    return Err(syntax(byte, "in \\u hexadecimal character escape"));
                }
                Ok(Step::Next(if seen == 3 {
                    State::InString
                } else {
                    State::InStringEscU(seen + 1)
                }))
            }
            State::Neg => match byte {
                b'0' => Ok(Step::Next(State::Zero)),
                b'1'..=b'9' => Ok(Step::Next(State::One)),
                _ => Err(syntax(byte, "in numeric literal")),
            },
            State::One if byte.is_ascii_digit() => Ok(Step::Next(State::One)),
            State::One | State::Zero => match byte {
                b'.' => Ok(Step::Next(State::Dot)),
                b'e' | b'E' => Ok(Step::Next(State::E)),
                _ => Ok(self.value_end(false, false)),
            },
            State::Dot => {
                if !byte.is_ascii_digit() {
                    return Err(syntax(byte, "after decimal point in numeric literal"));
                }
                Ok(Step::Next(State::Dot0))
            }
            State::Dot0 => match byte {
                b'0'..=b'9' => Ok(Step::Next(State::Dot0)),
                b'e' | b'E' => Ok(Step::Next(State::E)),
                _ => Ok(self.value_end(false, false)),
            },
            State::E if byte == b'+' || byte == b'-' => Ok(Step::Next(State::ESign)),
            State::E | State::ESign => {
                if !byte.is_ascii_digit() {
                    return Err(syntax(byte, "in exponent of numeric literal"));
                }
                Ok(Step::Next(State::E0))
            }
            State::E0 if byte.is_ascii_digit() => Ok(Step::Next(State::E0)),
            State::E0 => Ok(self.value_end(false, false)),
            State::Literal(word, seen) => {
                let expected = word[seen];
                if byte != expected {
                    let name = std::str::from_utf8(word).unwrap_or_default();
                    let context = format!("in literal {name} (expecting {})", quote_char(expected));
                    return Err(syntax(byte, &context));
                }
                if seen + 1 == word.len() {
                    Ok(self.value_end(true, false))
                } else {
                    Ok(Step::Next(State::Literal(word, seen + 1)))
                }
            }
        }
    }
}

/// Scans the first JSON value of `body` with the state machine of Go's `encoding/json`
/// scanner and returns the offset just past it.
fn scan_value(body: &[u8]) -> Result<usize, BodyError> {
    let Some(start) = body.iter().position(|b| !is_space(*b)) else {
        return Err(BodyError::Eof);
    };
    let mut scanner = Scanner {
        stack: Vec::new(),
        after_key: false,
        in_key: false,
    };
    let mut state = State::BeginValue;
    let mut index = start;
    while let Some(&byte) = body.get(index) {
        match scanner.step(state, byte)? {
            Step::Next(next) => {
                state = next;
                index += 1;
            }
            Step::Again(next) => state = next,
            Step::Done { consumed } => return Ok(if consumed { index + 1 } else { index }),
        }
    }
    // End of input: only a top-level number can end here.
    match state {
        State::One | State::Zero | State::Dot0 | State::E0 if scanner.stack.is_empty() => Ok(index),
        _ => Err(BodyError::Invalid("unexpected EOF".to_owned())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    fn message(body: &str) -> String {
        decode::<Value>(body.as_bytes())
            .expect_err("an error")
            .to_string()
    }

    #[test]
    fn valid_values_decode() {
        for body in [
            "{}",
            " {\"a\": [1, -2.5e+3, true, false, null, \"x\\u00e9\\n\"]} ",
            "[]",
            "[{}, []]",
            "0",
            "\"s\"",
            "null",
            "{\"a\":{\"b\":{}}}\n",
            "-0.0E1",
        ] {
            assert!(decode::<Value>(body.as_bytes()).is_ok(), "{body}");
        }
    }

    #[test]
    fn syntax_errors_carry_go_messages() {
        // Texts produced by Go 1.24's `json.NewDecoder(…).Decode`.
        let cases = [
            (
                "{invalid json",
                "invalid JSON: invalid character 'i' looking for beginning of object key string",
            ),
            (
                "{\"a\" 1}",
                "invalid JSON: invalid character '1' after object key",
            ),
            (
                "{\"a\":1 \"b\"}",
                "invalid JSON: invalid character '\"' after object key:value pair",
            ),
            (
                "[1 2]",
                "invalid JSON: invalid character '2' after array element",
            ),
            (
                "x",
                "invalid JSON: invalid character 'x' looking for beginning of value",
            ),
            (
                "{\"a\":}",
                "invalid JSON: invalid character '}' looking for beginning of value",
            ),
            (
                "[1,]",
                "invalid JSON: invalid character ']' looking for beginning of value",
            ),
            (
                "{\"a\",",
                "invalid JSON: invalid character ',' after object key",
            ),
            (
                "{,}",
                "invalid JSON: invalid character ',' looking for beginning of object key string",
            ),
            (
                "tru!",
                "invalid JSON: invalid character '!' in literal true (expecting 'e')",
            ),
            ("nul", "invalid JSON: unexpected EOF"),
            ("{\"a\":1", "invalid JSON: unexpected EOF"),
            (
                "\"a\nb\"",
                "invalid JSON: invalid character '\\n' in string literal",
            ),
            (
                "\"\\x\"",
                "invalid JSON: invalid character 'x' in string escape code",
            ),
            (
                "\"\\u12g4\"",
                "invalid JSON: invalid character 'g' in \\u hexadecimal character escape",
            ),
            (
                "-a",
                "invalid JSON: invalid character 'a' in numeric literal",
            ),
            (
                "1.x",
                "invalid JSON: invalid character 'x' after decimal point in numeric literal",
            ),
            ("1e+", "invalid JSON: unexpected EOF"),
            (
                "[1e]",
                "invalid JSON: invalid character ']' in exponent of numeric literal",
            ),
            (
                "{'a':1}",
                "invalid JSON: invalid character '\\'' looking for beginning of object key string",
            ),
        ];
        for (body, expected) in cases {
            assert_eq!(message(body), expected, "{body:?}");
        }
    }

    #[test]
    fn empty_bodies_are_eof() {
        assert_eq!(decode::<Value>(b""), Err(BodyError::Eof));
        assert_eq!(decode::<Value>(b" \n\t"), Err(BodyError::Eof));
        assert_eq!(
            BodyError::Eof.to_string(),
            "invalid JSON: got EOF while reading request body"
        );
    }

    #[test]
    fn content_after_the_value_is_rejected_like_decoder_more() {
        assert_eq!(
            decode::<Value>(b"{} trailing content"),
            Err(BodyError::Trailing)
        );
        assert_eq!(decode::<Value>(b"{}{}"), Err(BodyError::Trailing));
        assert_eq!(message("{} x"), "unexpected content after JSON");
        assert_eq!(decode::<Value>(b"1 2"), Err(BodyError::Trailing));
        // `More` reports no more content before a closing bracket, as in Go.
        assert!(decode::<Value>(b"{} }").is_ok());
        assert!(decode::<Value>(b"{}\n").is_ok());
    }

    #[test]
    fn type_errors_are_invalid_json() {
        #[derive(Debug, serde::Deserialize)]
        struct Body {
            #[expect(dead_code, reason = "only decoded")]
            name: String,
        }
        let error = decode::<Body>(br#"{"name": 1}"#).expect_err("type error");
        assert!(error.to_string().starts_with("invalid JSON: "), "{error}");
    }

    #[test]
    fn nesting_is_bounded() {
        let deep = "[".repeat(MAX_DEPTH + 1);
        assert_eq!(message(&deep), "invalid JSON: exceeded max depth");
    }

    #[test]
    fn quote_char_matches_go() {
        assert_eq!(quote_char(b'a'), "'a'");
        assert_eq!(quote_char(b'\''), r"'\''");
        assert_eq!(quote_char(b'"'), "'\"'");
        assert_eq!(quote_char(0x01), r"'\x01'");
        assert_eq!(quote_char(0x85), r"'\u0085'");
        assert_eq!(quote_char(0xe9), "'é'");
    }
}
