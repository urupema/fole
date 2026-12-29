// SPDX-License-Identifier: BSD-3-Clause

//! Parsing of the version 1 inherited disk map.
#![cfg(unix)]

use fole::qemu::{
    parse_inherited_disk_map, QemuConfigError, QemuInheritedDiskMapError as MapError,
};
use fole::storage::StorageAttachmentError;

/// Descriptors that are not open, so text errors must be found without them.
const CLOSED: &str = "2147483646";
const CLOSED_TOO: &str = "2147483647";

fn error(map: &str) -> MapError {
    match parse_inherited_disk_map(map) {
        Err(error) => error,
        Ok(disks) => panic!("{map:?} was accepted as {disks:?}"),
    }
}

#[test]
fn rejects_missing_and_unknown_versions() {
    let entry = format!("{CLOSED}:1:root:boot:RO");
    for map in [
        String::new(),
        "v1".into(),
        "v2".into(),
        entry.clone(),
        format!(";{entry}"),
        format!("1;{entry}"),
        format!("v2;{entry}"),
        format!("v10;{entry}"),
        format!("v01;{entry}"),
        format!("V1;{entry}"),
        format!("v1:{entry}"),
        format!(" v1;{entry}"),
        format!("v1 ;{entry}"),
        format!("\u{feff}v1;{entry}"),
    ] {
        assert_eq!(error(&map), MapError::UnsupportedVersion, "{map:?}");
    }
}

#[test]
fn rejects_entries_without_exactly_five_fields() {
    let good = format!("{CLOSED}:1:root:boot:RO");
    for (map, entry) in [
        ("v1;".to_owned(), 0),
        ("v1;;".into(), 0),
        (format!("v1;;{good}"), 0),
        (format!("v1;{good};"), 1),
        (format!("v1;{good};;{good}"), 1),
        (format!("v1;{CLOSED}:1:root:boot"), 0),
        (format!("v1;{good}:"), 0),
        (format!("v1;{good}:extra"), 0),
        (format!("v1;{CLOSED}:1:ro:ot:boot:RO"), 0),
        (format!("v1;{good},{CLOSED_TOO}:2:data:data:RW"), 0),
        (format!("v1;{good}\n"), usize::MAX),
    ] {
        let expected = if entry == usize::MAX {
            // A trailing newline belongs to the last field.
            MapError::InvalidAccess { entry: 0 }
        } else {
            MapError::MalformedEntry { entry }
        };
        assert_eq!(error(&map), expected, "{map:?}");
    }
}

#[test]
fn rejects_descriptor_numbers_that_are_not_canonical_or_out_of_range() {
    for fd in [
        "",
        "-1",
        "+5",
        " 5",
        "5 ",
        "05",
        "00",
        "0x5",
        "5.0",
        "five",
        "\u{0665}",
        "2147483648",
        "99999999999999999999",
    ] {
        let map = format!("v1;{CLOSED}:1:root:boot:RO;{fd}:2:data:data:RW");
        assert_eq!(error(&map), MapError::InvalidFd { entry: 1 }, "{map:?}");
    }
    for fd in [0, 1, 2] {
        assert_eq!(
            error(&format!("v1;{fd}:1:root:boot:RO")),
            MapError::InvalidDisks(QemuConfigError::InvalidInheritedFd(fd))
        );
    }
    // The largest descriptor number is valid text, so only its state is at fault.
    assert_eq!(
        error("v1;2147483647:1:root:boot:RO"),
        MapError::InvalidDisks(QemuConfigError::InheritedFdNotOpen(i32::MAX))
    );
}

#[test]
fn rejects_volume_ids_that_are_not_canonical_or_out_of_range() {
    for volume in [
        "",
        "-1",
        "+1",
        " 1",
        "1 ",
        "01",
        "00",
        "0x1",
        "one",
        "18446744073709551616",
    ] {
        let map = format!("v1;{CLOSED}:{volume}:root:boot:RO");
        assert_eq!(
            error(&map),
            MapError::InvalidVolumeId { entry: 0 },
            "{map:?}"
        );
    }
}

#[test]
fn rejects_unknown_roles_and_access_modes() {
    for role in ["", "Boot", "BOOT", "root", " boot", "boot ", "data\t"] {
        let map = format!("v1;{CLOSED}:1:root:{role}:RO");
        assert_eq!(error(&map), MapError::InvalidRole { entry: 0 }, "{map:?}");
    }
    for access in ["", "ro", "rw", "R", "WO", "read-only", " RO", "RO ", "RW\n"] {
        let map = format!("v1;{CLOSED}:1:root:boot:{access}");
        assert_eq!(error(&map), MapError::InvalidAccess { entry: 0 }, "{map:?}");
    }
}

#[test]
fn rejects_device_ids_that_are_not_valid_for_qemu() {
    for id in [
        "", " root", "root ", "ro ot", "a,b", "a=b", "a/b", "root\n", "\u{e9}",
    ] {
        assert_eq!(
            error(&format!("v1;{CLOSED}:1:{id}:boot:RO")),
            MapError::InvalidDisks(QemuConfigError::InvalidStorageAttachments(
                StorageAttachmentError::InvalidDeviceId(id.into())
            ))
        );
    }
    // Valid as attachment identities, but QEMU needs a leading letter.
    for id in ["0root", "-root", "_root", ".root"] {
        assert_eq!(
            error(&format!("v1;{CLOSED}:1:{id}:boot:RO")),
            MapError::InvalidDisks(QemuConfigError::InvalidDeviceId(id.into()))
        );
    }
}

#[test]
fn rejects_duplicate_descriptors_and_identities_and_a_second_boot_disk() {
    let second = |entry: &str| error(&format!("v1;{CLOSED}:1:root:boot:RO;{entry}"));
    let storage = |error| MapError::InvalidDisks(QemuConfigError::InvalidStorageAttachments(error));
    assert_eq!(
        second(&format!("{CLOSED}:2:data:data:RW")),
        MapError::InvalidDisks(QemuConfigError::DuplicateInheritedFd(i32::MAX - 1))
    );
    assert_eq!(
        second(&format!("{CLOSED_TOO}:1:data:data:RW")),
        storage(StorageAttachmentError::DuplicateVolume(1))
    );
    assert_eq!(
        second(&format!("{CLOSED_TOO}:2:root:data:RW")),
        storage(StorageAttachmentError::DuplicateDevice("root".into()))
    );
    assert_eq!(
        second(&format!("{CLOSED_TOO}:2:other:boot:RW")),
        storage(StorageAttachmentError::MultipleBootVolumes)
    );
}

#[cfg(target_os = "linux")]
mod linux {
    use std::fs::{File, OpenOptions};
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::OpenOptionsExt;

    use fole::qemu::{verify_inherited_disks, QemuInheritedDiskConfig, QemuInheritedDiskKind};
    use fole::storage::{StorageAccess, StorageRole};

    use super::*;

    /// Opens a new file read-only, write-only, and read-write, then unlinks it.
    fn open_modes(test: &str) -> [File; 3] {
        let path = std::env::temp_dir().join(format!("fole-map-{test}-{}", std::process::id()));
        std::fs::write(&path, [0; 512]).unwrap();
        let files = [
            File::open(&path).unwrap(),
            OpenOptions::new().write(true).open(&path).unwrap(),
            OpenOptions::new()
                .read(true)
                .write(true)
                .open(&path)
                .unwrap(),
        ];
        std::fs::remove_file(path).unwrap();
        files
    }

    #[test]
    fn maps_entries_in_order_with_the_kind_of_the_open_descriptor() {
        let [read_only, _, read_write] = open_modes("order");
        let (ro, rw) = (read_only.as_raw_fd(), read_write.as_raw_fd());
        let expected = [
            QemuInheritedDiskConfig {
                fd: rw,
                volume_id: u64::MAX,
                device_id: "Data_1.x-y".into(),
                role: StorageRole::Data,
                access: StorageAccess::ReadWrite,
                kind: QemuInheritedDiskKind::RegularFile,
            },
            QemuInheritedDiskConfig {
                fd: ro,
                volume_id: 0,
                device_id: "root".into(),
                role: StorageRole::Boot,
                access: StorageAccess::ReadOnly,
                kind: QemuInheritedDiskKind::RegularFile,
            },
        ];
        let data = format!("v1;{rw}:18446744073709551615:Data_1.x-y:data:RW");
        let map = format!("{data};{ro}:0:root:boot:RO");
        assert_eq!(parse_inherited_disk_map(&map).as_deref(), Ok(&expected[..]));
        // A map without a boot disk is valid.
        assert_eq!(
            parse_inherited_disk_map(&data).as_deref(),
            Ok(&expected[..1])
        );
    }

    #[test]
    fn rejects_an_open_descriptor_with_another_access_mode() {
        let [read_only, write_only, read_write] = open_modes("access");
        for (file, access) in [
            (&read_only, "RW"),
            (&read_write, "RO"),
            (&write_only, "RO"),
            (&write_only, "RW"),
        ] {
            let fd = file.as_raw_fd();
            assert_eq!(
                error(&format!("v1;{fd}:1:root:boot:{access}")),
                MapError::InvalidDisks(QemuConfigError::InheritedFdAccessMismatch(fd))
            );
        }
    }

    #[test]
    fn rejects_a_path_only_descriptor_for_either_access_mode() {
        const O_PATH: i32 = 0o10000000;
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(O_PATH)
            .open(std::env::current_exe().unwrap())
            .unwrap();
        let fd = file.as_raw_fd();
        for access in ["RW", "RO"] {
            assert_eq!(
                parse_inherited_disk_map(&format!("v1;{fd}:1:root:boot:{access}")),
                Err(MapError::InvalidDisks(
                    QemuConfigError::InheritedFdAccessMismatch(fd)
                )),
                "{access}"
            );
        }
    }

    #[test]
    fn rejects_descriptors_that_cannot_hold_a_disk() {
        for path in ["/dev/null", "/"] {
            let file = File::open(path).unwrap();
            let fd = file.as_raw_fd();
            assert_eq!(
                error(&format!("v1;{fd}:1:root:boot:RO")),
                MapError::UnsupportedDescriptor(fd),
                "{path}"
            );
        }
    }

    #[test]
    fn leaves_descriptors_unchanged_and_inheritance_to_the_launch_check() {
        let [file, ..] = open_modes("unchanged");
        let fd = file.as_raw_fd();
        let state = || std::fs::read_to_string(format!("/proc/self/fdinfo/{fd}")).unwrap();
        let before = state();
        let disks = parse_inherited_disk_map(&format!("v1;{fd}:1:root:boot:RO")).unwrap();
        assert_eq!(disks.len(), 1);
        assert_eq!(before, state());
        // Rust opens files close-on-exec, which only the launch check refuses.
        assert_eq!(
            verify_inherited_disks(&disks),
            Err(QemuConfigError::InheritedFdNotInheritable(fd))
        );
    }
}
