// SPDX-License-Identifier: BSD-3-Clause

//! Identity of a launched process that stays valid after its manager is gone.
//!
//! A PID alone can be reused. A PID with its start time names one process within one
//! boot, one PID namespace, and one time namespace, so all of these are recorded. The
//! crate forbids unsafe code, so processes are observed through `/proc`.
//!
//! [`ProcessEvidence::Exited`] is returned only when this view of `/proc` would have
//! shown the process. Everything else that is not a live match is `Unknown`.

use std::{
    fs,
    io::{ErrorKind, Write},
    path::{Path, PathBuf},
};

const HEADER: &str = "fole-qemu-process 1";
const NONE: &str = "none";
/// Linux reports this when a process is reaped between opening and reading its files.
const ESRCH: i32 = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ProcessEvidence {
    /// The recorded process still exists.
    Alive,
    /// The recorded process is gone, even if its PID is in use again.
    Exited,
    /// Nothing here shows either.
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ProcessIdentity {
    /// Tells a reboot of this machine from another machine reading the same record.
    machine_id: Option<String>,
    boot_id: String,
    pid_namespace: String,
    /// Start times are reported relative to the reader's time namespace.
    time_namespace: String,
    pid: u32,
    /// Clock ticks since boot, field 22 of `/proc/<pid>/stat`.
    start_ticks: u64,
}

/// Where processes are observed.
pub(super) struct HostProcesses {
    proc: PathBuf,
    machine_id: PathBuf,
}

struct ProcessStat {
    state: String,
    threads: u32,
    start_ticks: u64,
}

impl HostProcesses {
    pub(super) fn system() -> Self {
        Self {
            proc: "/proc".into(),
            machine_id: "/etc/machine-id".into(),
        }
    }

    #[cfg(test)]
    pub(super) fn at(proc: &str) -> Self {
        Self {
            proc: proc.into(),
            machine_id: "/etc/machine-id".into(),
        }
    }

    /// Identifies a child that the caller has not reaped, so its PID cannot be reused.
    ///
    /// Returns `None` where the identity could not be checked reliably later.
    pub(super) fn identify(&self, pid: u32) -> Option<ProcessIdentity> {
        let time_namespace = self.time_namespace("time")?;
        if !self.shows_every_process()
            || self.time_namespace("time_for_children")? != time_namespace
        {
            return None;
        }
        Some(ProcessIdentity {
            machine_id: self.machine_id(),
            boot_id: self.boot_id()?,
            pid_namespace: self.pid_namespace()?,
            time_namespace,
            pid,
            start_ticks: self.stat(pid)??.start_ticks,
        })
    }

    pub(super) fn evidence(&self, recorded: &ProcessIdentity) -> ProcessEvidence {
        self.exited(recorded)
            .map_or(ProcessEvidence::Unknown, |exited| {
                if exited {
                    ProcessEvidence::Exited
                } else {
                    ProcessEvidence::Alive
                }
            })
    }

    fn exited(&self, recorded: &ProcessIdentity) -> Option<bool> {
        if self.boot_id()? != recorded.boot_id {
            // No process survives a reboot, but another machine also has another boot.
            let same_machine =
                recorded.machine_id.is_some() && self.machine_id() == recorded.machine_id;
            return same_machine.then_some(true);
        }
        if self.pid_namespace()? != recorded.pid_namespace {
            return None;
        }
        if self.time_namespace("time")? != recorded.time_namespace || !self.shows_every_process() {
            return None;
        }
        let Some(current) = self.stat(recorded.pid)? else {
            return Some(true);
        };
        // A zombie leader can still have running threads.
        let finished = matches!(current.state.as_str(), "Z" | "X") && current.threads <= 1;
        Some(current.start_ticks != recorded.start_ticks || finished)
    }

    /// Whether `/proc` belongs to this PID namespace and hides no process of other
    /// users. Otherwise a missing entry does not mean that the process is gone.
    fn shows_every_process(&self) -> bool {
        // Lists one PID per namespace, from the one `/proc` belongs to down to ours.
        let own_namespace = self.read("self/status").is_some_and(|status| {
            status
                .lines()
                .find_map(|line| line.strip_prefix("NSpid:"))
                .is_some_and(|pids| pids.trim() == std::process::id().to_string())
        });
        // The last mount at a path is the visible one.
        let unrestricted = self.read("self/mountinfo").is_some_and(|mounts| {
            mounts
                .lines()
                .rfind(|line| line.split(' ').nth(4) == Some("/proc"))
                .and_then(|line| line.split_once(" - "))
                .is_some_and(|(_, source)| {
                    source.starts_with("proc ") && !source.contains("hidepid=")
                })
        });
        own_namespace && unrestricted
    }

    /// `Some(None)` means that no such process exists, `None` that it is unclear.
    fn stat(&self, pid: u32) -> Option<Option<ProcessStat>> {
        let text = match fs::read_to_string(self.proc.join(pid.to_string()).join("stat")) {
            Ok(text) => text,
            Err(error)
                if error.kind() == ErrorKind::NotFound || error.raw_os_error() == Some(ESRCH) =>
            {
                return Some(None);
            }
            Err(_) => return None,
        };
        // The command name can contain spaces and parentheses, so split at the last one.
        let (command, rest) = text.rsplit_once(')')?;
        if command.split_once(" (")?.0 != pid.to_string() {
            return None;
        }
        // Starts at field 3, the state.
        let fields: Vec<&str> = rest.split_whitespace().collect();
        Some(Some(ProcessStat {
            state: (*fields.first()?).to_owned(),
            threads: fields.get(17)?.parse().ok()?,
            start_ticks: fields.get(19)?.parse().ok()?,
        }))
    }

    fn read(&self, path: &str) -> Option<String> {
        fs::read_to_string(self.proc.join(path)).ok()
    }

    fn boot_id(&self) -> Option<String> {
        let id = self.read("sys/kernel/random/boot_id")?.trim().to_owned();
        (!id.is_empty()).then_some(id)
    }

    /// `None` if absent or not initialized, as in many containers.
    fn machine_id(&self) -> Option<String> {
        let id = fs::read_to_string(&self.machine_id).ok()?.trim().to_owned();
        (id.len() == 32 && id.bytes().all(|byte| byte.is_ascii_hexdigit())).then_some(id)
    }

    fn pid_namespace(&self) -> Option<String> {
        let link = fs::read_link(self.proc.join("self/ns/pid")).ok()?;
        link.to_str().map(str::to_owned)
    }

    fn time_namespace(&self, name: &str) -> Option<String> {
        match fs::read_link(self.proc.join("self/ns").join(name)) {
            Ok(link) => link.to_str().map(str::to_owned),
            // Kernels without time namespaces have a single clock.
            Err(error) if error.kind() == ErrorKind::NotFound => Some(NONE.to_owned()),
            Err(_) => None,
        }
    }
}

impl ProcessIdentity {
    /// Returns `None` if the record is missing, damaged, or of another version.
    pub(super) fn load(path: &Path) -> Option<Self> {
        let text = fs::read_to_string(path).ok()?;
        let mut lines = text.lines().skip(1);
        let mut field = |name: &str| {
            let (key, value) = lines.next()?.split_once(' ')?;
            (key == name).then(|| value.to_owned())
        };
        let identity = Self {
            machine_id: field("machine").map(|id| (id != NONE).then_some(id))?,
            boot_id: field("boot")?,
            pid_namespace: field("pid_namespace")?,
            time_namespace: field("time_namespace")?,
            pid: field("pid")?.parse().ok()?,
            start_ticks: field("start")?.parse().ok()?,
        };
        // Rejects truncation and anything else that `save` would not have written.
        (identity.to_text() == text).then_some(identity)
    }

    /// Replaces the record atomically and durably, so it can also prove a reboot.
    pub(super) fn save(&self, path: &Path) -> std::io::Result<()> {
        let temporary = path.with_extension("tmp");
        let mut file = fs::File::create(&temporary)?;
        file.write_all(self.to_text().as_bytes())?;
        file.sync_all()?;
        fs::rename(&temporary, path)?;
        path.parent()
            .map_or(Ok(()), |directory| fs::File::open(directory)?.sync_all())
    }

    fn to_text(&self) -> String {
        format!(
            "{HEADER}\nmachine {}\nboot {}\npid_namespace {}\ntime_namespace {}\npid {}\nstart {}\n",
            self.machine_id.as_deref().unwrap_or(NONE),
            self.boot_id,
            self.pid_namespace,
            self.time_namespace,
            self.pid,
            self.start_ticks,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, os::unix::fs::symlink};

    const PID: u32 = 4242;
    const MACHINE: &str = "0123456789abcdef0123456789abcdef";

    /// A fake `/proc` and machine ID, removed on drop.
    struct Host {
        root: PathBuf,
        processes: HostProcesses,
    }

    impl Host {
        fn new(name: &str) -> Self {
            let root =
                std::env::temp_dir().join(format!("fole-proc-{name}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&root);
            let host = Self {
                processes: HostProcesses {
                    proc: root.clone(),
                    machine_id: root.join("machine-id"),
                },
                root,
            };
            host.write("machine-id", &format!("{MACHINE}\n"));
            host.write("sys/kernel/random/boot_id", "boot-a\n");
            host.write(
                "self/status",
                &format!("Name:\tx\nNSpid:\t{}\n", std::process::id()),
            );
            host.mount("rw");
            host.namespace("pid", "pid:[1]");
            host.namespace("time", "time:[1]");
            host.namespace("time_for_children", "time:[1]");
            host.process("S", 1, 500);
            host
        }

        fn write(&self, path: &str, text: &str) {
            let path = self.root.join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        }

        fn mount(&self, options: &str) {
            self.write(
                "self/mountinfo",
                &format!("30 37 0:27 / /proc rw shared:5 - proc proc {options}\n"),
            );
        }

        fn namespace(&self, name: &str, target: &str) {
            let path = self.root.join("self/ns").join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            let _ = fs::remove_file(&path);
            symlink(target, path).unwrap();
        }

        /// The command name contains the separators that a naive parser trips on.
        fn process(&self, state: &str, threads: u32, start: u64) {
            self.write(
                &format!("{PID}/stat"),
                &format!(
                    "{PID} (q) R 1 (x) {state} 1 1 1 0 -1 0 0 0 0 0 0 0 0 0 20 0 {threads} 0 {start} 7 8\n"
                ),
            );
        }

        fn identify(&self) -> ProcessIdentity {
            self.processes.identify(PID).expect("identity")
        }
    }

    impl Drop for Host {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    #[test]
    fn the_same_process_is_alive_and_a_missing_one_has_exited() {
        let host = Host::new("exit");
        let recorded = host.identify();
        assert_eq!(host.processes.evidence(&recorded), ProcessEvidence::Alive);

        fs::remove_dir_all(host.root.join(PID.to_string())).unwrap();
        assert_eq!(host.processes.evidence(&recorded), ProcessEvidence::Exited);
    }

    #[test]
    fn a_reused_pid_is_not_the_recorded_process() {
        let host = Host::new("reuse");
        let recorded = host.identify();
        host.process("S", 1, 501);
        assert_eq!(host.processes.evidence(&recorded), ProcessEvidence::Exited);
    }

    #[test]
    fn a_zombie_has_exited_only_once_no_other_thread_remains() {
        let host = Host::new("zombie");
        let recorded = host.identify();
        host.process("Z", 2, 500);
        assert_eq!(host.processes.evidence(&recorded), ProcessEvidence::Alive);
        host.process("Z", 1, 500);
        assert_eq!(host.processes.evidence(&recorded), ProcessEvidence::Exited);
    }

    #[test]
    fn a_reboot_of_the_same_machine_ends_the_process_even_if_the_pid_matches() {
        let host = Host::new("reboot");
        let recorded = host.identify();
        host.write("sys/kernel/random/boot_id", "boot-b\n");
        assert_eq!(host.processes.evidence(&recorded), ProcessEvidence::Exited);
    }

    #[test]
    fn a_reboot_is_proven_before_comparing_namespaces_that_exist_only_within_a_boot() {
        let host = Host::new("reboot-pid-namespace");
        let recorded = host.identify();
        host.write("sys/kernel/random/boot_id", "boot-b\n");
        host.namespace("pid", "pid:[2]");
        host.namespace("time", "time:[2]");
        assert_eq!(host.processes.evidence(&recorded), ProcessEvidence::Exited);
    }

    #[test]
    fn another_boot_proves_nothing_unless_the_machine_is_known_to_be_the_same() {
        for machine in ["ffffffffffffffffffffffffffffffff\n", "", "uninitialized\n"] {
            let host = Host::new("machine");
            let recorded = host.identify();
            host.write("sys/kernel/random/boot_id", "boot-b\n");
            host.write("machine-id", machine);
            assert_eq!(host.processes.evidence(&recorded), ProcessEvidence::Unknown);
        }

        let host = Host::new("machine-never-known");
        host.write("machine-id", "");
        let recorded = host.identify();
        host.write("sys/kernel/random/boot_id", "boot-b\n");
        assert_eq!(host.processes.evidence(&recorded), ProcessEvidence::Unknown);
    }

    #[test]
    fn a_missing_pid_proves_nothing_when_this_view_could_hide_the_process() {
        type Change = fn(&Host);
        let changes: [(&str, Change); 8] = [
            ("pid namespace", |host| host.namespace("pid", "pid:[2]")),
            ("time namespace", |host| host.namespace("time", "time:[2]")),
            ("hidepid", |host| host.mount("rw,hidepid=invisible")),
            ("proc of another namespace", |host| {
                let pid = std::process::id();
                host.write("self/status", &format!("NSpid:\t{pid}\t7\n"));
            }),
            ("no status", |host| {
                fs::remove_file(host.root.join("self/status")).unwrap();
            }),
            ("no mountinfo", |host| host.write("self/mountinfo", "")),
            ("no boot id", |host| {
                host.write("sys/kernel/random/boot_id", "");
            }),
            ("proc overmounted", |host| {
                let path = host.root.join("self/mountinfo");
                let mounts = fs::read_to_string(&path).unwrap();
                let over = "31 30 0:28 / /proc rw - tmpfs tmpfs rw\n";
                fs::write(path, mounts + over).unwrap();
            }),
        ];
        for (name, change) in changes {
            let host = Host::new("view");
            let recorded = host.identify();
            fs::remove_dir_all(host.root.join(PID.to_string())).unwrap();
            change(&host);
            assert_eq!(
                host.processes.evidence(&recorded),
                ProcessEvidence::Unknown,
                "{name}"
            );
        }
    }

    #[test]
    fn an_unreadable_process_record_proves_nothing() {
        let host = Host::new("garbled");
        let recorded = host.identify();
        for stat in [
            "",
            "4242 (qemu",
            "4242 (qemu) S 1",
            "7 (qemu) S 1 1 1 0 -1 0 0 0 0 0 0 0 0 0 20 0 1 0 9 7",
        ] {
            host.write(&format!("{PID}/stat"), stat);
            assert_eq!(
                host.processes.evidence(&recorded),
                ProcessEvidence::Unknown,
                "{stat:?}"
            );
        }
    }

    #[test]
    fn a_process_is_not_identified_when_the_identity_could_not_be_checked_later() {
        let host = Host::new("identify");
        host.mount("rw,hidepid=2");
        assert_eq!(host.processes.identify(PID), None, "hidepid");
        host.mount("rw");
        host.namespace("time_for_children", "time:[2]");
        assert_eq!(host.processes.identify(PID), None, "child time namespace");
        host.namespace("time_for_children", "time:[1]");
        assert!(host.processes.identify(PID).is_some());
        assert_eq!(host.processes.identify(PID + 1), None, "missing process");
    }

    #[test]
    fn kernels_without_time_namespaces_are_supported() {
        let host = Host::new("no-time-ns");
        fs::remove_file(host.root.join("self/ns/time")).unwrap();
        fs::remove_file(host.root.join("self/ns/time_for_children")).unwrap();
        let recorded = host.identify();
        assert_eq!(host.processes.evidence(&recorded), ProcessEvidence::Alive);
    }

    #[test]
    fn a_saved_identity_loads_unchanged_and_a_damaged_one_does_not_load() {
        let host = Host::new("record");
        let path = host.root.join("process");
        assert_eq!(ProcessIdentity::load(&path), None, "missing");
        for machine in [MACHINE, ""] {
            host.write("machine-id", machine);
            let recorded = host.identify();
            recorded.save(&path).unwrap();
            assert_eq!(ProcessIdentity::load(&path), Some(recorded));
        }

        let text = fs::read_to_string(&path).unwrap();
        for length in 0..text.len() {
            fs::write(&path, &text[..length]).unwrap();
            assert_eq!(ProcessIdentity::load(&path), None, "truncated at {length}");
        }
        for damaged in [
            format!("{text}extra\n"),
            text.replace("process 1", "process 2"),
            text.replace("pid 4242", "pid +4242"),
        ] {
            assert_ne!(damaged, text);
            fs::write(&path, &damaged).unwrap();
            assert_eq!(ProcessIdentity::load(&path), None, "{damaged}");
        }
    }

    #[test]
    fn a_real_process_is_followed_from_start_to_reaping() {
        let host = HostProcesses::system();
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        let Some(recorded) = host.identify(child.id()) else {
            // This environment hides processes, for example with hidepid.
            child.kill().unwrap();
            child.wait().unwrap();
            return;
        };
        let running = host.evidence(&recorded);
        child.kill().unwrap();
        child.wait().unwrap();
        assert_eq!(running, ProcessEvidence::Alive);
        assert_eq!(host.evidence(&recorded), ProcessEvidence::Exited);
    }
}
