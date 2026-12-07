//! Reading `/proc` and `/sys`.
//!
//! Parsers are pure functions over text so they can be tested against
//! captured files; only this module touches the filesystem. The roots are
//! configurable so tests can point at a fixture tree.

pub mod process;
pub mod system;

use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone)]
pub struct ProcRoot {
    proc: PathBuf,
    sys: PathBuf,
}

impl Default for ProcRoot {
    fn default() -> Self {
        Self::new("/proc", "/sys")
    }
}

impl ProcRoot {
    pub fn new(proc: impl Into<PathBuf>, sys: impl Into<PathBuf>) -> Self {
        Self {
            proc: proc.into(),
            sys: sys.into(),
        }
    }

    pub fn proc_path(&self, relative: &str) -> PathBuf {
        self.proc.join(relative)
    }

    pub fn sys_path(&self, relative: &str) -> PathBuf {
        self.sys.join(relative)
    }

    pub fn read(&self, relative: &str) -> io::Result<String> {
        fs::read_to_string(self.proc.join(relative))
    }

    pub fn read_sys(&self, relative: &str) -> io::Result<String> {
        fs::read_to_string(self.sys.join(relative))
    }

    /// Read one per-process file into a reused buffer. A sweep reads
    /// thousands of these, so the allocation is worth keeping.
    pub fn read_pid(&self, pid: u32, file: &str, buf: &mut String) -> io::Result<()> {
        buf.clear();
        let mut path = self.proc.join(itoa(pid));
        path.push(file);
        read_into(&path, buf)
    }

    pub fn pid_path(&self, pid: u32, file: &str) -> PathBuf {
        let mut path = self.proc.join(itoa(pid));
        path.push(file);
        path
    }

    /// Every numeric directory under the proc root.
    pub fn pids(&self) -> io::Result<Vec<u32>> {
        let mut pids = Vec::with_capacity(512);
        for entry in fs::read_dir(&self.proc)? {
            let entry = entry?;
            if let Some(pid) = entry.file_name().to_str().and_then(|s| s.parse().ok()) {
                pids.push(pid);
            }
        }
        Ok(pids)
    }
}

/// What a process is, as opposed to what it is using: read when it is
/// first seen, and again when it calls exec.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Described {
    pub cmdline: String,
    pub exe: String,
    /// Its control group's path on the unified hierarchy.
    pub cgroup: String,
}

impl ProcRoot {
    /// Each part is empty if it could not be read: the process is gone, or
    /// belongs to someone else.
    pub fn describe(&self, pid: u32, cmdline_max: usize, buf: &mut String) -> Described {
        // An argument vector can be megabytes (a link line of thousands of
        // objects), and this is read for every exec, on the thread the
        // kernel's events wait on: as much as is kept, and room for what
        // withholding a secret takes out of it.
        let head = cmdline_max.saturating_mul(4).saturating_add(4096);
        buf.clear();
        let cmdline = match read_head(&self.pid_path(pid, "cmdline"), head, buf) {
            Ok(false) => process::parse_cmdline(buf, cmdline_max),
            Ok(true) => {
                let mut cmdline = process::parse_cmdline(buf, cmdline_max);
                if !cmdline.ends_with('…') {
                    cmdline.push('…');
                }
                cmdline
            }
            Err(_) => String::new(),
        };
        let exe = fs::read_link(self.pid_path(pid, "exe"))
            .map(|path| path.to_string_lossy().into_owned())
            .unwrap_or_default();
        Described {
            cmdline,
            exe,
            cgroup: self.cgroup_of(pid, buf),
        }
    }

    pub fn cgroup_of(&self, pid: u32, buf: &mut String) -> String {
        match self.read_pid(pid, "cgroup", buf) {
            Ok(()) => crate::cgroup::parse_proc_cgroup(buf)
                .unwrap_or_default()
                .to_string(),
            Err(_) => String::new(),
        }
    }
}

fn itoa(value: u32) -> String {
    value.to_string()
}

fn read_into(path: &Path, buf: &mut String) -> io::Result<()> {
    // Into the buffer itself, which is what is reused: almost every proc
    // file is UTF-8.
    match fs::File::open(path)?.read_to_string(buf) {
        Ok(_) => Ok(()),
        // Proc files hold bytes the kernel copied from user memory (a
        // command name, an argument vector); they are not guaranteed to be
        // UTF-8, and those that are not are read again as they are.
        Err(error) if error.kind() == io::ErrorKind::InvalidData => {
            let mut bytes = Vec::with_capacity(1024);
            fs::File::open(path)?.read_to_end(&mut bytes)?;
            buf.push_str(&String::from_utf8_lossy(&bytes));
            Ok(())
        }
        Err(error) => Err(error),
    }
}

/// The first `limit` bytes of a file, and whether there was more.
fn read_head(path: &Path, limit: usize, buf: &mut String) -> io::Result<bool> {
    let mut bytes = Vec::with_capacity(limit.min(4096));
    fs::File::open(path)?
        .take(limit as u64 + 1)
        .read_to_end(&mut bytes)?;
    let cut = bytes.len() > limit;
    bytes.truncate(limit);
    buf.push_str(&String::from_utf8_lossy(&bytes));
    Ok(cut)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::Fixture;

    #[test]
    fn a_command_line_of_megabytes_is_read_as_far_as_it_is_kept() {
        let fixture = Fixture::new("procfs_long_cmdline");
        let objects: Vec<String> = (0..100_000).map(|n| format!("obj/{n}.o")).collect();
        fixture.proc_file(
            "7/cmdline",
            &format!("ld\0-o\0app\0{}\0", objects.join("\0")),
        );
        fixture.proc_file("8/cmdline", "make\0-j8\0");
        fixture.proc_file(
            "9/cmdline",
            &format!("cc\0--password={}\0-v\0", "x".repeat(9000)),
        );
        let root = fixture.root();
        let mut buf = String::new();
        let long = root.describe(7, 100, &mut buf).cmdline;
        assert!(long.starts_with("ld -o app obj/0.o obj/1.o"), "{long}");
        assert!(long.ends_with('…') && long.len() <= 104, "{long}");
        assert_eq!(root.describe(8, 100, &mut buf).cmdline, "make -j8");
        // A secret longer than what is read is still withheld, and the
        // line said to go on.
        let secret = root.describe(9, 100, &mut buf).cmdline;
        assert!(
            !secret.contains("xxxx") && secret.ends_with('…'),
            "{secret}"
        );
    }

    #[test]
    fn a_file_that_is_not_utf8_is_read_as_it_is() {
        let fixture = Fixture::new("procfs_not_utf8");
        let path = fixture.path("comm");
        std::fs::write(&path, b"caf\xe9\n").unwrap();
        let mut buf = String::from("kept ");
        read_into(&path, &mut buf).unwrap();
        assert_eq!(buf, "kept caf\u{fffd}\n");
    }
}
