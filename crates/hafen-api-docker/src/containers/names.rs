//! Container IDs and names as Docker makes them.

use std::io::Read as _;

/// Length of the short ID `docker ps` shows (and the default hostname).
pub const SHORT_ID_LEN: usize = 12;

/// `N` random bytes from the system's CSPRNG.
fn random_bytes<const N: usize>() -> std::io::Result<[u8; N]> {
    let mut bytes = [0; N];
    std::fs::File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    Ok(bytes)
}

/// A random (version 4) UUID, as Moby names its engine (`Info.ID`).
pub fn random_uuid() -> std::io::Result<String> {
    let mut bytes = random_bytes::<16>()?;
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    Ok(uuid(&bytes))
}

fn uuid(bytes: &[u8; 16]) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(36);
    for (i, byte) in bytes.iter().enumerate() {
        if matches!(i, 4 | 6 | 8 | 10) {
            out.push('-');
        }
        let _ = write!(out, "{byte:02x}");
    }
    out
}

/// A new container ID: 32 random bytes as 64 hex digits (Moby's `stringid.GenerateRandomID`).
/// Like Moby, IDs whose short form is all digits are skipped: a client could take the short
/// form for a number.
pub fn random_id() -> std::io::Result<String> {
    loop {
        let id = id_from_bytes(random_bytes::<32>()?);
        if !id[..SHORT_ID_LEN].bytes().all(|b| b.is_ascii_digit()) {
            return Ok(id);
        }
    }
}

fn id_from_bytes(bytes: [u8; 32]) -> String {
    use std::fmt::Write as _;
    bytes
        .iter()
        .fold(String::with_capacity(64), |mut hex, byte| {
            let _ = write!(hex, "{byte:02x}");
            hex
        })
}

/// Whether `name` (without the leading `/`) is a valid container name: Moby's
/// `^/?[a-zA-Z0-9][a-zA-Z0-9_.-]+$`.
#[must_use]
pub fn is_valid_name(name: &str) -> bool {
    let mut bytes = name.bytes();
    bytes.next().is_some_and(|b| b.is_ascii_alphanumeric())
        && name.len() >= 2
        && bytes.all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
}

const ADJECTIVES: &[&str] = &[
    "admiring",
    "affectionate",
    "agitated",
    "amazing",
    "angry",
    "awesome",
    "beautiful",
    "blissful",
    "bold",
    "brave",
    "busy",
    "charming",
    "clever",
    "compassionate",
    "competent",
    "confident",
    "cool",
    "dazzling",
    "determined",
    "dreamy",
    "eager",
    "ecstatic",
    "elastic",
    "elated",
    "elegant",
    "eloquent",
    "epic",
    "exciting",
    "fervent",
    "festive",
    "flamboyant",
    "focused",
    "friendly",
    "frosty",
    "funny",
    "gallant",
    "gifted",
    "goofy",
    "gracious",
    "great",
    "happy",
    "hardcore",
    "heuristic",
    "hopeful",
    "hungry",
    "infallible",
    "inspiring",
    "intelligent",
    "interesting",
    "jolly",
    "jovial",
    "keen",
    "kind",
    "laughing",
    "loving",
    "lucid",
    "magical",
    "modest",
    "musing",
    "mystifying",
    "naughty",
    "nervous",
    "nice",
    "nifty",
    "nostalgic",
    "objective",
    "optimistic",
    "peaceful",
    "pedantic",
    "pensive",
    "practical",
    "priceless",
    "quirky",
    "quizzical",
    "relaxed",
    "reverent",
    "romantic",
    "sad",
    "serene",
    "sharp",
    "silly",
    "sleepy",
    "stoic",
    "strange",
    "suspicious",
    "sweet",
    "tender",
    "thirsty",
    "trusting",
    "upbeat",
    "vibrant",
    "vigilant",
    "vigorous",
    "wizardly",
    "wonderful",
    "xenodochial",
    "youthful",
    "zealous",
    "zen",
];

/// Scientists and engineers, as in Docker's generator.
const SURNAMES: &[&str] = &[
    "agnesi",
    "albattani",
    "allen",
    "archimedes",
    "babbage",
    "bardeen",
    "bartik",
    "bell",
    "bhabha",
    "blackwell",
    "bohr",
    "booth",
    "borg",
    "bose",
    "brahmagupta",
    "brattain",
    "brown",
    "carson",
    "cerf",
    "chandrasekhar",
    "curie",
    "darwin",
    "davinci",
    "dijkstra",
    "einstein",
    "elion",
    "euclid",
    "euler",
    "faraday",
    "fermat",
    "fermi",
    "feynman",
    "franklin",
    "galileo",
    "gauss",
    "goldberg",
    "goodall",
    "hamilton",
    "hawking",
    "heisenberg",
    "hertz",
    "hodgkin",
    "hopper",
    "hypatia",
    "jackson",
    "jang",
    "johnson",
    "kalam",
    "kepler",
    "khorana",
    "knuth",
    "kowalevski",
    "lalande",
    "lamarr",
    "leakey",
    "leavitt",
    "liskov",
    "lovelace",
    "lumiere",
    "mayer",
    "mcclintock",
    "meitner",
    "mendel",
    "mirzakhani",
    "montalcini",
    "morse",
    "napier",
    "newton",
    "noether",
    "noyce",
    "pascal",
    "pasteur",
    "payne",
    "perlman",
    "pike",
    "planck",
    "raman",
    "ramanujan",
    "ride",
    "ritchie",
    "rubin",
    "sammet",
    "shannon",
    "shockley",
    "sinoussi",
    "stonebraker",
    "swanson",
    "tesla",
    "thompson",
    "torvalds",
    "turing",
    "vaughan",
    "villani",
    "wescoff",
    "wiles",
    "williams",
    "wilson",
    "wing",
    "wozniak",
    "wright",
    "yalow",
    "yonath",
];

/// A random `adjective_surname` name. After a collision, the caller asks again with
/// `retry > 0`, which appends a digit as Moby does.
pub fn random_name(retry: u32) -> std::io::Result<String> {
    let [a, b, c, d, digit] = random_bytes::<5>()?;
    let pick = |list: &[&'static str], x: u8, y: u8| {
        list[usize::from(u16::from_le_bytes([x, y])) % list.len()]
    };
    let mut name = format!("{}_{}", pick(ADJECTIVES, a, b), pick(SURNAMES, c, d));
    if retry > 0 {
        name.push(char::from(b'0' + digit % 10));
    }
    Ok(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_are_64_hex_digits_and_unique() {
        let uuid = random_uuid().expect("uuid");
        assert_eq!(uuid.len(), 36);
        assert_eq!(&uuid[14..15], "4", "version 4: {uuid}");
        assert!(
            matches!(&uuid[19..20], "8" | "9" | "a" | "b"),
            "variant: {uuid}"
        );
        assert_eq!(
            super::uuid(&[0xab; 16]),
            "abababab-abab-abab-abab-abababababab"
        );
        let a = random_id().expect("id");
        let b = random_id().expect("id");
        assert_eq!(a.len(), 64);
        assert!(
            a.bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
        );
        assert_ne!(a, b);
        assert!(!a[..SHORT_ID_LEN].bytes().all(|b| b.is_ascii_digit()));
    }

    #[test]
    fn id_encoding() {
        let mut bytes = [0; 32];
        bytes[0] = 0xab;
        bytes[31] = 0x01;
        let id = id_from_bytes(bytes);
        assert!(id.starts_with("ab00"));
        assert!(id.ends_with("01"));
    }

    #[test]
    fn names_follow_mobys_rule() {
        for good in ["web", "a1", "my_app.v2-blue", "0x"] {
            assert!(is_valid_name(good), "{good}");
        }
        for bad in ["", "a", "_web", "-web", ".web", "web/1", "wéb", "web app"] {
            assert!(!is_valid_name(bad), "{bad}");
        }
    }

    #[test]
    fn random_names_are_valid() {
        for retry in 0..3 {
            let name = random_name(retry).expect("name");
            assert!(is_valid_name(&name), "{name}");
            assert!(name.contains('_'));
            assert_eq!(name.ends_with(|c: char| c.is_ascii_digit()), retry > 0);
        }
    }
}
