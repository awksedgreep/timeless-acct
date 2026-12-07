//! uid to user name, asked again now and then.

use std::collections::HashMap;
use std::ffi::CStr;
use std::time::{Duration, Instant};

#[derive(Debug, Default)]
pub struct Users {
    names: HashMap<u32, (String, Instant)>,
}

/// How long a name is kept before it is asked for again: an account can
/// be renamed, removed, or made.
const KEPT: Duration = Duration::from_secs(3600);

/// How long a uid with no name, or one systemd lends a service while it
/// runs, is kept: `DynamicUser=` names a uid for its service while it
/// runs, and lends it to another after.
const LENT: Duration = Duration::from_secs(60);

/// The uids systemd lends to services with `DynamicUser=`.
const DYNAMIC: std::ops::RangeInclusive<u32> = 61184..=65519;

impl Users {
    /// The account name, or the number itself when the uid has no account
    /// (a container's user, a deleted account).
    pub fn name(&mut self, uid: u32) -> &str {
        self.name_at(uid, Instant::now(), lookup)
    }

    fn name_at(&mut self, uid: u32, now: Instant, lookup: impl Fn(u32) -> String) -> &str {
        let kept = |name: &str| {
            if DYNAMIC.contains(&uid) || name.parse::<u32>() == Ok(uid) {
                LENT
            } else {
                KEPT
            }
        };
        let entry = self.names.entry(uid).or_insert_with(|| (lookup(uid), now));
        if now.duration_since(entry.1) >= kept(&entry.0) {
            *entry = (lookup(uid), now);
        }
        &entry.0
    }
}

fn lookup(uid: u32) -> String {
    let mut buf = vec![0_u8; 4096];
    loop {
        // SAFETY: passwd is plain data the call fills in; every pointer it
        // stores points into `buf`, which outlives the read below.
        let mut passwd: libc::passwd = unsafe { std::mem::zeroed() };
        let mut result: *mut libc::passwd = std::ptr::null_mut();
        let rc = unsafe {
            libc::getpwuid_r(
                uid,
                &mut passwd,
                buf.as_mut_ptr().cast(),
                buf.len(),
                &mut result,
            )
        };
        if rc == libc::ERANGE && buf.len() < (1 << 20) {
            buf.resize(buf.len() * 4, 0);
            continue;
        }
        if rc != 0 || result.is_null() || passwd.pw_name.is_null() {
            return uid.to_string();
        }
        // SAFETY: on success pw_name is a NUL-terminated string inside buf.
        let name = unsafe { CStr::from_ptr(passwd.pw_name) };
        return name.to_string_lossy().into_owned();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn root_has_a_name_and_an_unknown_uid_is_its_number() {
        let mut users = Users::default();
        assert_eq!(users.name(0), "root");
        assert_eq!(users.name(4_000_000_123), "4000000123");
    }

    #[test]
    fn a_name_lent_or_missing_is_asked_for_again_sooner() {
        let mut users = Users::default();
        let start = Instant::now();
        let named = |name: &'static str| move |_: u32| name.to_string();
        // A service's lent uid, named while it ran; another's after.
        assert_eq!(users.name_at(61200, start, named("a-service")), "a-service");
        let soon = start + Duration::from_secs(30);
        assert_eq!(users.name_at(61200, soon, named("b-service")), "a-service");
        let later = start + LENT;
        assert_eq!(users.name_at(61200, later, named("b-service")), "b-service");
        // An account made after its uid was first seen.
        assert_eq!(users.name_at(1500, start, |uid| uid.to_string()), "1500");
        assert_eq!(users.name_at(1500, later, named("newcomer")), "newcomer");
        // An account's name is kept for an hour.
        assert_eq!(users.name_at(1000, start, named("mark")), "mark");
        assert_eq!(users.name_at(1000, later, named("renamed")), "mark");
        assert_eq!(
            users.name_at(1000, start + KEPT, named("renamed")),
            "renamed"
        );
    }
}
