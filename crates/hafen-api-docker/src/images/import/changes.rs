//! `docker import --change`: Dockerfile instructions applied to the new image's container
//! config, as Moby's `BuildFromConfig` does.
//!
//! Only the instructions Moby accepts for a change are allowed (`CMD`, `ENTRYPOINT`, `ENV`,
//! `EXPOSE`, `HEALTHCHECK`, `LABEL`, `ONBUILD`, `STOPSIGNAL`, `USER`, `VOLUME`, `WORKDIR`); every
//! other one fails with Moby's `<name> is not a valid change command`. Changes are joined with
//! newlines as Moby joins them, so a change may continue on the next one with a trailing `\`.
//! Arguments are processed as `BuildKit`'s Dockerfile frontend does: quotes and escapes, and
//! `$VAR`/`${VAR}`/`${VAR:-default}`/`${VAR:+alt}` expanded from the `ENV` set so far for `ENV`,
//! `LABEL`, `EXPOSE`, `USER`, `WORKDIR`, `VOLUME` and `STOPSIGNAL`; `CMD`, `ENTRYPOINT` and
//! `HEALTHCHECK` take JSON (exec) or shell form (`/bin/sh -c`). Pure, no I/O.

use std::collections::{BTreeMap, BTreeSet};

use serde::ser::SerializeMap as _;
use serde::{Serialize, Serializer};

use crate::containers::signal;

/// The instructions `--change` accepts (Moby's `validCommitCommands`).
const VALID: [&str; 11] = [
    "cmd",
    "entrypoint",
    "env",
    "expose",
    "healthcheck",
    "label",
    "onbuild",
    "stopsignal",
    "user",
    "volume",
    "workdir",
];

/// The shell of shell-form commands (Linux; `SHELL` is not a valid change).
const SHELL: [&str; 2] = ["/bin/sh", "-c"];

/// Largest number of changes and of bytes in them: far above any real use, so a hostile query
/// cannot make the parser work for long.
const MAX_CHANGES: usize = 1024;
const MAX_BYTES: usize = 1 << 20;

/// Shortest health check interval Moby accepts (other than 0).
const MIN_HEALTH_INTERVAL_NANOS: i64 = 1_000_000;

/// `ExposedPorts` and `Volumes`: a set written as an object with empty objects as values.
fn object_of_empty<S: Serializer>(
    set: &BTreeSet<String>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    let mut map = serializer.serialize_map(Some(set.len()))?;
    for key in set {
        map.serialize_entry(key, &serde_json::Map::new())?;
    }
    map.end()
}

/// A health check as the image config stores it (durations in nanoseconds).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Healthcheck {
    #[serde(rename = "Test")]
    pub test: Vec<String>,
    #[serde(rename = "Interval", skip_serializing_if = "is_zero")]
    pub interval: i64,
    #[serde(rename = "Timeout", skip_serializing_if = "is_zero")]
    pub timeout: i64,
    #[serde(rename = "StartPeriod", skip_serializing_if = "is_zero")]
    pub start_period: i64,
    #[serde(rename = "StartInterval", skip_serializing_if = "is_zero")]
    pub start_interval: i64,
    #[serde(rename = "Retries", skip_serializing_if = "is_zero")]
    pub retries: i64,
}

#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde's skip_serializing_if passes a reference"
)]
fn is_zero(value: &i64) -> bool {
    *value == 0
}

/// The container defaults of an image (the `config` of its OCI image config) as far as changes
/// set them; empty fields are left out, as Moby writes them.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct ContainerConfig {
    #[serde(rename = "User", skip_serializing_if = "String::is_empty")]
    pub user: String,
    #[serde(
        rename = "ExposedPorts",
        skip_serializing_if = "BTreeSet::is_empty",
        serialize_with = "object_of_empty"
    )]
    pub exposed_ports: BTreeSet<String>,
    #[serde(rename = "Env", skip_serializing_if = "Vec::is_empty")]
    pub env: Vec<String>,
    #[serde(rename = "Entrypoint", skip_serializing_if = "Vec::is_empty")]
    pub entrypoint: Vec<String>,
    #[serde(rename = "Cmd", skip_serializing_if = "Vec::is_empty")]
    pub cmd: Vec<String>,
    #[serde(
        rename = "Volumes",
        skip_serializing_if = "BTreeSet::is_empty",
        serialize_with = "object_of_empty"
    )]
    pub volumes: BTreeSet<String>,
    #[serde(rename = "WorkingDir", skip_serializing_if = "String::is_empty")]
    pub working_dir: String,
    #[serde(rename = "Labels", skip_serializing_if = "BTreeMap::is_empty")]
    pub labels: BTreeMap<String, String>,
    #[serde(rename = "StopSignal", skip_serializing_if = "String::is_empty")]
    pub stop_signal: String,
    #[serde(rename = "Healthcheck", skip_serializing_if = "Option::is_none")]
    pub healthcheck: Option<Healthcheck>,
    #[serde(rename = "OnBuild", skip_serializing_if = "Vec::is_empty")]
    pub on_build: Vec<String>,
    /// Set by no change (`SHELL` is not one); `docker commit` keeps the container's.
    #[serde(rename = "Shell", skip_serializing_if = "Vec::is_empty")]
    pub shell: Vec<String>,
}

/// One instruction: its lowercase name and its arguments (trimmed).
#[derive(Debug)]
struct Instruction<'a> {
    name: String,
    args: &'a str,
}

/// Applies `changes` to an empty config, as `docker import` does. The error is Moby's text.
pub fn apply(changes: &[String]) -> Result<ContainerConfig, String> {
    apply_to(ContainerConfig::default(), changes)
}

/// Applies `changes` to `config`, as `docker commit` does with the container's config: `ENV`
/// replaces a variable in place and expands `$VAR` from the variables `config` has already.
pub fn apply_to(config: ContainerConfig, changes: &[String]) -> Result<ContainerConfig, String> {
    if changes.len() > MAX_CHANGES || changes.iter().map(String::len).sum::<usize>() > MAX_BYTES {
        return Err("too many changes".to_owned());
    }
    let text = changes.join("\n");
    let lines = logical_lines(&text);
    let instructions: Vec<Instruction<'_>> = lines
        .iter()
        .map(|line| {
            let (name, args) = line
                .split_once(char::is_whitespace)
                .unwrap_or((line.as_str(), ""));
            Instruction {
                name: name.to_ascii_lowercase(),
                args: args.trim(),
            }
        })
        .collect();
    // Moby checks every instruction before it applies the first.
    if let Some(invalid) = instructions
        .iter()
        .find(|i| !VALID.contains(&i.name.as_str()))
    {
        return Err(format!("{} is not a valid change command", invalid.name));
    }
    let mut state = State {
        config,
        cmd_set: false,
    };
    for instruction in &instructions {
        state.dispatch(instruction)?;
    }
    Ok(state.config)
}

/// The lines of a Dockerfile without comments and blank lines, with continuations (`\` at the
/// end of a line) joined.
fn logical_lines(text: &str) -> Vec<String> {
    let mut lines = Vec::new();
    let mut current = String::new();
    let mut continued = false;
    for line in text.lines() {
        let trimmed = line.trim();
        // Comments are dropped, also inside a continuation.
        if trimmed.starts_with('#') || (trimmed.is_empty() && !continued) {
            continue;
        }
        let (content, joins_next) = match line.trim_end().strip_suffix('\\') {
            Some(content) => (content, true),
            None => (line, false),
        };
        current.push_str(if continued {
            content
        } else {
            content.trim_start()
        });
        continued = joins_next;
        if !joins_next {
            let done = std::mem::take(&mut current);
            if !done.trim().is_empty() {
                lines.push(done.trim().to_owned());
            }
        }
    }
    if !current.trim().is_empty() {
        lines.push(current.trim().to_owned());
    }
    lines
}

#[derive(Debug, Default)]
struct State {
    config: ContainerConfig,
    /// Whether a `CMD` came before: `ENTRYPOINT` resets `Cmd` otherwise.
    cmd_set: bool,
}

/// `CMD`/`ENTRYPOINT`/`HEALTHCHECK CMD` arguments: a JSON array of strings (exec form) or a
/// command line for the shell.
#[derive(Debug, PartialEq, Eq)]
enum Command {
    Exec(Vec<String>),
    Shell(String),
}

impl Command {
    fn parse(args: &str) -> Self {
        if args.starts_with('[')
            && let Ok(exec) = serde_json::from_str::<Vec<String>>(args)
        {
            return Self::Exec(exec);
        }
        Self::Shell(args.to_owned())
    }

    fn with_shell(self) -> Vec<String> {
        match self {
            Self::Exec(exec) => exec,
            Self::Shell(line) => SHELL
                .iter()
                .map(|&s| s.to_owned())
                .chain(std::iter::once(line))
                .collect(),
        }
    }
}

fn at_least_one(name: &str) -> String {
    format!(
        "{} requires at least one argument",
        name.to_ascii_uppercase()
    )
}

fn exactly_one(name: &str) -> String {
    format!(
        "{} requires exactly one argument",
        name.to_ascii_uppercase()
    )
}

impl State {
    fn dispatch(&mut self, instruction: &Instruction<'_>) -> Result<(), String> {
        let Instruction { name, args } = instruction;
        let name = name.as_str();
        let args = *args;
        match name {
            "cmd" => {
                if args.is_empty() {
                    return Err(at_least_one(name));
                }
                self.config.cmd = Command::parse(args).with_shell();
                self.cmd_set = true;
            }
            "entrypoint" => {
                if args.is_empty() {
                    return Err(at_least_one(name));
                }
                self.config.entrypoint = Command::parse(args).with_shell();
                if !self.cmd_set {
                    self.config.cmd.clear();
                }
            }
            "env" => {
                // Every value is expanded with the environment from before this instruction.
                let env = self.config.env.clone();
                for (key, value) in name_values("ENV", args, &env)? {
                    set_env(&mut self.config.env, &key, &value);
                }
            }
            "label" => {
                for (key, value) in name_values("LABEL", args, &self.config.env)? {
                    self.config.labels.insert(key, value);
                }
            }
            "expose" => self.expose(args)?,
            "user" => {
                if args.is_empty() {
                    return Err(exactly_one(name));
                }
                self.config.user = process_word(args, &self.config.env)?;
            }
            "workdir" => {
                if args.is_empty() {
                    return Err(exactly_one(name));
                }
                let requested = process_word(args, &self.config.env)?;
                self.config.working_dir = normalize_workdir(&self.config.working_dir, &requested)?;
            }
            "volume" => self.volume(args)?,
            "stopsignal" => {
                if args.is_empty() {
                    return Err(exactly_one(name));
                }
                let stop_signal = process_word(args, &self.config.env)?;
                signal::parse(&stop_signal).map_err(|error| error.to_string())?;
                self.config.stop_signal = stop_signal;
            }
            "healthcheck" => self.config.healthcheck = Some(healthcheck(args)?),
            "onbuild" => {
                let trigger = args
                    .split_whitespace()
                    .next()
                    .ok_or_else(|| at_least_one(name))?
                    .to_ascii_uppercase();
                match trigger.as_str() {
                    "ONBUILD" => {
                        return Err(
                            "Chaining ONBUILD via `ONBUILD ONBUILD` isn't allowed".to_owned()
                        );
                    }
                    "MAINTAINER" | "FROM" => {
                        return Err(format!("{trigger} isn't allowed as an ONBUILD trigger"));
                    }
                    _ => self.config.on_build.push(args.to_owned()),
                }
            }
            _ => return Err(format!("{name} is not a valid change command")),
        }
        Ok(())
    }
}

impl State {
    fn expose(&mut self, args: &str) -> Result<(), String> {
        let words = split_words(args);
        if words.is_empty() {
            return Err(at_least_one("expose"));
        }
        for word in words {
            let spec = process_word(&word, &self.config.env)?;
            self.config.exposed_ports.extend(exposed_ports(&spec)?);
        }
        Ok(())
    }

    fn volume(&mut self, args: &str) -> Result<(), String> {
        let volumes = match Command::parse(args) {
            Command::Exec(volumes) => volumes,
            Command::Shell(_) => split_words(args),
        };
        if volumes.is_empty() {
            return Err(at_least_one("volume"));
        }
        for volume in volumes {
            let volume = process_word(volume.trim(), &self.config.env)?;
            let volume = volume.trim();
            if volume.is_empty() {
                return Err("VOLUME specified can not be an empty string".to_owned());
            }
            self.config.volumes.insert(volume.to_owned());
        }
        Ok(())
    }
}

/// Sets `key` in `env`, replacing an earlier value.
fn set_env(env: &mut Vec<String>, key: &str, value: &str) {
    let entry = format!("{key}={value}");
    let prefix = format!("{key}=");
    match env.iter_mut().find(|e| e.starts_with(&prefix)) {
        Some(existing) => *existing = entry,
        None => env.push(entry),
    }
}

/// The value of `key` in `env` (`KEY=value` entries).
fn lookup<'a>(env: &'a [String], key: &str) -> Option<&'a str> {
    env.iter().rev().find_map(|entry| {
        entry
            .strip_prefix(key)
            .and_then(|rest| rest.strip_prefix('='))
    })
}

/// `ENV`/`LABEL` arguments: `k=v k2="v 2"`, or the old form `k some value`. Keys and values are
/// unquoted and expanded with `env`.
fn name_values(
    instruction: &str,
    args: &str,
    env: &[String],
) -> Result<Vec<(String, String)>, String> {
    let words = split_words(args);
    let Some(first) = words.first() else {
        return Err(at_least_one(instruction));
    };
    let pairs: Vec<(String, String)> = if first.contains('=') {
        words
            .iter()
            .map(|word| {
                word.split_once('=')
                    .map(|(k, v)| (k.to_owned(), v.to_owned()))
                    .ok_or_else(|| {
                        format!(
                            "Syntax error - can't find = in {word:?}. Must be of the form: name=value"
                        )
                    })
            })
            .collect::<Result<_, _>>()?
    } else {
        let Some((key, value)) = args.split_once(char::is_whitespace) else {
            return Err(format!("{instruction} must have two arguments"));
        };
        vec![(key.to_owned(), value.trim_start().to_owned())]
    };
    pairs
        .into_iter()
        .map(|(key, value)| {
            let key = process_word(&key, env)?;
            if key.is_empty() {
                return Err(format!("{instruction} names can not be blank"));
            }
            Ok((key, process_word(&value, env)?))
        })
        .collect()
}

/// Splits on whitespace outside quotes, keeping quotes and escapes in the words (`BuildKit`'s
/// `parseWords`).
fn split_words(text: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut word = String::new();
    let mut quote: Option<char> = None;
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        match quote {
            Some(q) => {
                word.push(c);
                if c == q {
                    quote = None;
                }
            }
            None if c.is_whitespace() => {
                if !word.is_empty() {
                    words.push(std::mem::take(&mut word));
                }
            }
            None => {
                if c == '\'' || c == '"' {
                    quote = Some(c);
                }
                word.push(c);
                if c == '\\'
                    && let Some(next) = chars.next()
                {
                    word.push(next);
                }
            }
        }
    }
    if !word.is_empty() {
        words.push(word);
    }
    words
}

/// Removes quotes and escapes from `word` and expands variables from `env`, without splitting
/// it (the shell lexer's `ProcessWord`).
fn process_word(word: &str, env: &[String]) -> Result<String, String> {
    let chars: Vec<char> = word.chars().collect();
    let mut out = String::new();
    let mut at = 0;
    while at < chars.len() {
        let c = chars[at];
        at += 1;
        match c {
            '\\' => {
                if let Some(&next) = chars.get(at) {
                    out.push(next);
                    at += 1;
                }
            }
            '\'' => {
                let end = chars[at..]
                    .iter()
                    .position(|&c| c == '\'')
                    .ok_or("unexpected end of statement while looking for matching single-quote")?;
                out.extend(&chars[at..at + end]);
                at += end + 1;
            }
            '"' => loop {
                let Some(&c) = chars.get(at) else {
                    return Err(
                        "unexpected end of statement while looking for matching double-quote"
                            .to_owned(),
                    );
                };
                at += 1;
                match c {
                    '"' => break,
                    '\\' if matches!(chars.get(at), Some('"' | '$' | '\\')) => {
                        out.push(chars[at]);
                        at += 1;
                    }
                    '$' => at = expand(&chars, at, env, &mut out)?,
                    c => out.push(c),
                }
            },
            '$' => at = expand(&chars, at, env, &mut out)?,
            c => out.push(c),
        }
    }
    Ok(out)
}

fn is_name_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

/// Expands the variable after a `$` at `chars[at..]` into `out`; returns where it ended.
fn expand(chars: &[char], at: usize, env: &[String], out: &mut String) -> Result<usize, String> {
    match chars.get(at) {
        Some('{') => {
            // The matching brace, counting nested `${…}` in a default value.
            let mut depth = 0;
            let mut end = None;
            for (i, &c) in chars.iter().enumerate().skip(at + 1) {
                match c {
                    '{' if i > 0 && chars[i - 1] == '$' => depth += 1,
                    '}' if depth == 0 => {
                        end = Some(i);
                        break;
                    }
                    '}' => depth -= 1,
                    _ => {}
                }
            }
            let end = end.ok_or("missing '}' in variable substitution")?;
            let inner: String = chars[at + 1..end].iter().collect();
            let name_len = inner
                .find(|c: char| !is_name_char(c))
                .unwrap_or(inner.len());
            let (name, rest) = inner.split_at(name_len);
            if name.is_empty() {
                return Err(format!("bad substitution: ${{{inner}}}"));
            }
            let value = lookup(env, name);
            let (op, word) = if let Some(word) = rest.strip_prefix(":-") {
                (":-", word)
            } else if let Some(word) = rest.strip_prefix(":+") {
                (":+", word)
            } else if let Some(word) = rest.strip_prefix('-') {
                ("-", word)
            } else if let Some(word) = rest.strip_prefix('+') {
                ("+", word)
            } else if rest.is_empty() {
                ("", "")
            } else {
                return Err(format!("unsupported modifier in ${{{inner}}}"));
            };
            let expanded = match op {
                ":-" if value.is_none_or(str::is_empty) => process_word(word, env)?,
                "-" if value.is_none() => process_word(word, env)?,
                ":+" if value.is_some_and(|v| !v.is_empty()) => process_word(word, env)?,
                "+" if value.is_some() => process_word(word, env)?,
                ":+" | "+" => String::new(),
                _ => value.unwrap_or_default().to_owned(),
            };
            out.push_str(&expanded);
            Ok(end + 1)
        }
        Some(&c) if is_name_char(c) => {
            let len = chars[at..]
                .iter()
                .position(|&c| !is_name_char(c))
                .unwrap_or(chars.len() - at);
            let name: String = chars[at..at + len].iter().collect();
            out.push_str(lookup(env, &name).unwrap_or_default());
            Ok(at + len)
        }
        // A `$` before anything else stays.
        _ => {
            out.push('$');
            Ok(at)
        }
    }
}

/// `80`, `80/udp`, `8000-8010/tcp` → `80/tcp`, … (one entry per port of a range).
fn exposed_ports(spec: &str) -> Result<Vec<String>, String> {
    let (ports, protocol) = spec.split_once('/').unwrap_or((spec, "tcp"));
    let protocol = protocol.to_ascii_lowercase();
    if !matches!(protocol.as_str(), "tcp" | "udp" | "sctp") {
        return Err(format!("invalid proto: {protocol}"));
    }
    let invalid = || format!("invalid containerPort: {ports}");
    let (first, last) = ports.split_once('-').unwrap_or((ports, ports));
    let first: u16 = first.parse().map_err(|_| invalid())?;
    let last: u16 = last.parse().map_err(|_| invalid())?;
    if first == 0 || last < first {
        return Err(invalid());
    }
    Ok((first..=last).map(|p| format!("{p}/{protocol}")).collect())
}

/// `WORKDIR`: a relative path is relative to the current one; the result is clean and absolute.
fn normalize_workdir(current: &str, requested: &str) -> Result<String, String> {
    if requested.is_empty() {
        return Err("cannot normalize nothing".to_owned());
    }
    let joined = if requested.starts_with('/') {
        requested.to_owned()
    } else {
        format!("/{current}/{requested}")
    };
    let mut parts: Vec<&str> = Vec::new();
    for part in joined.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            part => parts.push(part),
        }
    }
    Ok(format!("/{}", parts.join("/")))
}

/// `HEALTHCHECK [--interval=…] [--timeout=…] [--start-period=…] [--start-interval=…]
/// [--retries=…] CMD …` or `HEALTHCHECK NONE`.
fn healthcheck(args: &str) -> Result<Healthcheck, String> {
    let mut rest = args;
    let mut flags = Vec::new();
    while let Some(flag) = rest.strip_prefix("--") {
        let (flag, after) = flag.split_once(char::is_whitespace).unwrap_or((flag, ""));
        let (name, value) = flag.split_once('=').unwrap_or((flag, ""));
        flags.push((name.to_owned(), value.to_owned()));
        rest = after.trim_start();
    }
    let (kind, command) = rest
        .split_once(char::is_whitespace)
        .map_or((rest, ""), |(k, c)| (k, c.trim()));
    if kind.is_empty() {
        return Err(at_least_one("healthcheck"));
    }
    let kind = kind.to_ascii_uppercase();
    if kind == "NONE" {
        if !command.is_empty() || !flags.is_empty() {
            return Err("HEALTHCHECK NONE takes no arguments".to_owned());
        }
        return Ok(Healthcheck {
            test: vec!["NONE".to_owned()],
            ..Healthcheck::default()
        });
    }
    let mut health = Healthcheck::default();
    for (name, value) in &flags {
        match name.as_str() {
            "interval" => health.interval = interval(name, value)?,
            "timeout" => health.timeout = interval(name, value)?,
            "start-period" => health.start_period = interval(name, value)?,
            "start-interval" => health.start_interval = interval(name, value)?,
            "retries" => {
                let retries: i32 = value
                    .parse()
                    .map_err(|_| format!("invalid value for --retries: {value:?}"))?;
                if retries < 0 {
                    return Err(format!("--retries cannot be negative ({retries})"));
                }
                health.retries = i64::from(retries);
            }
            _ => return Err(format!("Unknown flag: {name}")),
        }
    }
    if kind != "CMD" {
        return Err(format!("Unknown type {kind:?} in HEALTHCHECK (try CMD)"));
    }
    let test = match Command::parse(command) {
        Command::Exec(exec) if !exec.is_empty() => {
            std::iter::once("CMD".to_owned()).chain(exec).collect()
        }
        Command::Shell(line) if !line.is_empty() => vec!["CMD-SHELL".to_owned(), line],
        _ => return Err("Missing command after HEALTHCHECK CMD".to_owned()),
    };
    health.test = test;
    Ok(health)
}

/// A health check duration flag in nanoseconds; empty is 0.
fn interval(name: &str, value: &str) -> Result<i64, String> {
    if value.is_empty() {
        return Ok(0);
    }
    let nanos = go_duration(value)?;
    if nanos < 0 {
        return Err(format!("Interval \"{name}\" cannot be negative"));
    }
    if nanos != 0 && nanos < MIN_HEALTH_INTERVAL_NANOS {
        return Err(format!("Interval \"{name}\" cannot be less than 1ms"));
    }
    Ok(nanos)
}

/// A Go duration (`1m30s`, `1.5h`, `250ms`) in nanoseconds, as `time.ParseDuration` reads it.
pub(crate) fn go_duration(text: &str) -> Result<i64, String> {
    let invalid = || format!("time: invalid duration {text:?}");
    let (negative, mut rest) = match text.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, text.strip_prefix('+').unwrap_or(text)),
    };
    if rest == "0" {
        return Ok(0);
    }
    if rest.is_empty() {
        return Err(invalid());
    }
    let mut total: f64 = 0.0;
    while !rest.is_empty() {
        let number_len = rest
            .find(|c: char| !(c.is_ascii_digit() || c == '.'))
            .ok_or_else(|| format!("time: missing unit in duration {text:?}"))?;
        let number: f64 = rest[..number_len].parse().map_err(|_| invalid())?;
        rest = &rest[number_len..];
        let unit_len = rest
            .find(|c: char| c.is_ascii_digit() || c == '.')
            .unwrap_or(rest.len());
        let unit = match &rest[..unit_len] {
            "ns" => 1.0,
            "us" | "µs" | "μs" => 1e3,
            "ms" => 1e6,
            "s" => 1e9,
            "m" => 60e9,
            "h" => 3600e9,
            other => return Err(format!("time: unknown unit {other:?} in duration {text:?}")),
        };
        rest = &rest[unit_len..];
        total += number * unit;
    }
    // `i64::MAX` nanoseconds is about 292 years.
    #[expect(
        clippy::cast_precision_loss,
        clippy::cast_possible_truncation,
        reason = "bounded by the range check"
    )]
    if total.is_finite() && total < i64::MAX as f64 {
        let nanos = total.round() as i64;
        Ok(if negative { -nanos } else { nanos })
    } else {
        Err(invalid())
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn changes(lines: &[&str]) -> Result<ContainerConfig, String> {
        apply(&lines.iter().map(|&l| l.to_owned()).collect::<Vec<_>>())
    }

    fn json_of(lines: &[&str]) -> serde_json::Value {
        serde_json::to_value(changes(lines).expect("valid changes")).expect("json")
    }

    #[test]
    fn no_changes_is_an_empty_config() {
        assert_eq!(json_of(&[]), json!({}));
    }

    #[test]
    fn cmd_and_entrypoint_in_exec_and_shell_form() {
        assert_eq!(
            json_of(&[r#"CMD ["/bin/echo", "hi"]"#]),
            json!({"Cmd": ["/bin/echo", "hi"]})
        );
        assert_eq!(
            json_of(&["cmd echo $HOME  && true"]),
            json!({"Cmd": ["/bin/sh", "-c", "echo $HOME  && true"]})
        );
        // Not a JSON array of strings: shell form.
        assert_eq!(
            json_of(&["CMD [1, 2]"]),
            json!({"Cmd": ["/bin/sh", "-c", "[1, 2]"]})
        );
        // ENTRYPOINT resets an image's CMD, unless a CMD came before it.
        assert_eq!(
            json_of(&["ENTRYPOINT top -b"]),
            json!({"Entrypoint": ["/bin/sh", "-c", "top -b"]})
        );
        assert_eq!(
            json_of(&["CMD [\"-b\"]", "ENTRYPOINT [\"top\"]"]),
            json!({"Entrypoint": ["top"], "Cmd": ["-b"]})
        );
        assert_eq!(
            changes(&["CMD"]).expect_err("empty"),
            "CMD requires at least one argument"
        );
    }

    #[test]
    fn env_in_both_forms_with_expansion() {
        let config = changes(&[
            "ENV A=1 B=\"two words\" C='$A'",
            "ENV D=$A${B:+-set} E=${MISSING:-fallback}",
            "ENV OLD value with spaces",
            "ENV A=3 F=$A",
        ])
        .expect("valid");
        assert_eq!(
            config.env,
            [
                "A=3",
                "B=two words",
                "C=$A",
                "D=1-set",
                "E=fallback",
                "OLD=value with spaces",
                // Expanded with the environment from before the instruction, as Docker does.
                "F=1"
            ]
        );
        assert_eq!(
            changes(&["ENV A=1 B"]).expect_err("no ="),
            "Syntax error - can't find = in \"B\". Must be of the form: name=value"
        );
        assert_eq!(
            changes(&["ENV A"]).expect_err("one word"),
            "ENV must have two arguments"
        );
        assert_eq!(
            changes(&["ENV =x"]).expect_err("blank"),
            "ENV names can not be blank"
        );
        assert!(changes(&["ENV A=\"open"]).is_err());
    }

    #[test]
    fn labels_ports_volumes_and_the_rest() {
        assert_eq!(
            json_of(&[
                "ENV PORT=8080",
                "LABEL org.example.name=\"my app\" version=1",
                "EXPOSE $PORT 53/udp 9000-9002",
                "VOLUME /data /cache",
                "VOLUME [\"/json\"]",
                "USER app:app",
                "WORKDIR /srv",
                "WORKDIR app/../www",
                "STOPSIGNAL SIGINT",
                "ONBUILD RUN make",
            ]),
            json!({
                "User": "app:app",
                "ExposedPorts": {
                    "53/udp": {}, "8080/tcp": {}, "9000/tcp": {}, "9001/tcp": {}, "9002/tcp": {}
                },
                "Env": ["PORT=8080"],
                "Volumes": {"/cache": {}, "/data": {}, "/json": {}},
                "WorkingDir": "/srv/www",
                "Labels": {"org.example.name": "my app", "version": "1"},
                "StopSignal": "SIGINT",
                "OnBuild": ["RUN make"]
            })
        );
        assert_eq!(
            changes(&["STOPSIGNAL SIGNOPE"]).expect_err("signal"),
            "Invalid signal: SIGNOPE"
        );
        assert!(changes(&["EXPOSE 0"]).is_err());
        assert!(changes(&["EXPOSE 80/foo"]).is_err());
        assert!(changes(&["EXPOSE 90-80"]).is_err());
        assert_eq!(
            changes(&["VOLUME [\"\"]"]).expect_err("empty"),
            "VOLUME specified can not be an empty string"
        );
        assert_eq!(
            changes(&["ONBUILD FROM x"]).expect_err("trigger"),
            "FROM isn't allowed as an ONBUILD trigger"
        );
    }

    #[test]
    fn healthchecks() {
        assert_eq!(
            json_of(&[
                "HEALTHCHECK --interval=1m30s --timeout=5s --start-period=1.5s --retries=3 CMD curl -f http://localhost/"
            ]),
            json!({"Healthcheck": {
                "Test": ["CMD-SHELL", "curl -f http://localhost/"],
                "Interval": 90_000_000_000_i64,
                "Timeout": 5_000_000_000_i64,
                "StartPeriod": 1_500_000_000_i64,
                "Retries": 3
            }})
        );
        assert_eq!(
            json_of(&["HEALTHCHECK CMD [\"/bin/check\", \"-q\"]"]),
            json!({"Healthcheck": {"Test": ["CMD", "/bin/check", "-q"]}})
        );
        assert_eq!(
            json_of(&["HEALTHCHECK NONE"]),
            json!({"Healthcheck": {"Test": ["NONE"]}})
        );
        assert!(changes(&["HEALTHCHECK --interval=1us CMD x"]).is_err());
        assert!(changes(&["HEALTHCHECK --retries=-1 CMD x"]).is_err());
        assert!(changes(&["HEALTHCHECK --nope=1 CMD x"]).is_err());
        assert!(changes(&["HEALTHCHECK RUN x"]).is_err());
        assert!(changes(&["HEALTHCHECK CMD"]).is_err());
        assert!(changes(&["HEALTHCHECK NONE x"]).is_err());
    }

    #[test]
    fn only_moby_s_change_commands_are_valid() {
        assert_eq!(
            changes(&["ENV A=1", "RUN make"]).expect_err("RUN"),
            "run is not a valid change command"
        );
        assert_eq!(
            changes(&["FROM scratch"]).expect_err("FROM"),
            "from is not a valid change command"
        );
        assert!(changes(&["SHELL [\"/bin/bash\"]"]).is_err());
    }

    #[test]
    fn continuations_and_comments() {
        assert_eq!(
            json_of(&["# a comment", "", "ENV A=1 \\", "  B=2"]),
            json!({"Env": ["A=1", "B=2"]})
        );
    }

    #[test]
    fn words_and_expansion() {
        let env = vec!["A=x".to_owned(), "EMPTY=".to_owned()];
        assert_eq!(
            split_words(r#"a "b c" 'd e' f\ g"#),
            [r"a", r#""b c""#, "'d e'", r"f\ g"]
        );
        for (word, expanded) in [
            ("$A", "x"),
            ("${A}y", "xy"),
            ("\\$A", "$A"),
            ("'$A'", "$A"),
            ("\"$A \\\" \\n\"", "x \" \\n"),
            ("${EMPTY:-d}", "d"),
            ("${EMPTY-d}", ""),
            ("${NOPE-d}", "d"),
            ("${A:+set}", "set"),
            ("${NOPE+set}", ""),
            ("${NOPE:-${A}}", "x"),
            ("$", "$"),
            ("a$-b", "a$-b"),
        ] {
            assert_eq!(process_word(word, &env).as_deref(), Ok(expanded), "{word}");
        }
        assert!(process_word("${", &env).is_err());
        assert!(process_word("${}", &env).is_err());
        assert!(process_word("${A/x/y}", &env).is_err());
    }

    #[test]
    fn workdirs() {
        assert_eq!(normalize_workdir("", "app").as_deref(), Ok("/app"));
        assert_eq!(normalize_workdir("/a/b", "../c/.").as_deref(), Ok("/a/c"));
        assert_eq!(normalize_workdir("/a", "/x//y/").as_deref(), Ok("/x/y"));
        assert_eq!(normalize_workdir("/", "../..").as_deref(), Ok("/"));
    }

    #[test]
    fn go_durations() {
        assert_eq!(go_duration("0"), Ok(0));
        assert_eq!(go_duration("1h2m3s"), Ok(3_723_000_000_000));
        assert_eq!(go_duration("1.5s"), Ok(1_500_000_000));
        assert_eq!(go_duration("250ms"), Ok(250_000_000));
        assert_eq!(go_duration("10us"), Ok(10_000));
        assert_eq!(go_duration("-2s"), Ok(-2_000_000_000));
        assert!(go_duration("").is_err());
        assert!(go_duration("5").is_err());
        assert!(go_duration("5d").is_err());
        assert!(go_duration("999999999999h").is_err());
    }

    #[test]
    fn too_many_changes_are_refused() {
        let many = vec!["ENV A=1".to_owned(); MAX_CHANGES + 1];
        assert!(apply(&many).is_err());
    }

    #[test]
    fn changes_apply_on_top_of_a_config() {
        let base = ContainerConfig {
            env: vec!["PATH=/usr/bin:/bin".to_owned(), "HOME=/root".to_owned()],
            cmd: vec!["sh".to_owned()],
            working_dir: "/srv".to_owned(),
            ..ContainerConfig::default()
        };
        let lines = |lines: &[&str]| lines.iter().map(|&l| l.to_owned()).collect::<Vec<_>>();
        // `ENV PATH` replaces the variable where it is (TestCommitChange's order), `$PATH`
        // expands from the config (TestCommitInheritsEnv), `WORKDIR` is relative to its own.
        let config = apply_to(
            base.clone(),
            &lines(&["ENV PATH=/opt/bin:$PATH", "ENV DEBUG true", "WORKDIR app"]),
        )
        .expect("valid");
        assert_eq!(
            config.env,
            ["PATH=/opt/bin:/usr/bin:/bin", "HOME=/root", "DEBUG=true"]
        );
        assert_eq!(config.working_dir, "/srv/app");
        assert_eq!(config.cmd, ["sh"]);
        // An ENTRYPOINT without a CMD among the changes drops the config's CMD, as in Moby.
        let config = apply_to(base.clone(), &lines(&["ENTRYPOINT [\"top\"]"])).expect("valid");
        assert_eq!(config.cmd.len(), 0, "{:?}", config.cmd);
        assert_eq!(apply_to(base.clone(), &[]), Ok(base));
    }
}
