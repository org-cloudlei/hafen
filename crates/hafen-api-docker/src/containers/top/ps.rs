//! `ps` options for `docker top`, applied to process information instead of a `ps` binary.
//!
//! Moby runs the host's `ps` with the client's `ps_args` (split at spaces) plus `-q <PIDs>` and
//! parses its output. Hafen executes nothing: [`Ps::parse`] understands the procps options that
//! make sense for one container's processes, [`Ps::render`] produces the columns procps would
//! print from the guest's `/proc` data, and the rows are then split into titles and fields
//! exactly as Moby's `parsePSOutput` splits `ps`'s text (ASCII whitespace, overhanging fields
//! joined into the last column). Unsupported options fail as `ps` fails, with a `ps: error:`
//! message.
//!
//! Selection options (`-e`, `a`, `x`, …) select nothing beyond the container: the processes are
//! always the container's, as `-q` makes them in Moby. Lists (`-p`, `-C`, `-u`, …) narrow them
//! further. User and group names: `root` for 0, numbers otherwise (the guest has no user
//! database; Docker resolves IDs in the daemon's, where container users rarely exist). Dates
//! are in UTC, the guest's time zone.

use std::cmp::Ordering;
use std::collections::{BTreeSet, HashSet};
use std::time::{SystemTime, UNIX_EPOCH};

use hafen_guest_api::v1::GuestProcess;

use super::{ProcessTable, TopResponse};
use crate::time::civil_from_days;

/// What Moby runs without `ps_args`.
pub(crate) const DEFAULT_ARGS: &str = "-ef";

/// Bytes per page for `SZ` (arm64 guests use 4 KiB pages).
const PAGE_SIZE: u64 = 4096;

/// One column's content.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Field {
    Pid,
    Ppid,
    Pgid,
    Sid,
    Tpgid,
    Threads,
    Uid,
    Ruid,
    User,
    Ruser,
    /// `-f`'s `UID` column: the user's name.
    UidName,
    Gid,
    Rgid,
    Group,
    Rgroup,
    Comm,
    /// The first 8 bytes of the name.
    Fname,
    Args,
    Tty,
    /// BSD state with flags (`Ss+`).
    Stat,
    /// One-letter state.
    State,
    /// CPU time `[DD-]HH:MM:SS`.
    Time,
    /// CPU time `MMM:SS`.
    BsdTime,
    CpuSeconds,
    /// Elapsed time `[[DD-]HH:]MM:SS`.
    Elapsed,
    ElapsedSeconds,
    /// Start time `HH:MM`, `MonDD` or `YYYY`.
    Stime,
    /// Start time `Www Mmm DD HH:MM:SS YYYY`.
    Lstart,
    Cpu,
    Pcpu,
    Pmem,
    Vsz,
    Rss,
    Sz,
    Nice,
    /// `39 - priority`.
    Pri,
    /// `60 + priority` (`-l`'s `PRI`, 80 for an ordinary process).
    Opri,
    Priority,
    Processor,
    Flags,
    /// Not read from the guest: `-`.
    Wchan,
    /// Not read from the guest: `-`.
    Addr,
}

/// procps's format specifiers: name, content, default header.
const SPECS: &[(&str, Field, &str)] = &[
    ("pid", Field::Pid, "PID"),
    ("tgid", Field::Pid, "TGID"),
    ("lwp", Field::Pid, "LWP"),
    ("tid", Field::Pid, "TID"),
    ("spid", Field::Pid, "SPID"),
    ("ppid", Field::Ppid, "PPID"),
    ("pgid", Field::Pgid, "PGID"),
    ("pgrp", Field::Pgid, "PGRP"),
    ("sid", Field::Sid, "SID"),
    ("sess", Field::Sid, "SESS"),
    ("session", Field::Sid, "SESS"),
    ("tpgid", Field::Tpgid, "TPGID"),
    ("nlwp", Field::Threads, "NLWP"),
    ("thcount", Field::Threads, "THCNT"),
    ("uid", Field::Uid, "UID"),
    ("euid", Field::Uid, "EUID"),
    ("ruid", Field::Ruid, "RUID"),
    ("user", Field::User, "USER"),
    ("euser", Field::User, "EUSER"),
    ("uname", Field::User, "USER"),
    ("ruser", Field::Ruser, "RUSER"),
    ("gid", Field::Gid, "GID"),
    ("egid", Field::Gid, "EGID"),
    ("rgid", Field::Rgid, "RGID"),
    ("group", Field::Group, "GROUP"),
    ("egroup", Field::Group, "EGROUP"),
    ("rgroup", Field::Rgroup, "RGROUP"),
    ("comm", Field::Comm, "COMMAND"),
    ("ucmd", Field::Comm, "CMD"),
    ("ucomm", Field::Comm, "COMMAND"),
    ("fname", Field::Fname, "COMMAND"),
    ("args", Field::Args, "COMMAND"),
    ("cmd", Field::Args, "CMD"),
    ("command", Field::Args, "COMMAND"),
    ("tty", Field::Tty, "TT"),
    ("tt", Field::Tty, "TT"),
    ("tname", Field::Tty, "TTY"),
    ("stat", Field::Stat, "STAT"),
    ("s", Field::State, "S"),
    ("state", Field::State, "S"),
    ("time", Field::Time, "TIME"),
    ("cputime", Field::Time, "TIME"),
    ("bsdtime", Field::BsdTime, "TIME"),
    ("cputimes", Field::CpuSeconds, "TIME"),
    ("etime", Field::Elapsed, "ELAPSED"),
    ("etimes", Field::ElapsedSeconds, "ELAPSED"),
    ("stime", Field::Stime, "STIME"),
    ("start_time", Field::Stime, "START"),
    ("lstart", Field::Lstart, "STARTED"),
    ("c", Field::Cpu, "C"),
    ("pcpu", Field::Pcpu, "%CPU"),
    ("%cpu", Field::Pcpu, "%CPU"),
    ("pmem", Field::Pmem, "%MEM"),
    ("%mem", Field::Pmem, "%MEM"),
    ("vsz", Field::Vsz, "VSZ"),
    ("vsize", Field::Vsz, "VSZ"),
    ("rss", Field::Rss, "RSS"),
    ("rssize", Field::Rss, "RSS"),
    ("rsz", Field::Rss, "RSZ"),
    ("sz", Field::Sz, "SZ"),
    ("ni", Field::Nice, "NI"),
    ("nice", Field::Nice, "NI"),
    ("pri", Field::Pri, "PRI"),
    ("opri", Field::Opri, "PRI"),
    ("priority", Field::Priority, "PRI"),
    ("psr", Field::Processor, "PSR"),
    ("f", Field::Flags, "F"),
    ("flag", Field::Flags, "F"),
    ("flags", Field::Flags, "F"),
    ("wchan", Field::Wchan, "WCHAN"),
    ("addr", Field::Addr, "ADDR"),
    // Only in the predefined formats: `-f`'s `UID` column shows names.
    ("uid_hack", Field::UidName, "UID"),
];

// The predefined formats, as procps defines them.
const FORMAT_DEFAULT: &str = "pid,tname,time,ucmd";
const FORMAT_BSD_DEFAULT: &str = "pid,tname,stat,bsdtime,args";
const FORMAT_FULL: &str = "uid_hack,pid,ppid,c,stime,tname,time,cmd";
const FORMAT_EXTRA_FULL: &str = "uid_hack,pid,ppid,c,sz,rss,psr,stime,tname,time,cmd";
const FORMAT_LONG: &str = "f,s,uid,pid,ppid,c,opri,ni,addr,sz,wchan,tname,time,ucmd";
const FORMAT_LONG_FULL: &str = "f,s,uid_hack,pid,ppid,c,opri,ni,addr,sz,wchan,stime,tname,time,cmd";
const FORMAT_JOBS: &str = "pid,pgid,sid,tname,time,ucmd";
const FORMAT_JOBS_FULL: &str = "uid_hack,pid,ppid,pgid,sid,c,stime,tname,time,cmd";
const FORMAT_BSD_USER: &str = "user,pid,pcpu,pmem,vsz,rss,tname,stat,start_time,bsdtime,args";
const FORMAT_BSD_JOBS: &str = "ppid,pid,pgid,sid,tname,tpgid,stat,uid,bsdtime,args";
const FORMAT_BSD_LONG: &str = "f,uid,pid,ppid,pri,ni,vsz,rss,wchan,stat,tname,bsdtime,args";

#[derive(Debug, Clone, PartialEq, Eq)]
struct Column {
    field: Field,
    header: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SortKey {
    field: Field,
    descending: bool,
}

/// Process lists (`-p`, `-C`, `-u`, …): a process is shown if it is in any of them.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Selection {
    pids: Vec<u32>,
    ppids: Vec<u32>,
    sids: Vec<u32>,
    commands: Vec<String>,
    users: Vec<u32>,
    real_users: Vec<u32>,
    groups: Vec<u32>,
    real_groups: Vec<u32>,
}

impl Selection {
    fn is_empty(&self) -> bool {
        *self == Self::default()
    }

    fn matches(&self, p: &GuestProcess) -> bool {
        self.is_empty()
            || self.pids.contains(&p.pid)
            || self.ppids.contains(&p.ppid)
            || self.sids.contains(&p.sid)
            || self.commands.contains(&p.comm)
            || self.users.contains(&p.euid)
            || self.real_users.contains(&p.uid)
            || self.groups.contains(&p.egid)
            || self.real_groups.contains(&p.gid)
    }
}

/// Options without an argument that change the format or the output.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Flag {
    /// `-f`
    Full,
    /// `-F`
    ExtraFull,
    /// `-l`
    Long,
    /// `-j`
    Jobs,
    /// Any BSD option (no dash): the BSD default format.
    Bsd,
    /// `u`
    BsdUser,
    /// `j`
    BsdJobs,
    /// `l`
    BsdLong,
    /// `-O`: the user-defined format with default columns around it.
    Preloaded,
    /// `r`: only running processes.
    RunningOnly,
    /// `n`: user and group IDs as numbers.
    Numeric,
    /// `c`: the name instead of the command line.
    NamesOnly,
    /// `h`, `--no-headers`.
    NoHeaders,
}

/// Parsed `ps` options.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Ps {
    columns: Vec<Column>,
    sort: Vec<SortKey>,
    selection: Selection,
    flags: BTreeSet<Flag>,
}

fn unsupported(option: &str) -> String {
    format!("ps: error: unsupported option {option:?}")
}

/// The argument of an option: the rest of the token, or the next one.
fn argument<'a>(
    rest: &'a str,
    tokens: &mut impl Iterator<Item = &'a str>,
    option: &str,
) -> Result<&'a str, String> {
    if rest.is_empty() {
        tokens
            .next()
            .ok_or_else(|| format!("ps: error: option {option:?} needs an argument"))
    } else {
        Ok(rest)
    }
}

fn list(value: &str) -> impl Iterator<Item = &str> {
    value.split([',', ' ']).filter(|item| !item.is_empty())
}

fn numbers(value: &str, what: &str) -> Result<Vec<u32>, String> {
    list(value)
        .map(|item| {
            item.parse()
                .map_err(|_| format!("ps: error: {what} list syntax error"))
        })
        .collect()
}

/// User or group IDs: numbers, or `root`.
fn ids(value: &str, what: &str) -> Result<Vec<u32>, String> {
    list(value)
        .map(|item| {
            if item == "root" {
                Ok(0)
            } else {
                item.parse()
                    .map_err(|_| format!("ps: error: {what} name does not exist"))
            }
        })
        .collect()
}

/// A user-defined format (`-o pid,comm=NAME`): items separated by commas or spaces; after an
/// `=` the rest of the argument is the item's header.
fn user_format(value: &str) -> Result<Vec<Column>, String> {
    let (items, header) = match value.split_once('=') {
        Some((items, header)) => (items, Some(header)),
        None => (value, None),
    };
    let names: Vec<&str> = list(items).collect();
    if names.is_empty() {
        return Err("ps: error: improper format list".to_owned());
    }
    let last = names.len() - 1;
    names
        .iter()
        .enumerate()
        .map(|(i, name)| {
            let mut column = spec(name)?;
            if i == last
                && let Some(header) = header
            {
                header.clone_into(&mut column.header);
            }
            Ok(column)
        })
        .collect()
}

fn spec(name: &str) -> Result<Column, String> {
    SPECS
        .iter()
        .find(|(spec, ..)| *spec == name && *spec != "uid_hack")
        .map(|&(_, field, header)| Column {
            field,
            header: header.to_owned(),
        })
        .ok_or_else(|| format!("ps: error: unknown user-defined format specifier {name:?}"))
}

fn predefined(format: &str) -> Vec<Column> {
    format
        .split(',')
        .filter_map(|name| SPECS.iter().find(|(spec, ..)| *spec == name))
        .map(|&(_, field, header)| Column {
            field,
            header: header.to_owned(),
        })
        .collect()
}

fn sort_keys(value: &str) -> Result<Vec<SortKey>, String> {
    list(value)
        .map(|item| {
            let (descending, name) = match item.as_bytes().first() {
                Some(b'-') => (true, &item[1..]),
                Some(b'+') => (false, &item[1..]),
                _ => (false, item),
            };
            let field = spec(name)
                .map_err(|_| format!("ps: error: unknown sort specifier {name:?}"))?
                .field;
            Ok(SortKey { field, descending })
        })
        .collect()
}

/// Moby's `validatePSArgs`: refuses a column renamed to `PID…` (`-o uid=PID`), which would
/// confuse its PID detection; only `pid=PID…` is allowed. This is the regular expression
/// `\s+([^\s]*)=\s*(PID[^\s]*)`, matched without one.
pub(crate) fn validate(ps_args: &str) -> Result<(), String> {
    let mut at = 0;
    while let Some(space) = ps_args[at..].find(is_ascii_space) {
        let start = at + space;
        let token_at = start
            + (ps_args[start..].len() - ps_args[start..].trim_start_matches(is_ascii_space).len());
        let token_end = ps_args[token_at..]
            .find(is_ascii_space)
            .map_or(ps_args.len(), |end| token_at + end);
        let token = &ps_args[token_at..token_end];
        // The greedy `[^\s]*=`: the last `=` in the token that `\s*PID` follows.
        let found = token.match_indices('=').rev().find_map(|(eq, _)| {
            let after = &ps_args[token_at + eq + 1..];
            let value_at = after.len() - after.trim_start_matches(is_ascii_space).len();
            let value = &after[value_at..];
            let value = &value[..value.find(is_ascii_space).unwrap_or(value.len())];
            value.starts_with("PID").then(|| {
                (
                    &token[..eq],
                    value,
                    token_at + eq + 1 + value_at + value.len(),
                )
            })
        });
        match found {
            Some((key, value, _)) if key != "pid" => {
                return Err(format!("specifying \"{key}={value}\" is not allowed"));
            }
            Some((.., end)) => at = end,
            None => at = token_end,
        }
        if at >= ps_args.len() {
            break;
        }
    }
    Ok(())
}

/// Go's `\s` (and `fieldsASCII` in Moby): ASCII whitespace without the vertical tab.
fn is_ascii_space(c: char) -> bool {
    matches!(c, '\t' | '\n' | '\x0c' | '\r' | ' ')
}

/// The options parsed so far.
struct Parser {
    ps: Ps,
    /// User-defined columns (`-o`, `o`, `--format`, `-O`).
    custom: Vec<Column>,
}

impl Parser {
    fn has(&self, flag: Flag) -> bool {
        self.ps.flags.contains(&flag)
    }

    /// Adds a process list (`-p 1,2`) to the selection.
    fn select(&mut self, list_name: &str, value: &str) -> Result<(), String> {
        let selection = &mut self.ps.selection;
        match list_name {
            "pid" => selection.pids.extend(numbers(value, "process ID")?),
            "ppid" => selection.ppids.extend(numbers(value, "process ID")?),
            "sid" => selection.sids.extend(numbers(value, "session ID")?),
            "command" => selection.commands.extend(list(value).map(str::to_owned)),
            "user" => selection.users.extend(ids(value, "user")?),
            "User" => selection.real_users.extend(ids(value, "user")?),
            "group" => selection.groups.extend(ids(value, "group")?),
            "Group" => selection.real_groups.extend(ids(value, "group")?),
            _ => unreachable!("no process list {list_name}"),
        }
        Ok(())
    }

    /// A `--name[=value]` option.
    fn long<'a>(
        &mut self,
        token: &'a str,
        tokens: &mut impl Iterator<Item = &'a str>,
    ) -> Result<(), String> {
        let long = &token[2..];
        let (name, inline) = match long.split_once('=') {
            Some((name, value)) => (name, Some(value)),
            None => (long, None),
        };
        let mut value = || match inline {
            Some(value) => Ok(value),
            None => argument("", tokens, token),
        };
        match name {
            "sort" => self.ps.sort.extend(sort_keys(value()?)?),
            "format" => self.custom.extend(user_format(value()?)?),
            "pid" | "quick-pid" => self.select("pid", value()?)?,
            "ppid" | "sid" | "User" | "group" | "Group" => self.select(name, value()?)?,
            "user" | "uid" => self.select("user", value()?)?,
            "cols" | "columns" | "width" | "lines" | "rows" => {
                value()?;
            }
            "no-headers" | "no-heading" => {
                self.ps.flags.insert(Flag::NoHeaders);
            }
            "headers" => {}
            _ => return Err(unsupported(token)),
        }
        Ok(())
    }

    /// A `-xyz` token: UNIX options, the last one may take the rest of the token or the next
    /// token as its argument.
    fn unix<'a>(
        &mut self,
        token: &'a str,
        tokens: &mut impl Iterator<Item = &'a str>,
    ) -> Result<(), String> {
        let options = &token[1..];
        if options.is_empty() {
            return Err(unsupported(token));
        }
        for (i, option) in options.char_indices() {
            let rest = &options[i + option.len_utf8()..];
            let flag = format!("-{option}");
            let list_name = match option {
                'p' | 'q' => "pid",
                's' => "sid",
                'C' => "command",
                'u' => "user",
                'U' => "User",
                'g' => "group",
                'G' => "Group",
                _ => "",
            };
            if !list_name.is_empty() {
                return self.select(list_name, argument(rest, tokens, &flag)?);
            }
            match option {
                'e' | 'A' | 'a' | 'd' | 'w' | 'x' => {}
                'f' | 'F' | 'l' | 'j' => {
                    let preset = match option {
                        'f' => Flag::Full,
                        'F' => Flag::ExtraFull,
                        'l' => Flag::Long,
                        _ => Flag::Jobs,
                    };
                    self.ps.flags.insert(preset);
                }
                'o' | 'O' => {
                    if option == 'O' {
                        self.ps.flags.insert(Flag::Preloaded);
                    }
                    self.custom
                        .extend(user_format(argument(rest, tokens, &flag)?)?);
                    return Ok(());
                }
                _ => return Err(unsupported(&flag)),
            }
        }
        Ok(())
    }

    /// A token without a dash: BSD options.
    fn bsd<'a>(
        &mut self,
        token: &'a str,
        tokens: &mut impl Iterator<Item = &'a str>,
    ) -> Result<(), String> {
        self.ps.flags.insert(Flag::Bsd);
        for (i, option) in token.char_indices() {
            let rest = &token[i + option.len_utf8()..];
            let flag = option.to_string();
            let set = match option {
                'a' | 'x' | 'g' | 'w' | 'S' => continue,
                'r' => Flag::RunningOnly,
                'u' => Flag::BsdUser,
                'j' => Flag::BsdJobs,
                'l' => Flag::BsdLong,
                'c' => Flag::NamesOnly,
                'n' => Flag::Numeric,
                'h' => Flag::NoHeaders,
                'o' => {
                    self.custom
                        .extend(user_format(argument(rest, tokens, &flag)?)?);
                    return Ok(());
                }
                'p' | 'q' => return self.select("pid", argument(rest, tokens, &flag)?),
                'U' => return self.select("user", argument(rest, tokens, &flag)?),
                'k' => {
                    self.ps
                        .sort
                        .extend(sort_keys(argument(rest, tokens, &flag)?)?);
                    return Ok(());
                }
                _ => return Err(unsupported(&flag)),
            };
            self.ps.flags.insert(set);
        }
        Ok(())
    }

    /// The predefined format the options ask for.
    fn format(&self) -> &'static str {
        let full = self.has(Flag::Full);
        if self.has(Flag::BsdUser) {
            FORMAT_BSD_USER
        } else if self.has(Flag::BsdJobs) {
            FORMAT_BSD_JOBS
        } else if self.has(Flag::BsdLong) {
            FORMAT_BSD_LONG
        } else if self.has(Flag::Long) {
            if full { FORMAT_LONG_FULL } else { FORMAT_LONG }
        } else if self.has(Flag::Jobs) {
            if full || self.has(Flag::ExtraFull) {
                FORMAT_JOBS_FULL
            } else {
                FORMAT_JOBS
            }
        } else if self.has(Flag::ExtraFull) {
            FORMAT_EXTRA_FULL
        } else if full {
            FORMAT_FULL
        } else if self.has(Flag::Bsd) {
            FORMAT_BSD_DEFAULT
        } else {
            FORMAT_DEFAULT
        }
    }
}

impl Ps {
    /// Parses `ps_args` as Moby passes them to `ps`: split at single spaces.
    pub(crate) fn parse(ps_args: &str) -> Result<Self, String> {
        let mut parser = Parser {
            ps: Self {
                columns: Vec::new(),
                sort: Vec::new(),
                selection: Selection::default(),
                flags: BTreeSet::new(),
            },
            custom: Vec::new(),
        };
        let mut tokens = ps_args.split(' ').filter(|token| !token.is_empty());
        while let Some(token) = tokens.next() {
            if token.starts_with("--") {
                parser.long(token, &mut tokens)?;
            } else if token.starts_with('-') {
                parser.unix(token, &mut tokens)?;
            } else {
                parser.bsd(token, &mut tokens)?;
            }
        }
        let columns = if parser.custom.is_empty() {
            predefined(parser.format())
        } else if parser.has(Flag::Preloaded) {
            let mut columns = predefined("pid");
            columns.append(&mut parser.custom);
            columns.extend(predefined("state,tname,time,command"));
            columns
        } else {
            std::mem::take(&mut parser.custom)
        };
        parser.ps.columns = columns;
        Ok(parser.ps)
    }

    /// The table Moby's `parsePSOutput` makes of `ps`'s output for these options: titles and one
    /// row per selected process, sorted as asked (by PID otherwise). `now` is the host's clock.
    pub(crate) fn render(
        &self,
        table: &ProcessTable,
        now: SystemTime,
    ) -> Result<TopResponse, String> {
        const NO_PID: &str = "Couldn't find PID field in ps output";
        let context = Context {
            now: now
                .duration_since(UNIX_EPOCH)
                .map_or(0, |since| since.as_secs()),
            uptime_ms: u64::try_from(table.uptime.as_millis()).unwrap_or(u64::MAX),
            memory_total: table.memory_total,
            numeric: self.flags.contains(&Flag::Numeric),
            names_only: self.flags.contains(&Flag::NamesOnly),
        };
        let mut processes: Vec<&GuestProcess> = table
            .processes
            .iter()
            .filter(|p| self.selection.matches(p))
            .filter(|p| !self.flags.contains(&Flag::RunningOnly) || p.state == "R")
            .collect();
        processes.sort_by_key(|p| p.pid);
        processes.sort_by(|a, b| {
            self.sort
                .iter()
                .map(|key| {
                    let order = context
                        .sort_value(key.field, a)
                        .cmp(&context.sort_value(key.field, b));
                    if key.descending {
                        order.reverse()
                    } else {
                        order
                    }
                })
                .find(|order| *order != Ordering::Equal)
                .unwrap_or(Ordering::Equal)
        });

        let header: Vec<&str> = self.columns.iter().map(|c| c.header.as_str()).collect();
        let titles: Vec<String> = if self.flags.contains(&Flag::NoHeaders) {
            Vec::new()
        } else {
            split_ascii(&header.join(" "))
        };
        let pid_index = titles
            .iter()
            .position(|t| t == "PID")
            .ok_or_else(|| NO_PID.to_owned())?;
        let pids: HashSet<u32> = table.processes.iter().map(|p| p.pid).collect();
        let mut rows = Vec::with_capacity(processes.len());
        for process in processes {
            let line: Vec<String> = self
                .columns
                .iter()
                .map(|column| context.value(column.field, process))
                .collect();
            let fields = split_ascii(&line.join(" "));
            let pid = fields
                .get(pid_index)
                .ok_or_else(|| "ps output has fewer fields than titles".to_owned())?;
            // Moby takes `-` for a thread row; threads are never listed here.
            if pid == "-" {
                continue;
            }
            let pid: u32 = pid
                .parse()
                .map_err(|_| format!("Unexpected pid '{pid}': invalid syntax"))?;
            if !pids.contains(&pid) {
                continue;
            }
            rows.push(merge_overhanging(fields, titles.len())?);
        }
        Ok(TopResponse {
            titles,
            processes: rows,
        })
    }
}

/// Go's `fieldsASCII` in Moby: split at ASCII whitespace only.
fn split_ascii(line: &str) -> Vec<String> {
    line.split(is_ascii_space)
        .filter(|field| !field.is_empty())
        .map(str::to_owned)
        .collect()
}

/// Moby's `appendProcess2ProcList`: as many fields as titles, the overhanging ones joined with
/// spaces into the last column.
fn merge_overhanging(mut fields: Vec<String>, titles: usize) -> Result<Vec<String>, String> {
    if fields.len() + 1 < titles {
        return Err("ps output has fewer fields than titles".to_owned());
    }
    let last = fields.split_off(titles - 1).join(" ");
    fields.push(last);
    Ok(fields)
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum SortValue {
    Number(i128),
    Text(String),
}

struct Context {
    /// Seconds since the epoch.
    now: u64,
    uptime_ms: u64,
    memory_total: u64,
    numeric: bool,
    names_only: bool,
}

impl Context {
    fn elapsed_secs(&self, p: &GuestProcess) -> u64 {
        self.uptime_ms.saturating_sub(p.start_time_ms) / 1000
    }

    fn cpu_ms(p: &GuestProcess) -> u64 {
        p.user_time_ms.saturating_add(p.system_time_ms)
    }

    /// CPU usage over the process's lifetime in tenths of a percent, as procps computes it.
    fn cpu_permille(&self, p: &GuestProcess) -> u64 {
        match self.elapsed_secs(p) {
            0 => 0,
            secs => (Self::cpu_ms(p) / secs).min(999),
        }
    }

    fn mem_permille(&self, p: &GuestProcess) -> u64 {
        match self.memory_total / 1024 {
            0 => 0,
            total => ((p.resident_bytes / 1024).saturating_mul(1000) / total).min(999),
        }
    }

    fn start(&self, p: &GuestProcess) -> u64 {
        self.now.saturating_sub(self.elapsed_secs(p))
    }

    fn name(&self, id: u32) -> String {
        if id == 0 && !self.numeric {
            "root".to_owned()
        } else {
            id.to_string()
        }
    }

    fn value(&self, field: Field, p: &GuestProcess) -> String {
        let text = match field {
            Field::Pid => p.pid.to_string(),
            Field::Ppid => p.ppid.to_string(),
            Field::Pgid => p.pgid.to_string(),
            Field::Sid => p.sid.to_string(),
            Field::Tpgid => p.tpgid.to_string(),
            Field::Threads => p.threads.to_string(),
            Field::Uid => p.euid.to_string(),
            Field::Ruid => p.uid.to_string(),
            Field::User | Field::UidName => self.name(p.euid),
            Field::Ruser => self.name(p.uid),
            Field::Gid => p.egid.to_string(),
            Field::Rgid => p.gid.to_string(),
            Field::Group => self.name(p.egid),
            Field::Rgroup => self.name(p.gid),
            Field::Comm => comm(p),
            Field::Fname => printable(&p.comm.chars().take(8).collect::<String>()),
            Field::Args if self.names_only => comm(p),
            Field::Args => args(p),
            Field::Tty => tty_name(p.tty),
            Field::Stat => stat(p),
            Field::State => p.state.clone(),
            Field::Time => duration(Self::cpu_ms(p) / 1000, true),
            Field::BsdTime => {
                let secs = Self::cpu_ms(p) / 1000;
                format!("{}:{:02}", secs / 60, secs % 60)
            }
            Field::CpuSeconds => (Self::cpu_ms(p) / 1000).to_string(),
            Field::Elapsed => duration(self.elapsed_secs(p), false),
            Field::ElapsedSeconds => self.elapsed_secs(p).to_string(),
            Field::Stime => short_date(self.start(p), self.now),
            Field::Lstart => long_date(self.start(p)),
            Field::Cpu => (self.cpu_permille(p) / 10).min(99).to_string(),
            Field::Pcpu => tenths(self.cpu_permille(p)),
            Field::Pmem => tenths(self.mem_permille(p)),
            Field::Vsz => (p.virtual_bytes / 1024).to_string(),
            Field::Rss => (p.resident_bytes / 1024).to_string(),
            Field::Sz => p.virtual_bytes.div_ceil(PAGE_SIZE).to_string(),
            Field::Nice => p.nice.to_string(),
            Field::Pri => (39 - i64::from(p.priority)).to_string(),
            Field::Opri => (60 + i64::from(p.priority)).to_string(),
            Field::Priority => p.priority.to_string(),
            Field::Processor => p.processor.to_string(),
            Field::Flags => format!("{:x}", (p.flags >> 6) & 0x7),
            Field::Wchan | Field::Addr => "-".to_owned(),
        };
        // `ps` prints `-` for an empty value; it keeps the columns aligned.
        if text.is_empty() {
            "-".to_owned()
        } else {
            text
        }
    }

    fn sort_value(&self, field: Field, p: &GuestProcess) -> SortValue {
        let number = |n: u64| SortValue::Number(i128::from(n));
        match field {
            Field::Pid => number(p.pid.into()),
            Field::Ppid => number(p.ppid.into()),
            Field::Pgid => number(p.pgid.into()),
            Field::Sid => number(p.sid.into()),
            Field::Tpgid => SortValue::Number(p.tpgid.into()),
            Field::Threads => number(p.threads.into()),
            Field::Uid | Field::User | Field::UidName => number(p.euid.into()),
            Field::Ruid | Field::Ruser => number(p.uid.into()),
            Field::Gid | Field::Group => number(p.egid.into()),
            Field::Rgid | Field::Rgroup => number(p.gid.into()),
            Field::Comm | Field::Fname => SortValue::Text(p.comm.clone()),
            Field::Args => SortValue::Text(args(p)),
            Field::Tty => number(p.tty.into()),
            Field::Stat | Field::State => SortValue::Text(p.state.clone()),
            Field::Time | Field::BsdTime | Field::CpuSeconds => number(Self::cpu_ms(p)),
            Field::Elapsed | Field::ElapsedSeconds => number(self.elapsed_secs(p)),
            Field::Stime | Field::Lstart => number(p.start_time_ms),
            Field::Cpu | Field::Pcpu => number(self.cpu_permille(p)),
            Field::Pmem | Field::Rss => number(p.resident_bytes),
            Field::Vsz | Field::Sz => number(p.virtual_bytes),
            Field::Nice => SortValue::Number(p.nice.into()),
            Field::Pri | Field::Opri | Field::Priority => SortValue::Number(p.priority.into()),
            Field::Processor => SortValue::Number(p.processor.into()),
            Field::Flags => number(p.flags.into()),
            Field::Wchan | Field::Addr => number(0),
        }
    }
}

/// Control characters become `?`, as `ps` prints them.
fn printable(text: &str) -> String {
    text.chars()
        .map(|c| if c.is_control() { '?' } else { c })
        .collect()
}

fn comm(p: &GuestProcess) -> String {
    let name = printable(&p.comm);
    if p.state == "Z" {
        format!("{name} <defunct>")
    } else {
        name
    }
}

/// The command line; `[name]` without one (a zombie, a kernel thread).
fn args(p: &GuestProcess) -> String {
    if p.args.is_empty() {
        let name = format!("[{}]", printable(&p.comm));
        return if p.state == "Z" {
            format!("{name} <defunct>")
        } else {
            name
        };
    }
    printable(&p.args.join(" "))
}

/// The terminal's name from its device number; `?` without one.
fn tty_name(dev: u32) -> String {
    let major = (dev >> 8) & 0xfff;
    let minor = (dev & 0xff) | ((dev >> 12) & 0xf_ff00);
    match (major, minor) {
        (136..=143, _) => format!("pts/{}", (major - 136) * 256 + minor),
        (4, 0..64) => format!("tty{minor}"),
        (4, _) => format!("ttyS{}", minor - 64),
        (5, 1) => "console".to_owned(),
        // 0: no terminal.
        _ => "?".to_owned(),
    }
}

/// BSD state: the letter, then `<` (high priority), `N` (low priority), `s` (session leader),
/// `l` (multi-threaded), `+` (foreground process group).
fn stat(p: &GuestProcess) -> String {
    let mut stat = p.state.clone();
    if p.nice < 0 {
        stat.push('<');
    } else if p.nice > 0 {
        stat.push('N');
    }
    if p.sid == p.pid {
        stat.push('s');
    }
    if p.threads > 1 {
        stat.push('l');
    }
    if p.tpgid >= 0 && p.tpgid.cast_unsigned() == p.pgid {
        stat.push('+');
    }
    stat
}

/// `[DD-]HH:MM:SS` (`hours`) or `[[DD-]HH:]MM:SS`.
fn duration(secs: u64, hours: bool) -> String {
    let (days, hh, mm, ss) = (secs / 86_400, secs / 3600 % 24, secs / 60 % 60, secs % 60);
    if days > 0 {
        format!("{days}-{hh:02}:{mm:02}:{ss:02}")
    } else if hours || hh > 0 {
        format!("{hh:02}:{mm:02}:{ss:02}")
    } else {
        format!("{mm:02}:{ss:02}")
    }
}

fn tenths(permille: u64) -> String {
    format!("{}.{}", permille / 10, permille % 10)
}

const MONTHS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];
const WEEKDAYS: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];

struct Civil {
    year: u64,
    month: &'static str,
    day: u64,
    weekday: &'static str,
    hour: u64,
    minute: u64,
    second: u64,
}

fn civil(secs: u64) -> Civil {
    let days = secs / 86_400;
    let (year, month, day) = civil_from_days(days);
    let index = |n: u64, len: usize| usize::try_from(n).unwrap_or(0) % len;
    Civil {
        year,
        month: MONTHS[index(month.saturating_sub(1), 12)],
        day,
        // 1970-01-01 was a Thursday.
        weekday: WEEKDAYS[index(days + 4, 7)],
        hour: secs / 3600 % 24,
        minute: secs / 60 % 60,
        second: secs % 60,
    }
}

/// `STIME`: `HH:MM` today, `MonDD` this year, the year otherwise.
fn short_date(start: u64, now: u64) -> String {
    let (at, today) = (civil(start), civil(now));
    if (at.year, at.month, at.day) == (today.year, today.month, today.day) {
        format!("{:02}:{:02}", at.hour, at.minute)
    } else if at.year == today.year {
        format!("{}{:02}", at.month, at.day)
    } else {
        at.year.to_string()
    }
}

/// `lstart`: `Www Mmm DD HH:MM:SS YYYY`.
fn long_date(start: u64) -> String {
    let at = civil(start);
    format!(
        "{} {} {:>2} {:02}:{:02}:{:02} {}",
        at.weekday, at.month, at.day, at.hour, at.minute, at.second, at.year
    )
}
