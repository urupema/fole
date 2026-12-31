// SPDX-License-Identifier: BSD-3-Clause

//! Exit evidence for VMs that each run in their own systemd unit.
//!
//! Files are read through opened directories. An opened `/proc/<pid>` stays bound to
//! one process and an opened cgroup to one cgroup, so a reused PID or a restarted unit
//! causes read errors instead of answers about something else.

use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::OsString,
    fs::{self, File},
    io::Read,
    os::{fd::AsRawFd, unix::fs::MetadataExt},
    path::{Path, PathBuf},
};

use super::{VmEvidence, VmMonitor};

/// `/proc/<pid>/exe` ends with this if the file is no longer at its path.
const DELETED: &str = " (deleted)";

/// A VM cannot be watched as configured.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CgroupMonitorError {
    /// Not the plain absolute path of a service or scope in `/system.slice`.
    UnsafeCgroup(String),
    /// Not the absolute, symlink-free path of a readable ELF file, or a launcher that is
    /// the same file as QEMU.
    UnsafeBinary(PathBuf),
    /// The VM is already watched, or another VM uses this cgroup.
    AlreadyWatched {
        /// VM that could not be added.
        vm_id: u64,
        /// Cgroup that could not be added.
        cgroup: String,
    },
}

impl std::fmt::Display for CgroupMonitorError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "VM cannot be watched: {self:?}")
    }
}

impl std::error::Error for CgroupMonitorError {}

/// Tells whether only a VM's known launcher is left in the VM's systemd cgroup.
///
/// Each observation reads the unit's cgroup (version 2) and each of its processes:
///
/// - [`VmEvidence::Running`]: a process of the cgroup runs the configured QEMU binary.
/// - [`VmEvidence::Exited`]: the cgroup exists and holds nothing, or only one process
///   that was positively identified as the configured launcher, before and after the
///   members were listed again.
/// - [`VmEvidence::Unknown`]: anything else, such as a process that is neither, a second
///   launcher process, a missing cgroup, denied access, unexpected content, a child
///   cgroup, or a process that came or went meanwhile. The caller may ask again.
///
/// A process runs QEMU if its executable has the configured path, even if deleted, or is
/// the file that was there when the VM was added or is there now. It is the launcher only
/// if both the path and the file are those of the launcher when the VM was added.
///
/// A monitor created after the QEMU file was moved aside and replaced cannot know the old
/// file. A QEMU that still runs it is then `Unknown`, never `Exited`. The same holds for a
/// launcher whose file was replaced while it runs, until its unit is restarted.
///
/// # `Exited` is not a promise about later
///
/// `Exited` means that no such process exists *now*. It is also the answer before QEMU
/// first starts. The monitor has no memory and cannot tell this from an exit. A launcher
/// must therefore request a release only once it can no longer start QEMU under that
/// lease: after it reaped the QEMU process that it started, or after it gave up starting
/// one. The evidence backs such a request and does not replace it.
///
/// # `Exited` is not proof that the devices are free
///
/// The monitor does not look at file descriptors. The launcher itself, or any process
/// outside the unit, may hold a VFIO descriptor that it opened, inherited, or received
/// through a socket. This is no substitute for checking who holds the VFIO devices.
///
/// # Requirements
///
/// - systemd removes the cgroup of a stopped unit, which makes the answer `Unknown`. Ask
///   while the launcher is still in the unit.
/// - QEMU must run directly in the unit's own cgroup. One that was moved to another unit
///   is not seen.
/// - The launcher must be a dedicated ELF program that keeps one process in the unit. An
///   interpreter would make each of its scripts look like the launcher.
/// - Only root may be able to change the unit and both files. A process that may change
///   its own `/proc/<pid>/exe` can pose as the launcher, so the unit must be trusted not
///   to do that.
/// - The monitor needs access to `/proc/<pid>/exe` of every process in the unit, usually
///   as root or with `CAP_SYS_PTRACE`, and must share their PID and cgroup namespaces.
#[derive(Debug)]
pub struct CgroupVmMonitor {
    cgroups: PathBuf,
    proc: PathBuf,
    vms: BTreeMap<u64, Watched>,
}

#[derive(Debug)]
struct Watched {
    /// As in `/proc/<pid>/cgroup`, relative to the root of the hierarchy.
    cgroup: String,
    binary: PathBuf,
    /// The binary when it was configured. It may be moved or replaced while it runs.
    original: FileId,
    launcher: PathBuf,
    launcher_file: FileId,
}

/// What a process of the cgroup was positively identified as.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Program {
    Qemu,
    Launcher,
}

/// Device and inode.
type FileId = (u64, u64);

impl Default for CgroupVmMonitor {
    fn default() -> Self {
        Self::new()
    }
}

impl CgroupVmMonitor {
    /// Watches no VM yet. Uses `/sys/fs/cgroup` and `/proc`.
    pub fn new() -> Self {
        Self::at("/sys/fs/cgroup".into(), "/proc".into())
    }

    fn at(cgroups: PathBuf, proc: PathBuf) -> Self {
        Self {
            cgroups,
            proc,
            vms: BTreeMap::new(),
        }
    }

    /// Adds a VM, whose unit need not exist yet.
    ///
    /// `cgroup` is the unit's `ControlGroup` property, for example
    /// `/system.slice/vm-a.service`. Only units in `/system.slice` are accepted, because
    /// users control those in `/user.slice`. `binary` is the file that the unit executes
    /// as QEMU, and `launcher` the program that starts it and stays in the unit.
    pub fn watch(
        mut self,
        vm_id: u64,
        cgroup: &str,
        binary: &Path,
        launcher: &Path,
    ) -> Result<Self, CgroupMonitorError> {
        if !is_unit_cgroup(cgroup) {
            return Err(CgroupMonitorError::UnsafeCgroup(cgroup.to_owned()));
        }
        let identify = |path: &Path| {
            elf_file(path).ok_or_else(|| CgroupMonitorError::UnsafeBinary(path.to_owned()))
        };
        let original = identify(binary)?;
        let launcher_file = identify(launcher)?;
        if launcher_file == original {
            return Err(CgroupMonitorError::UnsafeBinary(launcher.to_owned()));
        }
        if self.vms.contains_key(&vm_id) || self.vms.values().any(|vm| vm.cgroup == cgroup) {
            return Err(CgroupMonitorError::AlreadyWatched {
                vm_id,
                cgroup: cgroup.to_owned(),
            });
        }
        self.vms.insert(
            vm_id,
            Watched {
                cgroup: cgroup.to_owned(),
                binary: binary.to_owned(),
                original,
                launcher: launcher.to_owned(),
                launcher_file,
            },
        );
        Ok(self)
    }

    /// Returns `None` if anything could not be read reliably.
    fn observe(&self, vm: &Watched) -> Option<VmEvidence> {
        // Otherwise the PIDs of the cgroup would name other processes in `/proc`.
        let own_pid = fs::read_link(self.proc.join("self")).ok()?;
        if own_pid.to_str()? != std::process::id().to_string() {
            return None;
        }
        let unit = Directory::open(&self.cgroups.join(vm.cgroup.strip_prefix('/')?))?;
        let members = unit.members()?;
        // These stay open, so that the second look is at the same processes.
        let mut launcher = Vec::new();
        for id in &members {
            let process = Directory::open(&self.proc.join(id.to_string()));
            match process.as_ref().and_then(|process| program(process, vm)) {
                Some(Program::Qemu) => return Some(VmEvidence::Running),
                Some(Program::Launcher) => launcher.extend(process),
                None => {}
            }
        }
        // A member that joined meanwhile was not checked, and those of a child cgroup
        // are not listed. A second launcher process may be about to execute QEMU.
        let only_launcher = launcher.len() == members.len()
            && !unit.has_child()?
            && unit.members()?.is_subset(&members)
            && unit.processes()?.len() <= 1;
        if !only_launcher {
            return None;
        }
        // It may have executed another program since the first look.
        for process in &launcher {
            if program(process, vm)? == Program::Qemu {
                return Some(VmEvidence::Running);
            }
        }
        Some(VmEvidence::Exited)
    }
}

/// Returns `None` if the process is gone, is not in the cgroup, or is neither program.
fn program(process: &Directory, vm: &Watched) -> Option<Program> {
    if cgroup_of(&process.read("cgroup")?)? != vm.cgroup {
        return None;
    }
    let executable = fs::read_link(process.path("exe")).ok()?;
    let mut deleted = OsString::from(&vm.binary);
    deleted.push(DELETED);
    if executable == vm.binary || executable.as_os_str() == deleted {
        return Some(Program::Qemu);
    }
    let running = file_id(&process.path("exe"))?;
    if running == vm.original || Some(running) == file_id(&vm.binary) {
        return Some(Program::Qemu);
    }
    (executable == vm.launcher && running == vm.launcher_file).then_some(Program::Launcher)
}

impl VmMonitor for CgroupVmMonitor {
    fn evidence(&mut self, vm_id: u64) -> VmEvidence {
        self.vms
            .get(&vm_id)
            .and_then(|vm| self.observe(vm))
            .unwrap_or(VmEvidence::Unknown)
    }
}

/// An opened directory, whose files are reached without resolving its path again.
struct Directory(File);

impl Directory {
    /// Refuses a path that leads elsewhere through a symlink.
    fn open(path: &Path) -> Option<Self> {
        let directory = Self(File::open(path).ok()?);
        (fs::read_link(directory.path("")).ok()? == path).then_some(directory)
    }

    fn path(&self, name: &str) -> PathBuf {
        let directory = format!("/proc/self/fd/{}", self.0.as_raw_fd());
        if name.is_empty() {
            directory.into()
        } else {
            Path::new(&directory).join(name)
        }
    }

    fn read(&self, name: &str) -> Option<String> {
        fs::read_to_string(self.path(name)).ok()
    }

    /// IDs of all processes and threads of a cgroup.
    ///
    /// `cgroup.procs` may omit a process whose main thread has ended while its last
    /// thread still closes files. `cgroup.threads` lists each remaining thread.
    fn members(&self) -> Option<BTreeSet<u32>> {
        let mut members = self.processes()?;
        members.extend(parse_ids(&self.read("cgroup.threads")?)?);
        Some(members)
    }

    fn processes(&self) -> Option<BTreeSet<u32>> {
        parse_ids(&self.read("cgroup.procs")?)
    }

    fn has_child(&self) -> Option<bool> {
        for entry in fs::read_dir(self.path("")).ok()? {
            if entry.ok()?.file_type().ok()?.is_dir() {
                return Some(true);
            }
        }
        Some(false)
    }
}

/// The kernel writes one ID per line, and 0 for a process that has none here.
fn parse_ids(text: &str) -> Option<BTreeSet<u32>> {
    if !text.is_empty() && !text.ends_with('\n') {
        return None;
    }
    text.lines()
        .map(|line| {
            let digits = line.bytes().all(|byte| byte.is_ascii_digit());
            line.parse().ok().filter(|id| digits && *id != 0)
        })
        .collect()
}

/// The version 2 cgroup in `/proc/<pid>/cgroup`.
fn cgroup_of(text: &str) -> Option<&str> {
    let mut paths = text
        .strip_suffix('\n')?
        .lines()
        .filter_map(|line| line.strip_prefix("0::"));
    let path = paths.next()?;
    paths.next().is_none().then_some(path)
}

/// Accepts only a service or scope in `/system.slice` or in slices below it.
///
/// Anything below a service or scope may have been delegated to its user.
fn is_unit_cgroup(cgroup: &str) -> bool {
    let is_name = |name: &str| {
        !name.starts_with('.')
            && name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b":-_.\\@".contains(&byte))
    };
    let Some(path) = cgroup.strip_prefix("/system.slice/") else {
        return false;
    };
    let (slices, unit) = path
        .rsplit_once('/')
        .map_or((None, path), |(slices, unit)| (Some(slices), unit));
    let is_slice = |name: &str| is_name(name) && name.ends_with(".slice");
    is_name(unit)
        && (unit.ends_with(".service") || unit.ends_with(".scope"))
        && slices.is_none_or(|slices| slices.split('/').all(is_slice))
}

/// Identifies the binary if `/proc/<pid>/exe` would show this very path for it.
///
/// A script is refused, because its processes run the interpreter instead.
fn elf_file(binary: &Path) -> Option<FileId> {
    if fs::canonicalize(binary).ok()?.as_os_str() != binary.as_os_str() || !binary.is_file() {
        return None;
    }
    let mut magic = [0; 4];
    File::open(binary).ok()?.read_exact(&mut magic).ok()?;
    (magic == *b"\x7fELF").then(|| file_id(binary))?
}

fn file_id(path: &Path) -> Option<FileId> {
    let metadata = fs::metadata(path).ok()?;
    Some((metadata.dev(), metadata.ino()))
}

#[cfg(test)]
mod tests {
    use std::{
        fs,
        os::unix::fs::{symlink, PermissionsExt},
        process::{Command, Stdio},
        thread,
        time::{Duration, Instant},
    };

    use super::*;

    const VM: u64 = 7;
    const UNIT: &str = "/system.slice/vm-a.service";
    const QEMU: u32 = 4242;
    const LAUNCHER: u32 = 4100;

    /// A fake cgroup hierarchy and `/proc`, with a QEMU binary and a launcher binary.
    struct Host {
        root: PathBuf,
    }

    impl Host {
        fn new(name: &str) -> Self {
            let root = std::env::temp_dir()
                .canonicalize()
                .unwrap()
                .join(format!("fole-cgroup-monitor-{}-{name}", std::process::id()));
            let _ = fs::remove_dir_all(&root);
            fs::create_dir_all(root.join("proc")).unwrap();
            symlink(std::process::id().to_string(), root.join("proc/self")).unwrap();
            let host = Self { root };
            fs::write(host.path("qemu"), b"\x7fELF qemu").unwrap();
            fs::write(host.path("launcher"), b"\x7fELF launcher").unwrap();
            fs::create_dir_all(host.unit()).unwrap();
            host.list(&[]);
            host
        }

        fn path(&self, name: &str) -> PathBuf {
            self.root.join(name)
        }

        fn unit(&self) -> PathBuf {
            self.path("cgroup").join(&UNIT[1..])
        }

        fn list(&self, pids: &[u32]) {
            let text: String = pids.iter().map(|pid| format!("{pid}\n")).collect();
            fs::write(self.unit().join("cgroup.procs"), &text).unwrap();
            fs::write(self.unit().join("cgroup.threads"), &text).unwrap();
        }

        fn process(&self, pid: u32, cgroup: &str, exe: &Path) -> PathBuf {
            let entry = self.path("proc").join(pid.to_string());
            let _ = fs::remove_dir_all(&entry);
            fs::create_dir(&entry).unwrap();
            fs::write(entry.join("cgroup"), format!("0::{cgroup}\n")).unwrap();
            symlink(exe, entry.join("exe")).unwrap();
            entry
        }

        /// A launcher in the unit, which is what keeps the cgroup after QEMU exited.
        fn with_launcher(name: &str) -> Self {
            let host = Self::new(name);
            host.process(LAUNCHER, UNIT, &host.path("launcher"));
            host.list(&[LAUNCHER]);
            host
        }

        fn with_qemu(name: &str) -> Self {
            let host = Self::with_launcher(name);
            host.process(QEMU, UNIT, &host.path("qemu"));
            host.list(&[LAUNCHER, QEMU]);
            host
        }

        fn unwatched(&self) -> CgroupVmMonitor {
            CgroupVmMonitor::at(self.path("cgroup"), self.path("proc"))
        }

        fn monitor(&self) -> CgroupVmMonitor {
            self.unwatched()
                .watch(VM, UNIT, &self.path("qemu"), &self.path("launcher"))
                .unwrap()
        }

        fn watch(
            &self,
            cgroup: &str,
            binary: &str,
            launcher: &str,
        ) -> Result<CgroupVmMonitor, CgroupMonitorError> {
            self.unwatched()
                .watch(VM, cgroup, &self.path(binary), &self.path(launcher))
        }

        fn evidence(&self) -> VmEvidence {
            self.monitor().evidence(VM)
        }

        /// Changes the host at the moment the monitor reads `file`, which then
        /// returns `content`.
        fn evidence_while(
            &self,
            file: &Path,
            content: &str,
            change: impl FnOnce() + Send,
        ) -> VmEvidence {
            let mut monitor = self.monitor();
            fs::remove_file(file).unwrap();
            assert!(Command::new("mkfifo").arg(file).status().unwrap().success());
            thread::scope(|scope| {
                scope.spawn(|| {
                    // Opening a FIFO for writing waits until the monitor opened it.
                    let mut fifo = fs::OpenOptions::new().write(true).open(file).unwrap();
                    change();
                    std::io::Write::write_all(&mut fifo, content.as_bytes()).unwrap();
                });
                monitor.evidence(VM)
            })
        }
    }

    impl Drop for Host {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    #[test]
    fn a_qemu_process_in_the_cgroup_is_running() {
        assert_eq!(Host::with_qemu("live").evidence(), VmEvidence::Running);
    }

    #[test]
    fn qemu_is_exited_when_only_the_launcher_or_nothing_is_left() {
        let host = Host::with_launcher("absent");
        assert_eq!(host.evidence(), VmEvidence::Exited);
        host.list(&[]);
        assert_eq!(host.evidence(), VmEvidence::Exited, "empty cgroup");
    }

    /// `Exited` describes this moment only. It says nothing about a later start.
    #[test]
    fn a_vm_that_has_not_started_yet_looks_exited_until_it_starts() {
        let host = Host::with_launcher("not-started");
        let mut monitor = host.monitor();
        assert_eq!(monitor.evidence(VM), VmEvidence::Exited);
        host.process(QEMU, UNIT, &host.path("qemu"));
        host.list(&[LAUNCHER, QEMU]);
        assert_eq!(monitor.evidence(VM), VmEvidence::Running);
    }

    #[test]
    fn each_vm_is_observed_in_its_own_cgroup() {
        let host = Host::with_qemu("two-vms");
        let other = "/system.slice/vm-b.service";
        let directory = host.path("cgroup").join(&other[1..]);
        fs::create_dir(&directory).unwrap();
        fs::write(directory.join("cgroup.procs"), "").unwrap();
        fs::write(directory.join("cgroup.threads"), "").unwrap();
        let mut monitor = host
            .monitor()
            .watch(VM + 1, other, &host.path("qemu"), &host.path("launcher"))
            .unwrap();
        assert_eq!(monitor.evidence(VM), VmEvidence::Running);
        assert_eq!(monitor.evidence(VM + 1), VmEvidence::Exited);
        assert_eq!(monitor.evidence(VM + 2), VmEvidence::Unknown, "unwatched");
    }

    #[test]
    fn a_listed_pid_that_belongs_to_another_cgroup_proves_nothing() {
        let host = Host::with_qemu("reused");
        for exe in ["qemu", "launcher"] {
            host.process(QEMU, "/system.slice/vm-b.service", &host.path(exe));
            assert_eq!(host.evidence(), VmEvidence::Unknown, "{exe}");
        }
        // The next listing no longer has the PID, although another VM uses it.
        host.list(&[LAUNCHER]);
        assert_eq!(host.evidence(), VmEvidence::Exited);
    }

    #[test]
    fn a_missing_cgroup_or_process_is_unknown() {
        let host = Host::with_launcher("missing");
        host.list(&[LAUNCHER, QEMU]);
        assert_eq!(host.evidence(), VmEvidence::Unknown, "process");
        for file in ["cgroup.threads", "cgroup.procs"] {
            host.list(&[]);
            fs::remove_file(host.unit().join(file)).unwrap();
            assert_eq!(host.evidence(), VmEvidence::Unknown, "{file}");
        }
        fs::remove_dir_all(host.unit()).unwrap();
        assert_eq!(host.evidence(), VmEvidence::Unknown, "cgroup");
    }

    #[test]
    fn an_unreadable_process_is_unknown_but_does_not_hide_a_live_one() {
        let host = Host::with_launcher("unreadable");
        let entry = host.process(LAUNCHER, UNIT, &host.path("launcher"));
        fs::remove_file(entry.join("exe")).unwrap();
        assert_eq!(host.evidence(), VmEvidence::Unknown, "no executable");
        host.process(QEMU, UNIT, &host.path("qemu"));
        host.list(&[LAUNCHER, QEMU]);
        assert_eq!(host.evidence(), VmEvidence::Running);
    }

    #[test]
    fn denied_access_is_unknown() {
        if nix::unistd::geteuid().is_root() {
            return; // Root is not denied anything.
        }
        let host = Host::with_launcher("denied");
        for path in [
            host.path("proc").join(LAUNCHER.to_string()),
            host.unit().join("cgroup.procs"),
            host.unit().join("cgroup.threads"),
            host.unit(),
        ] {
            let mode = fs::metadata(&path).unwrap().permissions();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o000)).unwrap();
            let evidence = host.evidence();
            fs::set_permissions(&path, mode).unwrap();
            assert_eq!(evidence, VmEvidence::Unknown, "{}", path.display());
        }
        assert_eq!(host.evidence(), VmEvidence::Exited, "access restored");
    }

    #[test]
    fn a_malformed_member_list_is_unknown() {
        let host = Host::with_launcher("bad-list");
        for file in ["cgroup.procs", "cgroup.threads"] {
            // The kernel lists a process of an invisible PID namespace as 0.
            for text in ["0\n", "4100", "+4100\n", "4100\n\n", "x\n", "4294967296\n"] {
                host.list(&[LAUNCHER]);
                fs::write(host.unit().join(file), text).unwrap();
                assert_eq!(host.evidence(), VmEvidence::Unknown, "{file}: {text:?}");
            }
        }
    }

    #[test]
    fn a_malformed_process_cgroup_is_unknown() {
        let host = Host::with_launcher("bad-cgroup");
        let file = host.path("proc").join(format!("{LAUNCHER}/cgroup"));
        for text in [
            String::new(),
            format!("0::{UNIT}"),
            format!("1:cpu:{UNIT}\n"),
            format!("0::{UNIT}\n0::{UNIT}\n"),
            format!("0::{UNIT} (deleted)\n"),
            format!("0::{UNIT}/child\n"),
        ] {
            fs::write(&file, &text).unwrap();
            assert_eq!(host.evidence(), VmEvidence::Unknown, "{text:?}");
        }
        fs::write(&file, format!("1:name=systemd:/x\n0::{UNIT}\n")).unwrap();
        assert_eq!(host.evidence(), VmEvidence::Exited, "hybrid hierarchy");
    }

    #[test]
    fn a_process_seen_only_through_its_threads_is_not_missed() {
        let host = Host::with_qemu("threads");
        fs::write(host.unit().join("cgroup.procs"), format!("{LAUNCHER}\n")).unwrap();
        assert_eq!(host.evidence(), VmEvidence::Running);
    }

    #[test]
    fn a_child_cgroup_is_unknown() {
        let host = Host::with_launcher("child");
        fs::create_dir(host.unit().join("payload")).unwrap();
        assert_eq!(host.evidence(), VmEvidence::Unknown);
    }

    #[test]
    fn a_cgroup_behind_a_symlink_is_unknown() {
        let host = Host::with_launcher("symlink");
        let moved = host.path("cgroup/system.slice/moved");
        fs::rename(host.unit(), &moved).unwrap();
        symlink(&moved, host.unit()).unwrap();
        assert_eq!(host.evidence(), VmEvidence::Unknown);
    }

    #[test]
    fn proc_of_another_pid_namespace_is_unknown() {
        let host = Host::with_launcher("pid-namespace");
        let link = host.path("proc/self");
        fs::remove_file(&link).unwrap();
        symlink("1", &link).unwrap();
        assert_eq!(host.evidence(), VmEvidence::Unknown);
    }

    #[test]
    fn qemu_is_recognized_after_its_binary_was_upgraded() {
        let host = Host::with_qemu("upgraded");
        let mut deleted = host.path("qemu").into_os_string();
        deleted.push(" (deleted)");
        host.process(QEMU, UNIT, Path::new(&deleted));
        assert_eq!(host.evidence(), VmEvidence::Running);
    }

    #[test]
    fn qemu_is_recognized_under_another_name() {
        let host = Host::with_qemu("renamed");
        fs::hard_link(host.path("qemu"), host.path("alias")).unwrap();
        host.process(QEMU, UNIT, &host.path("alias"));
        assert_eq!(host.evidence(), VmEvidence::Running, "hard link");

        let mut monitor = host.monitor();
        fs::remove_file(host.path("qemu")).unwrap();
        assert_eq!(monitor.evidence(VM), VmEvidence::Running, "moved away");
        fs::write(host.path("qemu"), b"\x7fELF new").unwrap();
        assert_eq!(monitor.evidence(VM), VmEvidence::Running, "replaced");
    }

    #[test]
    fn an_executable_that_cannot_be_told_apart_from_qemu_is_unknown() {
        let host = Host::with_launcher("ambiguous");
        let deleted = host.path("other (deleted)");
        fs::write(&deleted, "").unwrap();
        host.process(LAUNCHER, UNIT, &deleted);
        assert_eq!(host.evidence(), VmEvidence::Unknown, "deleted executable");
    }

    /// The confirmed defect: a restarted broker only knows the new file.
    #[test]
    fn an_old_qemu_moved_aside_is_not_exited_after_a_broker_restart() {
        let host = Host::with_qemu("moved-aside");
        fs::rename(host.path("qemu"), host.path("qemu.old")).unwrap();
        fs::write(host.path("qemu"), b"\x7fELF new").unwrap();
        host.process(QEMU, UNIT, &host.path("qemu.old"));
        assert_eq!(host.evidence(), VmEvidence::Unknown, "with launcher");
        host.list(&[QEMU]);
        assert_eq!(host.evidence(), VmEvidence::Unknown, "alone");

        // The new QEMU is still recognized next to it.
        host.process(QEMU + 1, UNIT, &host.path("qemu"));
        host.list(&[QEMU, QEMU + 1]);
        assert_eq!(host.evidence(), VmEvidence::Running, "new QEMU");
    }

    #[test]
    fn an_unexpected_process_in_the_cgroup_is_unknown() {
        let host = Host::with_launcher("unexpected");
        fs::write(host.path("helper"), b"\x7fELF helper").unwrap();
        host.process(QEMU, UNIT, &host.path("helper"));
        host.list(&[LAUNCHER, QEMU]);
        assert_eq!(host.evidence(), VmEvidence::Unknown, "with launcher");
        host.list(&[QEMU]);
        assert_eq!(host.evidence(), VmEvidence::Unknown, "alone");
    }

    /// Both the path and the file must match, so any doubt about it counts against it.
    #[test]
    fn a_launcher_that_was_replaced_moved_or_deleted_is_unknown() {
        let host = Host::with_launcher("launcher-changed");
        let mut deleted = host.path("launcher").into_os_string();
        deleted.push(" (deleted)");
        host.process(LAUNCHER, UNIT, Path::new(&deleted));
        assert_eq!(host.evidence(), VmEvidence::Unknown, "deleted");

        fs::hard_link(host.path("launcher"), host.path("alias")).unwrap();
        host.process(LAUNCHER, UNIT, &host.path("alias"));
        assert_eq!(host.evidence(), VmEvidence::Unknown, "other path");

        host.process(LAUNCHER, UNIT, &host.path("launcher"));
        let mut monitor = host.monitor();
        fs::remove_file(host.path("launcher")).unwrap();
        fs::write(host.path("launcher"), b"\x7fELF new").unwrap();
        assert_eq!(monitor.evidence(VM), VmEvidence::Unknown, "other file");
    }

    /// The second one may be about to execute QEMU, with descriptors already inherited.
    #[test]
    fn a_forked_launcher_is_unknown() {
        let host = Host::with_launcher("forked");
        host.process(QEMU, UNIT, &host.path("launcher"));
        host.list(&[LAUNCHER, QEMU]);
        assert_eq!(host.evidence(), VmEvidence::Unknown);
        // The same IDs as threads of one launcher.
        fs::write(host.unit().join("cgroup.procs"), format!("{LAUNCHER}\n")).unwrap();
        assert_eq!(host.evidence(), VmEvidence::Exited);
    }

    #[test]
    fn a_launcher_that_executes_qemu_during_the_observation_is_not_exited() {
        let host = Host::with_launcher("race-exec");
        let mut monitor = host.monitor();
        let list = host.unit().join("cgroup.threads");
        let make_fifo = || {
            fs::remove_file(&list).unwrap();
            assert!(Command::new("mkfifo")
                .arg(&list)
                .status()
                .unwrap()
                .success());
        };
        let open = || fs::OpenOptions::new().write(true).open(&list).unwrap();
        let ids = format!("{LAUNCHER}\n");
        make_fifo();
        let evidence = thread::scope(|scope| {
            scope.spawn(|| {
                let mut first = open();
                make_fifo();
                std::io::Write::write_all(&mut first, ids.as_bytes()).unwrap();
                drop(first);
                // The second listing comes after the launcher was recognized.
                let mut second = open();
                let exe = host.path("proc").join(format!("{LAUNCHER}/exe"));
                fs::remove_file(&exe).unwrap();
                symlink(host.path("qemu"), &exe).unwrap();
                std::io::Write::write_all(&mut second, ids.as_bytes()).unwrap();
            });
            monitor.evidence(VM)
        });
        assert_eq!(evidence, VmEvidence::Running);
    }

    /// Several VMs may run the same QEMU, so one elsewhere says nothing about this VM.
    #[test]
    fn a_qemu_outside_the_cgroup_is_not_attributed_to_the_vm() {
        let host = Host::with_launcher("outside");
        host.process(QEMU, "/system.slice/vm-b.service", &host.path("qemu"));
        assert_eq!(host.evidence(), VmEvidence::Exited, "not listed");
        host.list(&[LAUNCHER, QEMU]);
        assert_eq!(host.evidence(), VmEvidence::Unknown, "listed");
    }

    #[test]
    fn a_process_that_exits_during_the_observation_is_unknown() {
        let host = Host::with_qemu("race-exit");
        let entry = host.path("proc").join(QEMU.to_string());
        let evidence = host.evidence_while(&entry.join("cgroup"), &format!("0::{UNIT}\n"), || {
            fs::remove_file(entry.join("exe")).unwrap();
            host.list(&[LAUNCHER]);
        });
        assert_eq!(evidence, VmEvidence::Unknown);
        assert_eq!(host.evidence(), VmEvidence::Exited, "next observation");
    }

    #[test]
    fn a_pid_reused_during_the_observation_is_not_mistaken_for_the_first_process() {
        let host = Host::with_launcher("race-reuse");
        host.process(QEMU, UNIT, &host.path("launcher"));
        host.list(&[LAUNCHER, QEMU]);
        let entry = host.path("proc").join(QEMU.to_string());
        let evidence = host.evidence_while(&entry.join("cgroup"), &format!("0::{UNIT}\n"), || {
            // The first process leaves nothing behind, and another VM gets its PID.
            fs::remove_file(entry.join("exe")).unwrap();
            fs::rename(&entry, host.path("gone")).unwrap();
            host.process(QEMU, "/system.slice/vm-b.service", &host.path("qemu"));
        });
        assert_eq!(evidence, VmEvidence::Unknown);
    }

    #[test]
    fn a_process_that_joins_during_the_observation_is_unknown() {
        let host = Host::with_launcher("race-join");
        let entry = host.path("proc").join(LAUNCHER.to_string());
        let evidence = host.evidence_while(&entry.join("cgroup"), &format!("0::{UNIT}\n"), || {
            host.process(QEMU, UNIT, &host.path("qemu"));
            host.list(&[LAUNCHER, QEMU]);
        });
        assert_eq!(evidence, VmEvidence::Unknown);
    }

    #[test]
    fn a_cgroup_replaced_during_the_observation_is_unknown() {
        let host = Host::with_launcher("race-restart");
        let entry = host.path("proc").join(LAUNCHER.to_string());
        let evidence = host.evidence_while(&entry.join("cgroup"), &format!("0::{UNIT}\n"), || {
            // The kernel empties a removed cgroup; a restarted unit gets a new one.
            fs::remove_dir_all(host.unit()).unwrap();
            fs::create_dir(host.unit()).unwrap();
            host.list(&[LAUNCHER]);
        });
        assert_eq!(evidence, VmEvidence::Unknown);
    }

    #[test]
    fn unsafe_cgroup_paths_are_refused() {
        let host = Host::new("unsafe-cgroup");
        for cgroup in [
            "",
            "/",
            "vm-a.service",
            "/system.slice",
            "/system.slice/vm-a.service/",
            "/system.slice//vm-a.service",
            "/system.slice/./vm-a.service",
            "/system.slice/../vm-a.service",
            "/system.slice/vm-a.service/..",
            "/system.slice/vm-a.service/payload",
            "/system.slice/.service",
            "/system.slice/vm a.service",
            "/system.slice/vm-a\n.service",
            "/system.slice/vm-\0.service",
            "/system.slice/vm-é.service",
            // Users control these, or can be given control of them.
            "/user.slice/user-1000.slice/user@1000.service/app.slice/vm-a.service",
            "/user.slice/user-1000.slice/session-1.scope",
            "/system.slice/delegated.service/vm-a.service",
            "/system.slice/delegated.scope/a.slice/vm-a.scope",
            "/machine.slice/vm-a.scope",
            "/vm-a.service",
            "/init.scope",
            "/system.slice.d/vm-a.service",
        ] {
            let result = host.watch(cgroup, "qemu", "launcher");
            assert!(
                matches!(&result, Err(CgroupMonitorError::UnsafeCgroup(path)) if path == cgroup),
                "{cgroup:?}"
            );
        }
        for cgroup in [
            "/system.slice/system-vm.slice/vm@a\\x2db.service",
            "/system.slice/vm_a:1.scope",
        ] {
            let result = host.watch(cgroup, "qemu", "launcher");
            assert!(result.is_ok(), "{cgroup:?}");
        }
    }

    #[test]
    fn a_binary_that_proc_would_not_name_is_refused() {
        let host = Host::new("unsafe-binary");
        symlink(host.path("qemu"), host.path("link")).unwrap();
        fs::write(host.path("script"), "#!/bin/sh\nexec qemu\n").unwrap();
        for binary in [
            PathBuf::from("qemu"),
            host.path("missing"),
            host.path("link"),
            host.path("proc/../qemu"),
            host.path("script"),
            host.path("proc"),
        ] {
            for (qemu, launcher) in [
                (&binary, &host.path("launcher")),
                (&host.path("qemu"), &binary),
            ] {
                let result = host.unwatched().watch(VM, UNIT, qemu, launcher);
                assert!(
                    matches!(&result, Err(CgroupMonitorError::UnsafeBinary(path)) if *path == binary),
                    "{} {}",
                    qemu.display(),
                    launcher.display()
                );
            }
        }
    }

    #[test]
    fn a_launcher_that_is_the_qemu_file_is_refused() {
        let host = Host::new("same-file");
        fs::hard_link(host.path("qemu"), host.path("alias")).unwrap();
        for launcher in ["qemu", "alias"] {
            let result = host.watch(UNIT, "qemu", launcher);
            assert!(
                matches!(&result, Err(CgroupMonitorError::UnsafeBinary(path)) if *path == host.path(launcher)),
                "{launcher}"
            );
        }
    }

    #[test]
    fn a_vm_and_a_cgroup_are_watched_once() {
        let host = Host::new("twice");
        for (vm_id, cgroup) in [(VM, "/system.slice/vm-b.service"), (VM + 1, UNIT)] {
            let result =
                host.monitor()
                    .watch(vm_id, cgroup, &host.path("qemu"), &host.path("launcher"));
            assert!(
                matches!(result, Err(CgroupMonitorError::AlreadyWatched { .. })),
                "{vm_id} {cgroup}"
            );
        }
    }

    /// Needs a unit that holds nothing but this test process, which acts as the launcher:
    ///
    /// ```sh
    /// systemd-run --user --scope target/debug/deps/fole-<hash> --ignored real_cgroup
    /// ```
    #[test]
    #[ignore = "must run in its own systemd unit"]
    fn processes_in_a_real_cgroup_are_followed_until_they_exit() {
        let host = Host::new("real");
        let sleep = Path::new("/usr/bin/sleep").canonicalize().unwrap();
        let binary = host.path("qemu");
        fs::copy(&sleep, &binary).unwrap();
        fs::copy(&sleep, host.path("helper")).unwrap();
        let own = fs::read_to_string("/proc/self/cgroup").unwrap();
        let cgroup = own.trim_end().strip_prefix("0::").unwrap();
        let launcher = std::env::current_exe().unwrap();
        // `watch` would refuse the user scope, which needs no root.
        let monitor = || {
            let mut monitor = CgroupVmMonitor::new()
                .watch(VM, UNIT, &binary, &launcher)
                .unwrap();
            monitor.vms.get_mut(&VM).unwrap().cgroup = cgroup.to_owned();
            monitor
        };
        // Threads of the test harness may come and go.
        let settles_on = |expected: VmEvidence| {
            let deadline = Instant::now() + Duration::from_secs(5);
            while monitor().evidence(VM) != expected {
                assert!(Instant::now() < deadline, "never {expected:?}");
                thread::sleep(Duration::from_millis(10));
            }
        };
        let start = |file: &Path| {
            Command::new(file)
                .arg("30")
                .stdout(Stdio::null())
                .spawn()
                .unwrap()
        };
        settles_on(VmEvidence::Exited);

        let mut helper = start(&host.path("helper"));
        let unexpected = monitor().evidence(VM);
        helper.kill().unwrap();
        helper.wait().unwrap();
        assert_eq!(unexpected, VmEvidence::Unknown);
        settles_on(VmEvidence::Exited);

        let mut qemu = start(&binary);
        let mut before = monitor();
        let running = before.evidence(VM);
        fs::rename(&binary, host.path("qemu.old")).unwrap();
        fs::copy(&sleep, &binary).unwrap();
        let moved = before.evidence(VM);
        let restarted = monitor().evidence(VM);
        qemu.kill().unwrap();
        qemu.wait().unwrap();
        assert_eq!(running, VmEvidence::Running);
        assert_eq!(moved, VmEvidence::Running);
        assert_eq!(restarted, VmEvidence::Unknown);
        settles_on(VmEvidence::Exited);
    }
}
