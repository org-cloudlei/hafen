//! The Protobuf wire format, as far as the [`crate::proxy`] edits `SolveRequest`s.
//!
//! The proxy must change a client's exporters without losing anything else the client sent:
//! decoding the whole request into generated types and encoding it again would drop every field
//! this `BuildKit` version does not know (a newer `buildx` may send some). So the request is edited
//! on the wire: its top-level fields are split, the exporter fields are replaced and every other
//! field is copied byte for byte, in order. Inside an exporter, unknown fields are kept the same
//! way.
//!
//! Field numbers (`moby.buildkit.v1`, `control.proto`): `SolveRequest.Ref` = 1,
//! `ExporterDeprecated` = 3, `ExporterAttrsDeprecated` = 4, `Exporters` = 13;
//! `Exporter.Type` = 1, `Exporter.Attrs` = 2 (map entries: key 1, value 2).

use std::collections::BTreeMap;

/// `SolveRequest.Ref`.
const SOLVE_REF: u32 = 1;
/// `SolveRequest.ExporterDeprecated`.
const SOLVE_EXPORTER_DEPRECATED: u32 = 3;
/// `SolveRequest.ExporterAttrsDeprecated`.
const SOLVE_EXPORTER_ATTRS_DEPRECATED: u32 = 4;
/// `SolveRequest.Exporters`.
const SOLVE_EXPORTERS: u32 = 13;
/// `Exporter.Type`.
const EXPORTER_TYPE: u32 = 1;
/// `Exporter.Attrs`.
const EXPORTER_ATTRS: u32 = 2;

const VARINT: u8 = 0;
const FIXED64: u8 = 1;
const LEN: u8 = 2;
const FIXED32: u8 = 5;

/// Why a message could not be read.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum WireError {
    #[error("the message is truncated")]
    Truncated,
    #[error("a varint is longer than 10 bytes")]
    Varint,
    #[error("field number 0 is invalid")]
    FieldNumber,
    #[error("wire type {0} is not supported")]
    WireType(u8),
    #[error("field {0} is not valid UTF-8")]
    Utf8(u32),
}

/// One top-level field of a message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Field<'a> {
    number: u32,
    wire_type: u8,
    /// The whole field: key and value.
    raw: &'a [u8],
    /// The payload of a length-delimited field; the value bytes otherwise.
    value: &'a [u8],
}

fn read_varint(buf: &[u8], pos: &mut usize) -> Result<u64, WireError> {
    let mut value = 0u64;
    for shift in 0..10 {
        let byte = *buf.get(*pos).ok_or(WireError::Truncated)?;
        *pos += 1;
        value |= u64::from(byte & 0x7f) << (7 * shift);
        if byte & 0x80 == 0 {
            return Ok(value);
        }
    }
    Err(WireError::Varint)
}

fn take<'a>(buf: &'a [u8], pos: &mut usize, len: u64) -> Result<&'a [u8], WireError> {
    let len = usize::try_from(len).map_err(|_| WireError::Truncated)?;
    let end = pos.checked_add(len).ok_or(WireError::Truncated)?;
    let bytes = buf.get(*pos..end).ok_or(WireError::Truncated)?;
    *pos = end;
    Ok(bytes)
}

/// The top-level fields of `message`, in order.
fn fields(message: &[u8]) -> Result<Vec<Field<'_>>, WireError> {
    let mut fields = Vec::new();
    let mut pos = 0;
    while pos < message.len() {
        let start = pos;
        let key = read_varint(message, &mut pos)?;
        let number = u32::try_from(key >> 3).map_err(|_| WireError::FieldNumber)?;
        if number == 0 {
            return Err(WireError::FieldNumber);
        }
        #[allow(
            clippy::cast_possible_truncation,
            reason = "the wire type is the key's low three bits"
        )]
        let wire_type = (key & 7) as u8;
        let value = match wire_type {
            VARINT => {
                let value_start = pos;
                read_varint(message, &mut pos)?;
                &message[value_start..pos]
            }
            FIXED64 => take(message, &mut pos, 8)?,
            LEN => {
                let len = read_varint(message, &mut pos)?;
                take(message, &mut pos, len)?
            }
            FIXED32 => take(message, &mut pos, 4)?,
            other => return Err(WireError::WireType(other)),
        };
        fields.push(Field {
            number,
            wire_type,
            raw: &message[start..pos],
            value,
        });
    }
    Ok(fields)
}

fn put_varint(out: &mut Vec<u8>, mut value: u64) {
    while value >= 0x80 {
        #[allow(
            clippy::cast_possible_truncation,
            reason = "the low seven bits of the value"
        )]
        out.push((value as u8 & 0x7f) | 0x80);
        value >>= 7;
    }
    #[allow(clippy::cast_possible_truncation, reason = "value < 0x80")]
    out.push(value as u8);
}

fn put_len(out: &mut Vec<u8>, number: u32, payload: &[u8]) {
    put_varint(out, u64::from(number) << 3 | u64::from(LEN));
    put_varint(out, payload.len() as u64);
    out.extend_from_slice(payload);
}

fn string(field: &Field<'_>) -> Result<String, WireError> {
    if field.wire_type != LEN {
        return Err(WireError::WireType(field.wire_type));
    }
    String::from_utf8(field.value.to_vec()).map_err(|_| WireError::Utf8(field.number))
}

/// A `map<string, string>` entry: key 1, value 2.
fn map_entry(entry: &[u8]) -> Result<(String, String), WireError> {
    let (mut key, mut value) = (String::new(), String::new());
    for field in fields(entry)? {
        match field.number {
            1 => key = string(&field)?,
            2 => value = string(&field)?,
            _ => {}
        }
    }
    Ok((key, value))
}

fn encode_map_entry(out: &mut Vec<u8>, number: u32, key: &str, value: &str) {
    let mut entry = Vec::with_capacity(key.len() + value.len() + 4);
    put_len(&mut entry, 1, key.as_bytes());
    put_len(&mut entry, 2, value.as_bytes());
    put_len(out, number, &entry);
}

/// An exporter of a `SolveRequest` (`moby.buildkit.v1.Exporter`): what the build's result
/// becomes (`image`, `local`, `oci`, … and, from `docker buildx`, Moby's `moby`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Exporter {
    /// `Type`.
    pub kind: String,
    /// `Attrs`.
    pub attrs: BTreeMap<String, String>,
    /// Fields of the exporter this version does not know, kept as they came.
    unknown: Vec<u8>,
}

impl Exporter {
    /// An exporter of `kind` with `attrs`.
    #[must_use]
    pub fn new(kind: impl Into<String>, attrs: BTreeMap<String, String>) -> Self {
        Self {
            kind: kind.into(),
            attrs,
            unknown: Vec::new(),
        }
    }

    fn decode(message: &[u8]) -> Result<Self, WireError> {
        let mut exporter = Self::default();
        for field in fields(message)? {
            match field.number {
                EXPORTER_TYPE => exporter.kind = string(&field)?,
                EXPORTER_ATTRS if field.wire_type == LEN => {
                    let (key, value) = map_entry(field.value)?;
                    exporter.attrs.insert(key, value);
                }
                _ => exporter.unknown.extend_from_slice(field.raw),
            }
        }
        Ok(exporter)
    }

    fn encode(&self) -> Vec<u8> {
        let mut out = Vec::new();
        if !self.kind.is_empty() {
            put_len(&mut out, EXPORTER_TYPE, self.kind.as_bytes());
        }
        for (key, value) in &self.attrs {
            encode_map_entry(&mut out, EXPORTER_ATTRS, key, value);
        }
        out.extend_from_slice(&self.unknown);
        out
    }
}

/// The exporters an encoded `SolveRequest` asks for, as `buildkitd` reads them: `Exporters`,
/// or if that is empty, the deprecated `ExporterDeprecated` with its attributes.
pub fn solve_exporters(request: &[u8]) -> Result<Vec<Exporter>, WireError> {
    let mut exporters = Vec::new();
    let mut deprecated = Exporter::default();
    for field in fields(request)? {
        match field.number {
            SOLVE_EXPORTERS if field.wire_type == LEN => {
                exporters.push(Exporter::decode(field.value)?);
            }
            SOLVE_EXPORTER_DEPRECATED => deprecated.kind = string(&field)?,
            SOLVE_EXPORTER_ATTRS_DEPRECATED if field.wire_type == LEN => {
                let (key, value) = map_entry(field.value)?;
                deprecated.attrs.insert(key, value);
            }
            _ => {}
        }
    }
    if exporters.is_empty() && !deprecated.kind.is_empty() {
        exporters.push(deprecated);
    }
    Ok(exporters)
}

/// The build reference (`SolveRequest.Ref`) of an encoded request; empty if it has none.
pub fn solve_ref(request: &[u8]) -> Result<String, WireError> {
    let mut reference = String::new();
    for field in fields(request)? {
        if field.number == SOLVE_REF {
            reference = string(&field)?;
        }
    }
    Ok(reference)
}

/// `request` with `exporters` in place of its own: they become `Exporters`, the deprecated
/// single exporter fields are dropped (`buildkitd` only reads those when `Exporters` is empty).
/// Every other field is kept byte for byte, in order; the exporters follow them.
pub fn with_exporters(request: &[u8], exporters: &[Exporter]) -> Result<Vec<u8>, WireError> {
    let mut out = Vec::with_capacity(request.len() + 64);
    for field in fields(request)? {
        if !matches!(
            field.number,
            SOLVE_EXPORTERS | SOLVE_EXPORTER_DEPRECATED | SOLVE_EXPORTER_ATTRS_DEPRECATED
        ) {
            out.extend_from_slice(field.raw);
        }
    }
    for exporter in exporters {
        put_len(&mut out, SOLVE_EXPORTERS, &exporter.encode());
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use prost::Message as _;

    use super::*;
    use crate::control::{self, SolveRequest};

    fn attrs(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect()
    }

    fn request() -> SolveRequest {
        SolveRequest {
            r#ref: "build-1".into(),
            session: "session-1".into(),
            frontend: "dockerfile.v0".into(),
            frontend_attrs: [("platform".to_owned(), "linux/arm64".to_owned())].into(),
            entitlements: vec!["network.host".into()],
            exporters: vec![control::Exporter {
                r#type: "moby".into(),
                attrs: [("name".to_owned(), "app".to_owned())].into(),
            }],
            enable_session_exporter: true,
            ..SolveRequest::default()
        }
    }

    #[test]
    fn reads_the_exporters_and_the_ref() {
        let bytes = request().encode_to_vec();
        assert_eq!(
            solve_exporters(&bytes).unwrap(),
            [Exporter::new("moby", attrs(&[("name", "app")]))]
        );
        assert_eq!(solve_ref(&bytes).unwrap(), "build-1");
    }

    #[test]
    fn reads_the_deprecated_exporter_when_there_are_no_others() {
        let old = SolveRequest {
            exporters: Vec::new(),
            exporter_deprecated: "image".into(),
            exporter_attrs_deprecated: [("name".to_owned(), "x".to_owned())].into(),
            ..request()
        };
        assert_eq!(
            solve_exporters(&old.encode_to_vec()).unwrap(),
            [Exporter::new("image", attrs(&[("name", "x")]))]
        );
        // `Exporters` wins, as in buildkitd.
        let both = SolveRequest {
            exporter_deprecated: "local".into(),
            ..request()
        };
        assert_eq!(
            solve_exporters(&both.encode_to_vec()).unwrap()[0].kind,
            "moby"
        );
    }

    #[test]
    fn replaces_the_exporters_and_keeps_everything_else() {
        let original = SolveRequest {
            exporter_deprecated: "local".into(),
            ..request()
        };
        let replaced = with_exporters(
            &original.encode_to_vec(),
            &[Exporter::new(
                "image",
                attrs(&[("name", "docker.io/library/app:latest"), ("unpack", "true")]),
            )],
        )
        .unwrap();
        let decoded = SolveRequest::decode(replaced.as_slice()).unwrap();
        assert_eq!(
            decoded,
            SolveRequest {
                exporter_deprecated: String::new(),
                exporters: vec![control::Exporter {
                    r#type: "image".into(),
                    attrs: [
                        ("name".to_owned(), "docker.io/library/app:latest".to_owned()),
                        ("unpack".to_owned(), "true".to_owned()),
                    ]
                    .into(),
                }],
                ..original
            }
        );
    }

    #[test]
    fn keeps_fields_it_does_not_know() {
        // Field 99 (a future SolveRequest field) and field 9 inside the exporter.
        let mut exporter = Vec::new();
        put_len(&mut exporter, EXPORTER_TYPE, b"moby");
        put_len(&mut exporter, 9, b"future");
        let mut message = Vec::new();
        put_len(&mut message, SOLVE_EXPORTERS, &exporter);
        put_varint(&mut message, 99 << 3);
        put_varint(&mut message, 7);
        let mut exporters = solve_exporters(&message).unwrap();
        exporters[0].kind = "image".into();
        let edited = with_exporters(&message, &exporters).unwrap();
        let top = fields(&edited).unwrap();
        assert_eq!(top[0].number, 99);
        let exporter = fields(top[1].value).unwrap();
        assert_eq!(exporter[0].value, b"image");
        assert_eq!((exporter[1].number, exporter[1].value), (9, &b"future"[..]));
    }

    #[test]
    fn refuses_broken_messages() {
        assert_eq!(fields(&[0x0a, 5, b'a']), Err(WireError::Truncated));
        assert_eq!(fields(&[0x00]), Err(WireError::FieldNumber));
        assert_eq!(fields(&[0x0b]), Err(WireError::WireType(3)));
        assert_eq!(fields(&[0x08; 11]), Err(WireError::Truncated));
        assert_eq!(
            fields(&[
                0x08, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x01
            ]),
            Err(WireError::Varint)
        );
        let mut bad = Vec::new();
        put_len(&mut bad, SOLVE_EXPORTER_DEPRECATED, &[0xff]);
        assert_eq!(solve_exporters(&bad), Err(WireError::Utf8(3)));
        assert_eq!(solve_exporters(&[]).unwrap(), Vec::new());
    }
}
