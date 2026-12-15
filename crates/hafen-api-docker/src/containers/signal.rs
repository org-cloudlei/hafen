//! Linux signal names and numbers (arm64 uses the generic numbering), parsed as Moby's
//! `signal.ParseSignal` does: `KILL`, `SIGKILL`, `kill` or `9`.

pub const SIGKILL: i32 = 9;
pub const SIGTERM: i32 = 15;

const SIGRTMIN: i32 = 34;
const SIGRTMAX: i32 = 64;

const NAMES: &[(&str, i32)] = &[
    ("ABRT", 6),
    ("ALRM", 14),
    ("BUS", 7),
    ("CHLD", 17),
    ("CLD", 17),
    ("CONT", 18),
    ("FPE", 8),
    ("HUP", 1),
    ("ILL", 4),
    ("INT", 2),
    ("IO", 29),
    ("IOT", 6),
    ("KILL", 9),
    ("PIPE", 13),
    ("POLL", 29),
    ("PROF", 27),
    ("PWR", 30),
    ("QUIT", 3),
    ("SEGV", 11),
    ("STKFLT", 16),
    ("STOP", 19),
    ("SYS", 31),
    ("TERM", 15),
    ("TRAP", 5),
    ("TSTP", 20),
    ("TTIN", 21),
    ("TTOU", 22),
    ("URG", 23),
    ("USR1", 10),
    ("USR2", 12),
    ("VTALRM", 26),
    ("WINCH", 28),
    ("XCPU", 24),
    ("XFSZ", 25),
];

/// Moby's error for a signal it does not know.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("Invalid signal: {0}")]
pub struct InvalidSignal(pub String);

/// Parses a signal name or number.
pub fn parse(raw: &str) -> Result<i32, InvalidSignal> {
    let invalid = || InvalidSignal(raw.to_owned());
    if let Ok(number) = raw.parse::<i32>() {
        return if (1..=SIGRTMAX).contains(&number) {
            Ok(number)
        } else {
            Err(invalid())
        };
    }
    let upper = raw.to_ascii_uppercase();
    let name = upper.strip_prefix("SIG").unwrap_or(&upper);
    if let Some(&(_, number)) = NAMES.iter().find(|(known, _)| *known == name) {
        return Ok(number);
    }
    let realtime = |base: i32, offset: Option<&str>, sign: i32| {
        let offset = match offset {
            None => 0,
            Some(n) => n.parse::<i32>().map_err(|_| invalid())?,
        };
        let number = base + sign * offset;
        if (SIGRTMIN..=SIGRTMAX).contains(&number) {
            Ok(number)
        } else {
            Err(invalid())
        }
    };
    match name {
        "RTMIN" => realtime(SIGRTMIN, None, 1),
        "RTMAX" => realtime(SIGRTMAX, None, 1),
        _ => {
            if let Some(offset) = name.strip_prefix("RTMIN+") {
                realtime(SIGRTMIN, Some(offset), 1)
            } else if let Some(offset) = name.strip_prefix("RTMAX-") {
                realtime(SIGRTMAX, Some(offset), -1)
            } else {
                Err(invalid())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_names_and_numbers() {
        for (raw, number) in [
            ("KILL", 9),
            ("SIGKILL", 9),
            ("kill", 9),
            ("sigterm", 15),
            ("9", 9),
            ("HUP", 1),
            ("USR1", 10),
            ("WINCH", 28),
            ("RTMIN", 34),
            ("RTMIN+3", 37),
            ("SIGRTMAX-1", 63),
            ("64", 64),
        ] {
            assert_eq!(parse(raw), Ok(number), "{raw}");
        }
    }

    #[test]
    fn rejects_unknown_signals_like_moby() {
        for raw in ["", "0", "-1", "65", "FOO", "SIG", "RTMIN+40", "RTMIN+x"] {
            assert_eq!(parse(raw), Err(InvalidSignal(raw.to_owned())), "{raw}");
        }
        assert_eq!(
            parse("NOPE").expect_err("invalid").to_string(),
            "Invalid signal: NOPE"
        );
    }
}
