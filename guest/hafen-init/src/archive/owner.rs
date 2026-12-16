//! The owner of files a `PUT` with `copyUIDGID` extracts: the container's `Config.User`
//! resolved from the container's own `/etc/passwd` and `/etc/group`, as Moby's `getUIDGID`
//! (`daemon/archive_tarcopyoptions_unix.go`) does with `moby/sys/user`. Pure logic, tested on the
//! host; the caller reads the files inside the container's view.

/// Moby's error when a name has no entry (`user.ErrNoPasswdEntries`).
const NO_PASSWD_ENTRIES: &str = "no matching entries in passwd file";

/// Moby's error when a group name has no entry (`user.ErrNoGroupEntries`).
const NO_GROUP_ENTRIES: &str = "no matching entries in group file";

/// The container's files, read on demand; an error says why a file cannot be read.
pub trait Files {
    fn passwd(&mut self) -> Result<Vec<u8>, String>;
    fn group(&mut self) -> Result<Vec<u8>, String>;
}

/// `(uid, gid)` for `user` (`name`, `uid`, `name:group`, `:gid`, `uid:`, …). The error text is
/// Moby's and reaches the client as an invalid parameter.
pub fn resolve(user: &str, files: &mut dyn Files) -> Result<(u32, u32), String> {
    let (user_part, group_part) = user.split_once(':').unwrap_or((user, ""));
    let (mut uid, mut gid) = (0, 0);
    if !user_part.is_empty() {
        (uid, gid) = lookup_user(user_part, files)?;
    }
    if !group_part.is_empty() {
        gid = lookup_group(group_part, files)?;
    }
    Ok((uid, gid))
}

/// Go's `getIDOrName`: a number up to `MaxInt32` is an ID.
fn id(name_or_id: &str) -> Option<u32> {
    name_or_id
        .parse::<u32>()
        .ok()
        .filter(|&id| i32::try_from(id).is_ok())
}

fn lookup_user(name_or_id: &str, files: &mut dyn Files) -> Result<(u32, u32), String> {
    if let Some(uid) = id(name_or_id) {
        // An unknown numeric user is fine: its group is 0.
        let found = files
            .passwd()
            .ok()
            .and_then(|passwd| entries(&passwd).find(|entry| number(entry, 2) == Some(uid)));
        return Ok(found.map_or((uid, 0), |entry| (uid, number(&entry, 3).unwrap_or(0))));
    }
    let failed =
        |reason: &str| format!("failed to look up user {name_or_id:?} in container: {reason}");
    let passwd = files.passwd().map_err(|error| failed(&error))?;
    let entry = entries(&passwd)
        .find(|entry| entry.first().is_some_and(|name| *name == name_or_id))
        .ok_or_else(|| failed(NO_PASSWD_ENTRIES))?;
    Ok((
        number(&entry, 2).unwrap_or(0),
        number(&entry, 3).unwrap_or(0),
    ))
}

fn lookup_group(name_or_id: &str, files: &mut dyn Files) -> Result<u32, String> {
    if let Some(gid) = id(name_or_id) {
        return Ok(gid);
    }
    let failed =
        |reason: &str| format!("failed to look up group {name_or_id:?} in container: {reason}");
    let group = files.group().map_err(|error| failed(&error))?;
    entries(&group)
        .find(|entry| entry.first().is_some_and(|name| *name == name_or_id))
        .map(|entry| number(&entry, 2).unwrap_or(0))
        .ok_or_else(|| failed(NO_GROUP_ENTRIES))
}

/// The colon-separated fields of every non-empty line (`moby/sys/user`'s parser: no comments).
fn entries(file: &[u8]) -> impl Iterator<Item = Vec<String>> + '_ {
    file.split(|&b| b == b'\n').filter_map(|line| {
        let line = String::from_utf8_lossy(line);
        let line = line.trim();
        (!line.is_empty()).then(|| line.split(':').map(str::to_owned).collect())
    })
}

/// A numeric field; `moby/sys/user` reads anything else as 0.
fn number(entry: &[String], index: usize) -> Option<u32> {
    entry.get(index).map(|field| field.parse().unwrap_or(0))
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fake {
        passwd: Option<&'static str>,
        group: Option<&'static str>,
    }

    impl Files for Fake {
        fn passwd(&mut self) -> Result<Vec<u8>, String> {
            self.passwd
                .map(|text| text.as_bytes().to_vec())
                .ok_or_else(|| "open /etc/passwd: no such file or directory".to_owned())
        }

        fn group(&mut self) -> Result<Vec<u8>, String> {
            self.group
                .map(|text| text.as_bytes().to_vec())
                .ok_or_else(|| "open /etc/group: no such file or directory".to_owned())
        }
    }

    fn files() -> Fake {
        Fake {
            passwd: Some("root:x:0:0:root:/root:/bin/sh\ntestuser:x:2375:2376::/home/testuser:\n"),
            group: Some("root:x:0:\ntestgroup:x:2376:\n"),
        }
    }

    /// The cases of Moby's `TestCopyToContainerCopyUIDGID`.
    #[test]
    fn resolves_like_moby() {
        for (user, expected) in [
            ("testuser:testgroup", (2375, 2376)),
            ("7777:", (7777, 0)),
            (":7777", (0, 7777)),
            ("2375", (2375, 2376)),
            ("7777", (7777, 0)),
            ("2375:2376", (2375, 2376)),
            ("testuser", (2375, 2376)),
            ("testuser:7777", (2375, 7777)),
            ("7777:testgroup", (7777, 2376)),
        ] {
            assert_eq!(resolve(user, &mut files()), Ok(expected), "{user}");
        }
    }

    #[test]
    fn unknown_names_fail_with_moby_s_messages() {
        assert_eq!(
            resolve("nobody", &mut files()),
            Err(
                "failed to look up user \"nobody\" in container: no matching entries in \
                 passwd file"
                    .to_owned()
            )
        );
        assert_eq!(
            resolve("0:staff", &mut files()),
            Err(
                "failed to look up group \"staff\" in container: no matching entries in \
                 group file"
                    .to_owned()
            )
        );
        let mut missing = Fake {
            passwd: None,
            group: None,
        };
        assert!(
            resolve("someone", &mut missing)
                .expect_err("no passwd")
                .contains("no such file")
        );
        // Numeric IDs need no files.
        assert_eq!(resolve("12:34", &mut missing), Ok((12, 34)));
    }

    #[test]
    fn ids_above_max_int32_are_names() {
        assert_eq!(id("2147483647"), Some(2_147_483_647));
        assert_eq!(id("2147483648"), None);
    }
}
