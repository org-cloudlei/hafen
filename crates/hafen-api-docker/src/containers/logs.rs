//! Container logs with Docker's default `json-file` driver.
//!
//! The logs live on the host, next to the daemon's other state:
//! `<containers dir>/<id>/<id>-json.log`, one JSON object per line
//! (`{"log":"hi\n","stream":"stdout","time":"2026-12-15T09:30:00.123456789Z"}`), exactly as
//! Moby writes them, so they survive restarts of the container and of the VM, stay readable after
//! the container exited and cost no guest memory (the guest's `/var/lib` is a tmpfs without a
//! data disk). They are removed with the container.
//!
//! Output is split into lines as Moby's log copier does: every message ends at a newline, a line
//! longer than 16 KiB is written in parts without one, and what is left when the output ends is
//! written as it is. `max-size` and `max-file` rotate the file (`<path>.1` is the newest rotated
//! one); readers go through the rotated files first.
//!
//! Readers ([`Cursor`]) are plain synchronous file reads on tokio's blocking pool: the initial
//! read, then with `--follow` what was appended whenever the writer reports new data
//! ([`super::stdio::LogState`]); there is no polling. `tail` counts the lines in a first pass
//! and skips all but the last ones in a second, so a reader's memory does not grow with the log.

use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek as _, SeekFrom, Write as _};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use hyper::body::Bytes;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use super::runtime::{Output, OutputStream};
use crate::query::Query;
use crate::stdcopy::Encoder;
use crate::time;

/// The default (and only stored) logging driver.
pub const JSON_FILE: &str = "json-file";

/// Longest message Moby's log copier writes in one piece.
const MAX_MESSAGE: usize = 16 << 10;

/// Most bytes of output in one [`LogChunk`]: Moby's longest message, so a chunk is usually one
/// whole log entry.
pub const LOG_CHUNK_MAX: usize = MAX_MESSAGE;

/// A piece of a container's log as Hafen's own API sends it: raw output of one stream, without
/// a stdcopy header or timestamp. Usually one line with its newline; a line longer than
/// [`LOG_CHUNK_MAX`] comes in several chunks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogChunk {
    pub stream: OutputStream,
    pub data: Bytes,
}

/// Read size when scanning log files.
const READ_LEN: usize = 64 << 10;

/// Which logging driver a container uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Driver {
    /// `json-file` (also used for `local` and drivers Hafen does not have).
    JsonFile,
    /// `none`: output is discarded; `docker logs` fails.
    None,
}

/// A container's `HostConfig.LogConfig`, as far as Hafen acts on it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct LogConfig {
    pub driver: Driver,
    /// `max-size`: rotate once the file reached this many bytes. `None`: never.
    pub max_size: Option<u64>,
    /// `max-file`: how many files to keep, the current one included.
    pub max_file: usize,
}

impl Default for LogConfig {
    fn default() -> Self {
        Self {
            driver: Driver::JsonFile,
            max_size: None,
            max_file: 1,
        }
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct RawLogConfig {
    #[serde(default, deserialize_with = "crate::serde_util::null_default")]
    r#type: String,
    #[serde(default, deserialize_with = "crate::serde_util::null_default")]
    config: Map<String, Value>,
}

impl LogConfig {
    /// Reads `HostConfig.LogConfig` and fills in the default driver, as Moby does at create. An
    /// unknown driver falls back to `json-file` with a warning for the client.
    pub fn resolve(host_extra: &mut Map<String, Value>) -> Result<(Self, Option<String>), String> {
        let raw: RawLogConfig = match host_extra.get("LogConfig") {
            None | Some(Value::Null) => RawLogConfig::default(),
            Some(value) => serde_json::from_value(value.clone())
                .map_err(|error| format!("invalid LogConfig: {error}"))?,
        };
        let mut warning = None;
        let driver_name = if raw.r#type.is_empty() {
            JSON_FILE
        } else {
            raw.r#type.as_str()
        };
        let driver = match driver_name {
            "none" => Driver::None,
            JSON_FILE | "local" => Driver::JsonFile,
            other => {
                warning = Some(format!(
                    "The logging driver '{other}' is not supported by Hafen; using json-file."
                ));
                Driver::JsonFile
            }
        };
        validate_options(driver_name, &raw.config)?;
        let option = |key: &str| raw.config.get(key).and_then(Value::as_str);
        let max_size = match option("max-size") {
            None | Some("" | "-1") => None,
            Some(size) => Some(parse_size(size)?),
        };
        let max_file = match option("max-file") {
            None | Some("") => 1,
            Some(count) => {
                let count: i64 = count
                    .parse()
                    .map_err(|_| format!("strconv.Atoi: parsing \"{count}\": invalid syntax"))?;
                if count < 1 {
                    return Err("max-file cannot be less than 1".to_owned());
                }
                usize::try_from(count).unwrap_or(usize::MAX)
            }
        };
        let config = raw.config.into_iter().collect::<Map<String, Value>>();
        host_extra.insert(
            "LogConfig".to_owned(),
            json!({"Type": driver_name, "Config": config}),
        );
        Ok((
            Self {
                driver,
                max_size,
                max_file,
            },
            warning,
        ))
    }
}

/// Attributes of log entries (`--log-opt labels=…`, `env=…`), by name.
pub type Attributes = BTreeMap<String, String>;

/// Moby's `logger.Info.ExtraAttributes`: the container labels named by the `labels` log option
/// and the environment variables named by `env` (comma-separated). `docker logs --details`
/// shows them. The `-regex` variants are accepted but select nothing yet.
#[must_use]
pub fn extra_attributes(
    log_config: Option<&Value>,
    labels: &BTreeMap<String, String>,
    env: &[String],
) -> Attributes {
    let option = |key: &str| {
        log_config
            .and_then(|config| config.get("Config"))
            .and_then(|config| config.get(key))
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
    };
    let mut attrs = Attributes::new();
    if let Some(names) = option("labels") {
        for name in names.split(',') {
            if let Some(value) = labels.get(name) {
                attrs.insert(name.to_owned(), value.clone());
            }
        }
    }
    if let Some(names) = option("env") {
        let vars: BTreeMap<&str, &str> = env.iter().filter_map(|var| var.split_once('=')).collect();
        for name in names.split(',') {
            if let Some(value) = vars.get(name) {
                attrs.insert(name.to_owned(), (*value).to_owned());
            }
        }
    }
    attrs
}

/// A size as Docker's `units.RAMInBytes` reads it: `10m`, `1.5g`, `512KiB`, binary multiples.
/// Moby's `logger.ValidateLogOpts` for the drivers Hafen knows: the logging mode, then the
/// driver's own option names. Options of a driver Hafen does not support are not checked, as
/// that driver is replaced by `json-file` with a warning.
fn validate_options(driver: &str, options: &Map<String, Value>) -> Result<(), String> {
    const JSON_FILE_OPTIONS: &[&str] = &[
        "max-file",
        "max-size",
        "compress",
        "labels",
        "labels-regex",
        "env",
        "env-regex",
        "tag",
    ];
    const LOCAL_OPTIONS: &[&str] = &["max-file", "max-size", "compress"];
    if driver == "none" {
        return Ok(());
    }
    let option = |key: &str| options.get(key).and_then(Value::as_str);
    let mode = option("mode").unwrap_or_default();
    if !matches!(mode, "" | "blocking" | "non-blocking") {
        return Err(format!("logger: logging mode not supported: {mode}"));
    }
    if let Some(size) = option("max-buffer-size") {
        if mode != "non-blocking" {
            return Err(
                "logger: max-buffer-size option is only supported with 'mode=non-blocking'"
                    .to_owned(),
            );
        }
        parse_size(size)
            .map_err(|error| format!("error parsing option max-buffer-size: {error}"))?;
    }
    let (known, unknown): (&[&str], fn(&str) -> String) = match driver {
        JSON_FILE => (JSON_FILE_OPTIONS, |key| {
            format!("unknown log opt '{key}' for json-file log driver")
        }),
        "local" => (LOCAL_OPTIONS, |key| {
            format!("unknown log opt '{key}' for log driver local")
        }),
        _ => return Ok(()),
    };
    // `Map` iterates in key order, so the reported option does not depend on the request.
    match options.keys().find(|key| {
        !matches!(key.as_str(), "mode" | "max-buffer-size") && !known.contains(&key.as_str())
    }) {
        Some(key) => Err(unknown(key)),
        None => Ok(()),
    }
}

fn parse_size(text: &str) -> Result<u64, String> {
    let invalid = || format!("invalid size: '{text}'");
    let number_end = text
        .find(|c: char| !(c.is_ascii_digit() || c == '.'))
        .unwrap_or(text.len());
    let (number, unit) = text.split_at(number_end);
    let number: f64 = number.parse().map_err(|_| invalid())?;
    let unit = unit.strip_prefix(' ').unwrap_or(unit).to_ascii_lowercase();
    let unit = unit.strip_suffix('b').unwrap_or(&unit);
    let unit = unit.strip_suffix('i').unwrap_or(unit);
    let power = match unit {
        "" => 0,
        "k" => 1,
        "m" => 2,
        "g" => 3,
        "t" => 4,
        "p" => 5,
        _ => return Err(invalid()),
    };
    let bytes = number * 1024_f64.powi(power);
    if bytes < 1.0 {
        return Err("max-size must be a positive number".to_owned());
    }
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "positive and far below u64::MAX for any sensible size; saturates otherwise"
    )]
    Ok(bytes as u64)
}

/// The log file of a container in `dir` (its own directory).
#[must_use]
pub fn log_path(dir: &Path, id: &str) -> PathBuf {
    dir.join(format!("{id}-json.log"))
}

/// The rotated file `n` (1 is the newest) of `path`.
fn rotated(path: &Path, n: usize) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(format!(".{n}"));
    PathBuf::from(name)
}

/// Writes one container's output while it runs.
/// One line of a `json-file` log, in Moby's field order (`jsonlog.JSONLogs`).
#[derive(Serialize)]
struct JsonLine<'a> {
    log: &'a str,
    stream: &'a str,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    attrs: &'a Attributes,
    time: String,
}

#[derive(Debug)]
pub struct LogWriter {
    path: PathBuf,
    config: LogConfig,
    /// The `attrs` of every entry ([`extra_attributes`]); empty: none written.
    attrs: Attributes,
    file: File,
    size: u64,
    /// Output of each stream after its last newline.
    partial: [Vec<u8>; 2],
}

fn index(stream: OutputStream) -> usize {
    match stream {
        OutputStream::Stdout => 0,
        OutputStream::Stderr => 1,
    }
}

const STREAMS: [OutputStream; 2] = [OutputStream::Stdout, OutputStream::Stderr];

impl LogWriter {
    /// Opens `path` for appending (creating it).
    pub fn open(path: PathBuf, config: LogConfig) -> io::Result<Self> {
        let file = OpenOptions::new().create(true).append(true).open(&path)?;
        let size = file.metadata()?.len();
        Ok(Self {
            path,
            config,
            attrs: Attributes::new(),
            file,
            size,
            partial: [Vec::new(), Vec::new()],
        })
    }

    /// Writes `attrs` with every entry, as Moby's `json-file` driver does.
    #[must_use]
    pub fn with_attrs(mut self, attrs: Attributes) -> Self {
        self.attrs = attrs;
        self
    }

    /// Logs `output` received at `now`. Returns whether the file was rotated.
    pub fn write(&mut self, output: &Output, now: SystemTime) -> io::Result<bool> {
        let mut rotated = false;
        let buffer = &mut self.partial[index(output.stream)];
        buffer.extend_from_slice(&output.data);
        let mut messages = Vec::new();
        let mut start = 0;
        while let Some(newline) = buffer[start..].iter().position(|&b| b == b'\n') {
            let end = start + newline + 1;
            for piece in buffer[start..end].chunks(MAX_MESSAGE) {
                messages.push(piece.to_vec());
            }
            start = end;
        }
        while buffer.len() - start >= MAX_MESSAGE {
            messages.push(buffer[start..start + MAX_MESSAGE].to_vec());
            start += MAX_MESSAGE;
        }
        buffer.drain(..start);
        for message in messages {
            rotated |= self.append(output.stream, &message, now)?;
        }
        Ok(rotated)
    }

    /// Writes what is left after the last newlines, at the end of the output.
    pub fn finish(&mut self, now: SystemTime) -> io::Result<bool> {
        let mut rotated = false;
        for stream in STREAMS {
            let rest = std::mem::take(&mut self.partial[index(stream)]);
            if !rest.is_empty() {
                rotated |= self.append(stream, &rest, now)?;
            }
        }
        Ok(rotated)
    }

    fn append(
        &mut self,
        stream: OutputStream,
        message: &[u8],
        now: SystemTime,
    ) -> io::Result<bool> {
        let rotated = match self.config.max_size {
            Some(max) if self.size >= max => {
                self.rotate()?;
                true
            }
            _ => false,
        };
        let entry = JsonLine {
            log: &String::from_utf8_lossy(message),
            stream: stream.as_str(),
            attrs: &self.attrs,
            time: time::rfc3339_nanos(now),
        };
        let mut line = serde_json::to_vec(&entry).map_err(io::Error::other)?;
        line.push(b'\n');
        self.file.write_all(&line)?;
        self.size += line.len() as u64;
        Ok(rotated)
    }

    /// Moves the current file to `<path>.1` (shifting older ones, dropping the oldest), or
    /// starts it over with `max-file` 1, and opens a new one. Readers holding the old file keep
    /// reading it to its end.
    fn rotate(&mut self) -> io::Result<()> {
        let keep = self.config.max_file;
        if keep > 1 {
            let _ = fs::remove_file(rotated(&self.path, keep - 1));
            for n in (1..keep - 1).rev() {
                match fs::rename(rotated(&self.path, n), rotated(&self.path, n + 1)) {
                    Ok(()) => {}
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                    Err(error) => return Err(error),
                }
            }
            fs::rename(&self.path, rotated(&self.path, 1))?;
        } else {
            fs::remove_file(&self.path)?;
        }
        self.file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)?;
        self.size = 0;
        Ok(())
    }
}

/// `GET /containers/{id}/logs` (and `logs=1` of attach) options.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "mirrors the query parameters of the endpoint"
)]
pub struct LogOptions {
    pub stdout: bool,
    pub stderr: bool,
    pub follow: bool,
    pub timestamps: bool,
    /// Only messages at or after this time.
    pub since: Option<SystemTime>,
    /// Only messages at or before this time; following stops there.
    pub until: Option<SystemTime>,
    /// Only the last `n` lines of the log (before `since`/`until` apply, as in Moby).
    pub tail: Option<usize>,
    /// `details`: each message starts with its attributes ([`Entry::encode`]).
    pub details: bool,
}

impl LogOptions {
    /// Parses the query of `GET /containers/{id}/logs`.
    pub fn parse(query: &Query) -> Result<Self, String> {
        let options = Self {
            stdout: query.bool("stdout"),
            stderr: query.bool("stderr"),
            follow: query.bool("follow"),
            timestamps: query.bool("timestamps"),
            since: parse_timestamp(query.get("since"))?,
            // Moby's `ContainerLogs`: `until=0` is the default, no limit.
            until: parse_timestamp(query.get("until").filter(|until| *until != "0"))?,
            tail: parse_tail(query.get("tail")),
            details: query.bool("details"),
        };
        if !options.stdout && !options.stderr {
            return Err("Bad parameters: you must choose at least one stream".to_owned());
        }
        Ok(options)
    }

    fn judge(&self, entry: &Entry) -> Verdict {
        if self.until.is_some_and(|until| entry.time > until) {
            return Verdict::Stop;
        }
        let wanted = match entry.stream {
            OutputStream::Stdout => self.stdout,
            OutputStream::Stderr => self.stderr,
        };
        if !wanted || self.since.is_some_and(|since| entry.time < since) {
            return Verdict::Skip;
        }
        Verdict::Emit
    }
}

/// `since`/`until` as the CLI sends them: Unix seconds with optional fractional digits
/// (`1700000000.000000001`). Empty means none.
fn parse_timestamp(value: Option<&str>) -> Result<Option<SystemTime>, String> {
    let Some(value) = value.filter(|value| !value.is_empty()) else {
        return Ok(None);
    };
    let invalid = || format!("invalid timestamp '{value}'");
    let (secs, fraction) = value.split_once('.').unwrap_or((value, ""));
    let secs: i64 = secs.parse().map_err(|_| invalid())?;
    let nanos = if fraction.is_empty() {
        0
    } else {
        let digits: String = fraction.chars().take(9).collect();
        if !digits.bytes().all(|b| b.is_ascii_digit()) {
            return Err(invalid());
        }
        format!("{digits:0<9}")
            .parse::<u32>()
            .map_err(|_| invalid())?
    };
    let secs = u64::try_from(secs).unwrap_or(0);
    Ok(Some(UNIX_EPOCH + Duration::new(secs, nanos)))
}

/// `tail`: a number of lines; `all` or anything that is not a non-negative number means all.
fn parse_tail(value: Option<&str>) -> Option<usize> {
    value.and_then(|value| value.parse::<usize>().ok())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Verdict {
    Skip,
    Emit,
    Stop,
}

/// One message of the log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub stream: OutputStream,
    pub log: Vec<u8>,
    pub time: SystemTime,
    pub attrs: Attributes,
}

#[derive(Deserialize)]
struct RawEntry {
    log: String,
    stream: String,
    time: String,
    #[serde(default)]
    attrs: Attributes,
}

impl Entry {
    /// Parses one line of a `json-file` log; `None` for a malformed one.
    fn parse(line: &[u8]) -> Option<Self> {
        let raw: RawEntry = serde_json::from_slice(line).ok()?;
        let stream = match raw.stream.as_str() {
            "stdout" => OutputStream::Stdout,
            "stderr" => OutputStream::Stderr,
            _ => return None,
        };
        Some(Self {
            stream,
            log: raw.log.into_bytes(),
            time: time::parse_rfc3339_utc(&raw.time)?,
            attrs: raw.attrs,
        })
    }

    /// The message as the client receives it.
    #[must_use]
    /// As Moby's `ContainerLogs`: with `details` the attributes (`k=v,…`, by name, each part
    /// query-escaped) and a space come first, with `timestamps` the time before everything.
    pub fn encode(&self, encoder: Encoder, timestamps: bool, details: bool) -> Bytes {
        if !timestamps && !details {
            return encoder.encode(self.stream, &self.log);
        }
        let mut line = Vec::with_capacity(self.log.len() + 64);
        if timestamps {
            line.extend_from_slice(time::rfc3339_nanos_fixed(self.time).as_bytes());
            line.push(b' ');
        }
        if details {
            let attrs: Vec<String> = self
                .attrs
                .iter()
                .map(|(key, value)| format!("{}={}", query_escape(key), query_escape(value)))
                .collect();
            line.extend_from_slice(attrs.join(",").as_bytes());
            line.push(b' ');
        }
        line.extend_from_slice(&self.log);
        encoder.encode(self.stream, &line)
    }
}

/// Go's `url.QueryEscape`: unreserved bytes stay, a space is `+`, the rest `%XX`.
fn query_escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for byte in text.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(char::from(byte));
            }
            b' ' => out.push('+'),
            _ => {
                let _ = std::fmt::Write::write_fmt(&mut out, format_args!("%{byte:02X}"));
            }
        }
    }
    out
}

/// Calls `line` for every complete line read from `reader`, carrying an incomplete last line
/// in `pending`. Stops early if `line` returns `false`.
fn read_lines(
    mut reader: impl Read,
    pending: &mut Vec<u8>,
    mut line: impl FnMut(&[u8]) -> bool,
) -> io::Result<bool> {
    let mut buf = vec![0; READ_LEN];
    loop {
        let n = match reader.read(&mut buf) {
            Ok(0) => return Ok(true),
            Ok(n) => n,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        };
        pending.extend_from_slice(&buf[..n]);
        let mut start = 0;
        while let Some(newline) = pending[start..].iter().position(|&b| b == b'\n') {
            let end = start + newline;
            if !line(&pending[start..end]) {
                pending.drain(..=end);
                return Ok(false);
            }
            start = end + 1;
        }
        pending.drain(..start);
    }
}

/// Counts the complete lines of `file` from its start and returns them with the bytes up to
/// the end of the last one; leaves the file at its start again.
fn count_lines(mut file: &File) -> io::Result<(u64, u64)> {
    file.seek(SeekFrom::Start(0))?;
    let mut buf = vec![0; READ_LEN];
    let (mut lines, mut offset, mut consumed) = (0, 0, 0);
    loop {
        let n = match file.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        };
        for (i, _) in buf[..n].iter().enumerate().filter(|(_, b)| **b == b'\n') {
            lines += 1;
            consumed = offset + i as u64 + 1;
        }
        offset += n as u64;
    }
    file.seek(SeekFrom::Start(0))?;
    Ok((lines, consumed))
}

/// A reader of one container's log files.
#[derive(Debug)]
pub struct Cursor {
    path: PathBuf,
    options: LogOptions,
    /// The current file, read up to its end so far.
    file: Option<File>,
    pending: Vec<u8>,
    /// Rotations of the writer this cursor has seen.
    rotations: u64,
    /// `until` passed or the client is gone: read no more.
    done: bool,
}

impl Cursor {
    /// Reads the log as it is now: the rotated files (up to `max_file - 1`, oldest first), then
    /// the current one, with `options` applied, calling `emit` for each message (`false` from
    /// `emit` stops reading). Blocking. `rotations` is the writer's rotation count now.
    pub fn open(
        path: PathBuf,
        max_file: usize,
        rotations: u64,
        options: LogOptions,
        emit: &mut dyn FnMut(Entry) -> bool,
    ) -> io::Result<Self> {
        // The current file first, so a rotation while reading the others loses nothing.
        let current = match File::open(&path) {
            Ok(file) => Some(file),
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            Err(error) => return Err(error),
        };
        let mut cursor = Self {
            path,
            options,
            file: None,
            pending: Vec::new(),
            rotations,
            done: false,
        };
        let mut files = Vec::new();
        for n in (1..max_file.max(1)).rev() {
            match File::open(rotated(&cursor.path, n)) {
                Ok(file) => files.push(file),
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
        }
        // `tail`: count the lines first and skip all but the last ones, so memory stays the
        // same whatever the tail and the log's size. The current file is read up to its last
        // newline as counted; what is appended later is left to `read_new`.
        let (mut skip, current_limit) = match options.tail {
            None => (0, None),
            Some(n) => {
                let mut total = 0;
                for file in &files {
                    total += count_lines(file)?.0;
                }
                let mut limit = 0;
                if let Some(file) = &current {
                    let (lines, consumed) = count_lines(file)?;
                    total += lines;
                    limit = consumed;
                }
                (
                    total.saturating_sub(u64::try_from(n).unwrap_or(u64::MAX)),
                    Some(limit),
                )
            }
        };
        let mut handle = |line: &[u8], cursor: &mut Self| -> bool {
            if skip > 0 {
                skip -= 1;
                true
            } else {
                cursor.offer(line, emit)
            }
        };
        for file in files {
            let mut pending = Vec::new();
            if !read_lines(&file, &mut pending, |line| handle(line, &mut cursor))? {
                break;
            }
        }
        if let Some(file) = &current {
            let mut pending = std::mem::take(&mut cursor.pending);
            match current_limit {
                Some(limit) => read_lines(file.take(limit), &mut pending, |line| {
                    handle(line, &mut cursor)
                })?,
                None => read_lines(file, &mut pending, |line| handle(line, &mut cursor))?,
            };
            cursor.pending = pending;
        }
        cursor.file = current;
        Ok(cursor)
    }

    /// Whether reading has ended (`until` passed, or `emit` returned `false`).
    #[must_use]
    pub fn done(&self) -> bool {
        self.done
    }

    /// Passes one line to `emit` if `options` want it.
    fn offer(&mut self, line: &[u8], emit: &mut dyn FnMut(Entry) -> bool) -> bool {
        if self.done {
            return false;
        }
        let Some(entry) = Entry::parse(line) else {
            return true;
        };
        match self.options.judge(&entry) {
            Verdict::Skip => true,
            Verdict::Stop => {
                self.done = true;
                false
            }
            Verdict::Emit => {
                if !emit(entry) {
                    self.done = true;
                }
                !self.done
            }
        }
    }

    /// Reads what was appended since the last read; follows the writer to a new file after a
    /// rotation (`rotations` is the writer's count now). Blocking, but only reads what is new.
    pub fn read_new(
        &mut self,
        rotations: u64,
        emit: &mut dyn FnMut(Entry) -> bool,
    ) -> io::Result<()> {
        loop {
            if self.done {
                return Ok(());
            }
            if let Some(file) = self.file.take() {
                let mut pending = std::mem::take(&mut self.pending);
                read_lines(&file, &mut pending, |line| self.offer(line, emit))?;
                self.pending = pending;
                self.file = Some(file);
            }
            if self.file.is_some() && self.rotations >= rotations {
                return Ok(());
            }
            // Rotated (or not created when the cursor opened): continue in the current file.
            self.rotations = rotations;
            self.pending.clear();
            match File::open(&self.path) {
                Ok(file) => self.file = Some(file),
                Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
                Err(error) => return Err(error),
            }
        }
    }
}

/// Removes a container's log files (`dir` is its own directory).
pub fn remove(dir: &Path) {
    match fs::remove_dir_all(dir) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => {
            tracing::warn!(dir = %dir.display(), %error, "cannot remove the container's logs");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::containers::runtime::OutputStream::{Stderr, Stdout};

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "hafen-logs-{name}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create the test directory");
        dir
    }

    fn at(secs: u64) -> SystemTime {
        UNIX_EPOCH + Duration::from_secs(secs)
    }

    fn output(stream: OutputStream, data: &str) -> Output {
        Output {
            stream,
            data: Bytes::from(data.to_owned()),
        }
    }

    fn read_all(path: &Path, max_file: usize, options: LogOptions) -> Vec<(OutputStream, String)> {
        let mut entries = Vec::new();
        Cursor::open(path.to_owned(), max_file, 0, options, &mut |entry| {
            entries.push((entry.stream, String::from_utf8(entry.log).expect("UTF-8")));
            true
        })
        .expect("read");
        entries
    }

    fn both() -> LogOptions {
        LogOptions {
            stdout: true,
            stderr: true,
            ..LogOptions::default()
        }
    }

    #[test]
    fn writes_moby_json_lines_split_at_newlines() {
        let dir = temp_dir("write");
        let path = log_path(&dir, "abc");
        let mut writer = LogWriter::open(path.clone(), LogConfig::default()).expect("open");
        let now = UNIX_EPOCH + Duration::new(1_797_327_000, 5);
        writer
            .write(&output(Stdout, "one\ntw"), now)
            .expect("write");
        writer.write(&output(Stderr, "err\n"), now).expect("write");
        writer
            .write(&output(Stdout, "o\nthree"), now)
            .expect("write");
        writer.finish(now).expect("finish");
        let text = fs::read_to_string(&path).expect("read");
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(
            lines[0],
            r#"{"log":"one\n","stream":"stdout","time":"2026-12-15T09:30:00.000000005Z"}"#
        );
        assert_eq!(
            read_all(&path, 1, both()),
            vec![
                (Stdout, "one\n".to_owned()),
                (Stderr, "err\n".to_owned()),
                (Stdout, "two\n".to_owned()),
                (Stdout, "three".to_owned()),
            ]
        );
        fs::remove_dir_all(&dir).expect("clean up");
    }

    #[test]
    fn splits_long_lines_like_moby() {
        let dir = temp_dir("long");
        let path = log_path(&dir, "abc");
        let mut writer = LogWriter::open(path.clone(), LogConfig::default()).expect("open");
        let long = "x".repeat(MAX_MESSAGE + 3) + "\n";
        writer.write(&output(Stdout, &long), at(1)).expect("write");
        let entries = read_all(&path, 1, both());
        let lens: Vec<usize> = entries.iter().map(|(_, log)| log.len()).collect();
        assert_eq!(lens, [MAX_MESSAGE, 4]);
        fs::remove_dir_all(&dir).expect("clean up");
    }

    #[test]
    fn filters_streams_time_and_tail() {
        let dir = temp_dir("filter");
        let path = log_path(&dir, "abc");
        let mut writer = LogWriter::open(path.clone(), LogConfig::default()).expect("open");
        for (secs, stream, text) in [
            (10, Stdout, "a\n"),
            (20, Stderr, "b\n"),
            (30, Stdout, "c\n"),
            (40, Stdout, "d\n"),
        ] {
            writer
                .write(&output(stream, text), at(secs))
                .expect("write");
        }
        let texts = |options: LogOptions| -> Vec<String> {
            read_all(&path, 1, options)
                .into_iter()
                .map(|(_, log)| log.trim_end().to_owned())
                .collect()
        };
        assert_eq!(texts(both()), ["a", "b", "c", "d"]);
        let stdout = LogOptions {
            stderr: false,
            ..both()
        };
        assert_eq!(texts(stdout), ["a", "c", "d"]);
        let window = LogOptions {
            since: Some(at(20)),
            until: Some(at(30)),
            ..both()
        };
        assert_eq!(texts(window), ["b", "c"]);
        let tail = LogOptions {
            tail: Some(2),
            ..both()
        };
        assert_eq!(texts(tail), ["c", "d"]);
        // Tail first, then the filters (Moby's order).
        let tail_stderr = LogOptions {
            tail: Some(2),
            stdout: false,
            ..both()
        };
        assert_eq!(texts(tail_stderr), Vec::<String>::new());
        let none = LogOptions {
            tail: Some(0),
            ..both()
        };
        assert_eq!(texts(none), Vec::<String>::new());
        fs::remove_dir_all(&dir).expect("clean up");
    }

    #[test]
    fn rotates_and_reads_across_files() {
        let dir = temp_dir("rotate");
        let path = log_path(&dir, "abc");
        let config = LogConfig {
            driver: Driver::JsonFile,
            max_size: Some(1),
            max_file: 3,
        };
        let mut writer = LogWriter::open(path.clone(), config).expect("open");
        let mut rotations = 0;
        for text in ["1\n", "2\n", "3\n", "4\n"] {
            if writer.write(&output(Stdout, text), at(1)).expect("write") {
                rotations += 1;
            }
        }
        assert_eq!(rotations, 3);
        assert!(rotated(&path, 2).exists() && !rotated(&path, 3).exists());
        let texts: Vec<String> = read_all(&path, 3, both())
            .into_iter()
            .map(|(_, log)| log)
            .collect();
        assert_eq!(texts, ["2\n", "3\n", "4\n"]);
        fs::remove_dir_all(&dir).expect("clean up");
    }

    #[test]
    fn tail_spans_rotated_files_and_leaves_a_partial_line_to_follow() {
        let dir = temp_dir("tail");
        let path = log_path(&dir, "abc");
        let config = LogConfig {
            driver: Driver::JsonFile,
            max_size: Some(1),
            max_file: 3,
        };
        let mut writer = LogWriter::open(path.clone(), config).expect("open");
        let mut rotations = 0;
        for text in ["1\n", "2\n", "3\n", "4\n"] {
            if writer.write(&output(Stdout, text), at(1)).expect("write") {
                rotations += 1;
            }
        }
        let texts = |tail: usize| -> Vec<String> {
            let options = LogOptions {
                tail: Some(tail),
                ..both()
            };
            read_all(&path, 3, options)
                .into_iter()
                .map(|(_, log)| log)
                .collect()
        };
        assert_eq!(
            texts(2),
            ["3\n", "4\n"],
            "across the rotated and the current file"
        );
        assert_eq!(texts(9), ["2\n", "3\n", "4\n"]);

        // A line half written when the tail is read comes with the next read.
        let line = r#"{"log":"5\n","stream":"stdout","time":"2026-12-15T09:30:00Z"}"#;
        let (head, rest) = line.split_at(10);
        fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .expect("open")
            .write_all(head.as_bytes())
            .expect("append");
        let mut seen = Vec::new();
        let mut emit = |entry: Entry| {
            seen.push(String::from_utf8(entry.log).expect("UTF-8"));
            true
        };
        let options = LogOptions {
            tail: Some(1),
            ..both()
        };
        let mut cursor =
            Cursor::open(path.clone(), 3, rotations, options, &mut emit).expect("open");
        fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .expect("open")
            .write_all(format!("{rest}\n").as_bytes())
            .expect("append");
        cursor.read_new(rotations, &mut emit).expect("read new");
        assert_eq!(seen, ["4\n", "5\n"]);
        fs::remove_dir_all(&dir).expect("clean up");
    }

    #[test]
    fn follows_appends_and_rotations() {
        let dir = temp_dir("follow");
        let path = log_path(&dir, "abc");
        let config = LogConfig {
            driver: Driver::JsonFile,
            max_size: Some(100),
            max_file: 1,
        };
        let mut writer = LogWriter::open(path.clone(), config).expect("open");
        let mut seen = Vec::new();
        let mut emit = |entry: Entry| {
            seen.push(String::from_utf8(entry.log).expect("UTF-8"));
            true
        };
        let mut cursor = Cursor::open(path.clone(), 1, 0, both(), &mut emit).expect("open");
        let mut rotations = 0;
        for text in ["first\n", "second\n", "third\n"] {
            if writer.write(&output(Stdout, text), at(1)).expect("write") {
                rotations += 1;
            }
            cursor.read_new(rotations, &mut emit).expect("read new");
        }
        assert_eq!(rotations, 1, "the 100-byte limit rotates once");
        assert_eq!(seen, ["first\n", "second\n", "third\n"]);
        fs::remove_dir_all(&dir).expect("clean up");
    }

    #[test]
    fn until_stops_following() {
        let dir = temp_dir("until");
        let path = log_path(&dir, "abc");
        let mut writer = LogWriter::open(path.clone(), LogConfig::default()).expect("open");
        let options = LogOptions {
            until: Some(at(5)),
            ..both()
        };
        let mut cursor = Cursor::open(path.clone(), 1, 0, options, &mut |_| true).expect("open");
        writer
            .write(&output(Stdout, "late\n"), at(6))
            .expect("write");
        cursor
            .read_new(0, &mut |_| panic!("after until"))
            .expect("read");
        assert!(cursor.done());
        fs::remove_dir_all(&dir).expect("clean up");
    }

    #[test]
    fn details_show_the_attributes_of_log_options() {
        // Moby's TestLogsWithDetails: `--label foo=bar -e baz=qux --log-opt labels=foo
        // --log-opt env=baz`, then `docker logs --details --timestamps`.
        let labels = BTreeMap::from([
            ("foo".to_owned(), "bar".to_owned()),
            ("other".to_owned(), "x".to_owned()),
        ]);
        let env = ["baz=qux".to_owned(), "PATH=/bin".to_owned()];
        let log_config =
            json!({"Type": "json-file", "Config": {"labels": "foo,missing", "env": "baz"}});
        let attrs = extra_attributes(Some(&log_config), &labels, &env);
        assert_eq!(
            attrs,
            BTreeMap::from([
                ("baz".to_owned(), "qux".to_owned()),
                ("foo".to_owned(), "bar".to_owned()),
            ])
        );
        assert!(extra_attributes(None, &labels, &env).is_empty());

        let dir = temp_dir("details");
        let path = log_path(&dir, "abc");
        let mut writer = LogWriter::open(path.clone(), LogConfig::default())
            .expect("open")
            .with_attrs(attrs);
        writer
            .write(
                &output(Stdout, "hello\n"),
                UNIX_EPOCH + Duration::new(1_797_327_000, 5),
            )
            .expect("write");
        let text = fs::read_to_string(&path).expect("read");
        assert_eq!(
            text,
            "{\"log\":\"hello\\n\",\"stream\":\"stdout\",\"attrs\":{\"baz\":\"qux\",\"foo\":\"bar\"},\"time\":\"2026-12-15T09:30:00.000000005Z\"}\n"
        );
        let entry = Entry::parse(text.trim_end().as_bytes()).expect("entry");
        let raw = Encoder::new(true);
        assert_eq!(
            entry.encode(raw, true, true),
            "2026-12-15T09:30:00.000000005Z baz=qux,foo=bar hello\n"
        );
        assert_eq!(entry.encode(raw, false, false), "hello\n");
        // Without attributes, `details` still adds the separating space; keys and values are
        // query-escaped.
        let mut bare = entry.clone();
        bare.attrs.clear();
        assert_eq!(bare.encode(raw, false, true), " hello\n");
        bare.attrs.insert("a b".to_owned(), "c,d=e".to_owned());
        assert_eq!(bare.encode(raw, false, true), "a+b=c%2Cd%3De hello\n");
        fs::remove_dir_all(&dir).expect("clean up");
    }

    #[test]
    fn parses_log_options() {
        let query = Query::parse(Some(
            "stdout=1&follow=true&timestamps=1&since=1700000000.5&until=1700000100&tail=10",
        ));
        let options = LogOptions::parse(&query).expect("valid");
        assert!(options.stdout && !options.stderr && options.follow && options.timestamps);
        assert_eq!(
            options.since,
            Some(UNIX_EPOCH + Duration::new(1_700_000_000, 500_000_000))
        );
        assert_eq!(options.until, Some(at(1_700_000_100)));
        assert_eq!(options.tail, Some(10));
        // Moby's TestLogsAPIUntilDefaultValue: `until=0` is no limit.
        let default =
            LogOptions::parse(&Query::parse(Some("stdout=1&until=0&details=1"))).expect("valid");
        assert_eq!(default.until, None);
        assert!(default.details);
        let all = LogOptions::parse(&Query::parse(Some("stderr=1&tail=all"))).expect("valid");
        assert_eq!(all.tail, None);
        assert_eq!(
            LogOptions::parse(&Query::parse(Some("follow=1"))),
            Err("Bad parameters: you must choose at least one stream".to_owned())
        );
        assert!(LogOptions::parse(&Query::parse(Some("stdout=1&since=soon"))).is_err());
    }

    #[test]
    fn resolves_log_config() {
        let mut extra = Map::new();
        let (config, warning) = LogConfig::resolve(&mut extra).expect("default");
        assert_eq!(config, LogConfig::default());
        assert_eq!(warning, None);
        assert_eq!(
            extra["LogConfig"],
            json!({"Type": "json-file", "Config": {}})
        );

        let mut extra = Map::new();
        extra.insert(
            "LogConfig".to_owned(),
            json!({"Type": "json-file", "Config": {"max-size": "10m", "max-file": "3"}}),
        );
        let (config, _) = LogConfig::resolve(&mut extra).expect("valid");
        assert_eq!(config.max_size, Some(10 << 20));
        assert_eq!(config.max_file, 3);

        let mut extra = Map::new();
        extra.insert("LogConfig".to_owned(), json!({"Type": "none"}));
        assert_eq!(
            LogConfig::resolve(&mut extra).expect("valid").0.driver,
            Driver::None
        );

        let mut extra = Map::new();
        extra.insert("LogConfig".to_owned(), json!({"Type": "syslog"}));
        let (config, warning) = LogConfig::resolve(&mut extra).expect("falls back");
        assert_eq!(config.driver, Driver::JsonFile);
        assert!(warning.expect("a warning").contains("syslog"));

        let mut extra = Map::new();
        extra.insert(
            "LogConfig".to_owned(),
            json!({"Type": "json-file", "Config": {"max-file": "0"}}),
        );
        assert!(LogConfig::resolve(&mut extra).is_err());

        let refused = |config: Value| {
            let mut extra = Map::new();
            extra.insert("LogConfig".to_owned(), config);
            LogConfig::resolve(&mut extra).expect_err("refused")
        };
        assert_eq!(
            refused(json!({"Type": "json-file", "Config": {"invalid": "true"}})),
            "unknown log opt 'invalid' for json-file log driver"
        );
        assert_eq!(
            refused(json!({"Config": {"invalid": "true"}})),
            "unknown log opt 'invalid' for json-file log driver"
        );
        assert_eq!(
            refused(json!({"Type": "local", "Config": {"tag": "x"}})),
            "unknown log opt 'tag' for log driver local"
        );
        assert_eq!(
            refused(json!({"Config": {"mode": "lossy"}})),
            "logger: logging mode not supported: lossy"
        );
        assert_eq!(
            refused(json!({"Config": {"max-buffer-size": "4m"}})),
            "logger: max-buffer-size option is only supported with 'mode=non-blocking'"
        );
        for config in [
            json!({"Type": "none", "Config": {"invalid": "true"}}),
            json!({"Type": "syslog", "Config": {"syslog-address": "udp://x:514"}}),
            json!({"Config": {"mode": "non-blocking", "max-buffer-size": "4m", "tag": "{{.Name}}"}}),
        ] {
            let mut extra = Map::new();
            extra.insert("LogConfig".to_owned(), config.clone());
            assert!(LogConfig::resolve(&mut extra).is_ok(), "{config}");
        }
    }

    #[test]
    fn parses_sizes_like_docker() {
        assert_eq!(parse_size("10m"), Ok(10 << 20));
        assert_eq!(parse_size("1.5k"), Ok(1536));
        assert_eq!(parse_size("2GiB"), Ok(2 << 30));
        assert_eq!(parse_size("512"), Ok(512));
        assert_eq!(parse_size("3 MB"), Ok(3 << 20));
        assert!(parse_size("ten").is_err());
        assert!(parse_size("5x").is_err());
        assert!(parse_size("0").is_err());
    }
}
