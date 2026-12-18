//! The container's process user, resolved from its own `/etc/passwd` and `/etc/group` as Docker
//! does it at every start (`getUser` in Moby's `daemon/oci_linux.go`, which uses
//! `moby/sys/user.GetExecUserPath` and `GetAdditionalGroupsPath`).
//!
//! - `User` is `user[:group]`; each part is a name or a number. Empty means `root`.
//! - A numeric user without a passwd entry is used as is (gid 0); a name must exist.
//! - Without an explicit group, the gid comes from the passwd entry and the supplementary
//!   groups are every group in `/etc/group` that lists the user by name.
//! - With an explicit group, there are no supplementary groups from `/etc/group`.
//! - `HostConfig.GroupAdd` adds groups by name or number.
//! - The additional groups start with the gid itself, as Moby's `getUser` lists them, so an
//!   `exec` keeps the primary group next to the added ones.
//! - `home` is the passwd entry's home directory (`/` without one); the runtime sets `HOME` from
//!   it when the environment has none, as runc does.

/// Largest uid or gid Docker accepts (`math.MaxInt32`).
const MAX_ID: i64 = i32::MAX as i64;

/// The resolved process user.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessUser {
    pub uid: u32,
    pub gid: u32,
    pub additional_gids: Vec<u32>,
    pub home: String,
}

impl Default for ProcessUser {
    fn default() -> Self {
        Self {
            uid: 0,
            gid: 0,
            additional_gids: vec![0],
            home: "/".to_owned(),
        }
    }
}

/// Resolution failed; the text is Moby's.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum UserError {
    #[error("unable to find user {0}: no matching entries in passwd file")]
    NoUser(String),
    #[error("unable to find group {0}: no matching entries in group file")]
    NoGroup(String),
    #[error("Unable to find group {0}: no matching entries in group file")]
    NoAdditionalGroup(String),
    #[error("uids and gids must be in range 0-{MAX_ID}")]
    Range,
}

struct PasswdEntry<'a> {
    name: &'a str,
    uid: i64,
    gid: i64,
    home: &'a str,
}

struct GroupEntry<'a> {
    name: &'a str,
    gid: i64,
    members: Vec<&'a str>,
}

/// Splits `line` at `:` into exactly `N` fields; missing ones are empty, extra ones dropped
/// (`parseLine` in `moby/sys/user`).
fn fields<const N: usize>(line: &str) -> [&str; N] {
    let mut fields = [""; N];
    for (field, value) in fields.iter_mut().zip(line.split(':')) {
        *field = value;
    }
    fields
}

/// A number as Go's `strconv.Atoi` reads it, 0 if it is none (as `parseLine` does).
fn number(field: &str) -> i64 {
    field.parse().unwrap_or(0)
}

/// Non-empty, trimmed lines.
fn lines(file: &str) -> impl Iterator<Item = &str> {
    file.lines().map(str::trim).filter(|line| !line.is_empty())
}

fn passwd(file: &str) -> impl Iterator<Item = PasswdEntry<'_>> {
    lines(file).map(|line| {
        let [name, _, uid, gid, _, home, _] = fields::<7>(line);
        PasswdEntry {
            name,
            uid: number(uid),
            gid: number(gid),
            home,
        }
    })
}

fn groups(file: &str) -> impl Iterator<Item = GroupEntry<'_>> {
    lines(file).map(|line| {
        let [name, _, gid, members] = fields::<4>(line);
        GroupEntry {
            name,
            gid: number(gid),
            members: if members.is_empty() {
                Vec::new()
            } else {
                members.split(',').collect()
            },
        }
    })
}

fn id(value: i64) -> Result<u32, UserError> {
    if (0..=MAX_ID).contains(&value) {
        u32::try_from(value).map_err(|_| UserError::Range)
    } else {
        Err(UserError::Range)
    }
}

/// Resolves `spec` (`Config.User`) and `group_add` (`HostConfig.GroupAdd`) against the
/// container's `/etc/passwd` and `/etc/group` (`None`: the file does not exist).
pub fn resolve(
    spec: &str,
    group_add: &[String],
    passwd_file: Option<&str>,
    group_file: Option<&str>,
) -> Result<ProcessUser, UserError> {
    let [user_arg, group_arg] = fields::<2>(spec);
    let uid_arg = user_arg.parse::<i64>().ok();
    let gid_arg = group_arg.parse::<i64>().ok();

    let mut uid: i64 = 0;
    let mut gid: i64 = 0;
    let mut home = "/".to_owned();
    let matched = passwd_file.and_then(|file| {
        passwd(file).find(|entry| match (user_arg, uid_arg) {
            ("", _) => entry.uid == 0,
            (_, Some(uid)) => entry.uid == uid,
            (name, None) => entry.name == name,
        })
    });
    let matched_name = match matched {
        Some(entry) => {
            uid = entry.uid;
            gid = entry.gid;
            entry.home.clone_into(&mut home);
            Some(entry.name)
        }
        None if user_arg.is_empty() => None,
        None => {
            // Only a number may name a user without a passwd entry.
            uid = uid_arg.ok_or_else(|| UserError::NoUser(user_arg.to_owned()))?;
            id(uid)?;
            None
        }
    };

    let mut additional = Vec::new();
    let mut add = |gid: i64| {
        if !additional.contains(&gid) {
            additional.push(gid);
        }
    };
    if !group_arg.is_empty() {
        let found = group_file.and_then(|file| {
            groups(file).find(|group| match gid_arg {
                Some(gid) => group.gid == gid,
                None => group.name == group_arg,
            })
        });
        gid = if let Some(group) = found {
            group.gid
        } else {
            let gid = gid_arg.ok_or_else(|| UserError::NoGroup(group_arg.to_owned()))?;
            id(gid)?;
            gid
        };
    }
    add(gid);
    if let (true, Some(name), Some(file)) = (group_arg.is_empty(), matched_name, group_file) {
        groups(file)
            .filter(|group| group.members.contains(&name))
            .for_each(|group| add(group.gid));
    }
    for wanted in group_add {
        let found = group_file.and_then(|file| {
            groups(file)
                .find(|group| group.name == wanted || group.gid.to_string() == *wanted)
                .map(|group| group.gid)
        });
        let gid = if let Some(gid) = found {
            gid
        } else {
            let gid = wanted
                .parse::<i64>()
                .map_err(|_| UserError::NoAdditionalGroup(wanted.clone()))?;
            id(gid)?;
            gid
        };
        add(gid);
    }

    Ok(ProcessUser {
        uid: id(uid)?,
        gid: id(gid)?,
        additional_gids: additional.into_iter().map(id).collect::<Result<_, _>>()?,
        home,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const PASSWD: &str = "\
root:x:0:0:root:/root:/bin/sh
daemon:x:1:1:daemon:/usr/sbin:/usr/sbin/nologin
nginx:x:101:101:nginx:/var/cache/nginx:/sbin/nologin
node:x:1000:1000::/home/node:/bin/bash

broken:x:nope
";

    const GROUP: &str = "\
root:x:0:root
bin:x:1:root,bin,daemon
wheel:x:10:root
www-data:x:33:nginx
nginx:x:101:
node:x:1000:
docker:x:999:node
";

    fn resolve_with(spec: &str, group_add: &[&str]) -> Result<ProcessUser, UserError> {
        let group_add: Vec<String> = group_add.iter().map(|&g| g.to_owned()).collect();
        resolve(spec, &group_add, Some(PASSWD), Some(GROUP))
    }

    fn user(uid: u32, gid: u32, additional_gids: &[u32], home: &str) -> ProcessUser {
        ProcessUser {
            uid,
            gid,
            additional_gids: additional_gids.to_vec(),
            home: home.to_owned(),
        }
    }

    #[test]
    fn empty_user_is_root_with_roots_groups() {
        assert_eq!(resolve_with("", &[]), Ok(user(0, 0, &[0, 1, 10], "/root")));
    }

    #[test]
    fn name_takes_uid_gid_home_and_groups_from_the_files() {
        assert_eq!(
            resolve_with("node", &[]),
            Ok(user(1000, 1000, &[1000, 999], "/home/node"))
        );
        assert_eq!(
            resolve_with("nginx", &[]),
            Ok(user(101, 101, &[101, 33], "/var/cache/nginx"))
        );
    }

    #[test]
    fn number_with_an_entry_is_that_entry() {
        assert_eq!(
            resolve_with("1000", &[]),
            Ok(user(1000, 1000, &[1000, 999], "/home/node"))
        );
    }

    #[test]
    fn number_without_an_entry_is_used_as_is() {
        assert_eq!(resolve_with("4242", &[]), Ok(user(4242, 0, &[0], "/")));
        assert_eq!(resolve_with("4242:77", &[]), Ok(user(4242, 77, &[77], "/")));
    }

    #[test]
    fn explicit_group_replaces_the_gid_and_the_supplementary_groups() {
        assert_eq!(
            resolve_with("node:www-data", &[]),
            Ok(user(1000, 33, &[33], "/home/node"))
        );
        assert_eq!(
            resolve_with("nginx:0", &[]),
            Ok(user(101, 0, &[0], "/var/cache/nginx"))
        );
        assert_eq!(
            resolve_with("1000:4242", &[]),
            Ok(user(1000, 4242, &[4242], "/home/node"))
        );
    }

    #[test]
    fn group_add_appends_by_name_or_number_without_duplicates() {
        assert_eq!(
            resolve_with("node", &["www-data", "999", "4242", "wheel", "10"]),
            Ok(user(1000, 1000, &[1000, 999, 33, 4242, 10], "/home/node"))
        );
    }

    #[test]
    fn the_gid_leads_the_additional_groups() {
        // Moby's TestExecWithGroupAdd: `root:root` with added groups keeps group 0 as well.
        assert_eq!(
            resolve_with("root:root", &["www-data", "wheel", "777"]),
            Ok(user(0, 0, &[0, 33, 10, 777], "/root"))
        );
    }

    #[test]
    fn unknown_names_fail_with_mobys_messages() {
        assert_eq!(
            resolve_with("nobody", &[]).map_err(|e| e.to_string()),
            Err("unable to find user nobody: no matching entries in passwd file".to_owned())
        );
        assert_eq!(
            resolve_with("node:staff", &[]).map_err(|e| e.to_string()),
            Err("unable to find group staff: no matching entries in group file".to_owned())
        );
        assert_eq!(
            resolve_with("node", &["staff"]).map_err(|e| e.to_string()),
            Err("Unable to find group staff: no matching entries in group file".to_owned())
        );
        assert_eq!(
            resolve_with("-1", &[]).map_err(|e| e.to_string()),
            Err("uids and gids must be in range 0-2147483647".to_owned())
        );
        assert_eq!(resolve_with("1:4294967296", &[]), Err(UserError::Range));
    }

    #[test]
    fn missing_files_allow_only_numbers() {
        assert_eq!(resolve("", &[], None, None), Ok(ProcessUser::default()));
        assert_eq!(
            resolve("1000:1000", &["5".to_owned()], None, None),
            Ok(user(1000, 1000, &[1000, 5], "/"))
        );
        assert_eq!(
            resolve("node", &[], None, None),
            Err(UserError::NoUser("node".to_owned()))
        );
        assert_eq!(
            resolve("0:wheel", &[], Some(PASSWD), None),
            Err(UserError::NoGroup("wheel".to_owned()))
        );
    }

    #[test]
    fn extra_fields_and_colons_are_ignored() {
        assert_eq!(
            resolve_with("node:docker:extra", &[]),
            Ok(user(1000, 999, &[999], "/home/node"))
        );
    }
}
