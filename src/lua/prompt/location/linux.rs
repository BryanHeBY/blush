//! Resolves Linux mount points and recognizes network filesystems and USB devices.

use std::{
    ffi::OsStr,
    fs,
    os::unix::ffi::OsStrExt as _,
    path::{Path, PathBuf},
};

use super::{Volume, VolumeKind};

struct Mount<'a> {
    id: u32,
    parent: u32,
    device: (u32, u32),
    path: PathBuf,
    filesystem: &'a str,
}

pub(super) fn volume(cwd: &Path) -> Volume {
    let Ok(mountinfo) = fs::read("/proc/self/mountinfo") else {
        return Volume::default();
    };
    classify(cwd, &mountinfo, Path::new("/sys"))
}

fn classify(cwd: &Path, mountinfo: &[u8], sysfs: &Path) -> Volume {
    let mounts: Vec<_> = mountinfo
        .split(|byte| *byte == b'\n')
        .filter_map(parse)
        .collect();
    let Some(mount) = visible_mount(cwd, &mounts) else {
        return Volume::default();
    };
    let kind = match mount.filesystem {
        "nfs" | "nfs4" => VolumeKind::Nfs,
        "cifs" | "smb3" | "smbfs" => VolumeKind::Smb,
        "fuse.sshfs" | "sshfs" => VolumeKind::Sshfs,
        _ if connected_by_usb(sysfs, mount.device) => VolumeKind::Usb,
        "fuse" | "fuseblk" | "autofs" => VolumeKind::Unknown,
        filesystem if filesystem.starts_with("fuse.") => VolumeKind::Unknown,
        _ => VolumeKind::Local,
    };
    Volume {
        kind,
        mount_point: Some(mount.path.clone()),
        filesystem: Some(mount.filesystem.into()),
    }
}

fn parse(line: &[u8]) -> Option<Mount<'_>> {
    let mut fields = line.split(|byte| *byte == b' ');
    let id = number(fields.next()?)?;
    let parent = number(fields.next()?)?;
    let device = std::str::from_utf8(fields.next()?).ok()?.split_once(':')?;
    let device = (device.0.parse().ok()?, device.1.parse().ok()?);
    let path = decode_path(fields.nth(1)?);
    fields.find(|field| *field == b"-")?;
    let filesystem = std::str::from_utf8(fields.next()?).ok()?;
    Some(Mount {
        id,
        parent,
        device,
        path,
        filesystem,
    })
}

fn number(field: &[u8]) -> Option<u32> {
    std::str::from_utf8(field).ok()?.parse().ok()
}

fn decode_path(mut field: &[u8]) -> PathBuf {
    let mut decoded = Vec::with_capacity(field.len());
    while let Some((&byte, rest)) = field.split_first() {
        let escaped = match field.get(..4) {
            Some(b"\\040") => b' ',
            Some(b"\\011") => b'\t',
            Some(b"\\012") => b'\n',
            Some(b"\\134") => b'\\',
            _ => {
                decoded.push(byte);
                field = rest;
                continue;
            }
        };
        decoded.push(escaped);
        field = &field[4..];
    }
    PathBuf::from(OsStr::from_bytes(&decoded))
}

fn visible_mount<'a>(cwd: &Path, mounts: &'a [Mount<'a>]) -> Option<&'a Mount<'a>> {
    let root = Path::new("/");
    if !cwd.starts_with(root) {
        return None;
    }
    let mut current = mounts.iter().find(|mount| {
        mount.path == root
            && (mount.parent == mount.id || !mounts.iter().any(|parent| parent.id == mount.parent))
    })?;
    // Follow the closest child first. A child at the same path is an overmount
    // and hides lower mounts underneath that part of the tree.
    for _ in 0..mounts.len() {
        let child = mounts
            .iter()
            .filter(|mount| {
                mount.parent == current.id && mount.id != current.id && cwd.starts_with(&mount.path)
            })
            .min_by_key(|mount| mount.path.as_os_str().len());
        match child {
            Some(child) => current = child,
            None => return Some(current),
        }
    }
    None
}

fn connected_by_usb(sysfs: &Path, (major, minor): (u32, u32)) -> bool {
    if major == 0 {
        return false;
    }
    let link = sysfs.join("dev/block").join(format!("{major}:{minor}"));
    let Ok(device) = link.canonicalize() else {
        return false;
    };
    // The subsystem links describe the device bus for a disk or partition.
    device
        .ancestors()
        .take_while(|path| path.starts_with(sysfs))
        .any(|path| {
            path.join("subsystem")
                .read_link()
                .is_ok_and(|subsystem| subsystem.ends_with("usb"))
        })
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::symlink;

    use super::*;

    const MOUNTS: &[u8] = br"13 2 8:1 / / rw - ext4 /dev/sda1 rw
21 13 0:30 / /srv/team\040share rw master:10 - nfs4 server:/team rw
22 21 0:31 / /srv/team\040share/projects rw - cifs //server/projects rw
23 13 0:32 / /mnt/ssh\134share rw - fuse.sshfs dev:/work rw
24 13 8:17 / /media/usb rw - exfat /dev/sdb1 rw
25 13 0:33 / /var/fuse rw - fuse.custom example rw
";

    #[test]
    fn recognizes_network_mounts_and_preserves_path_boundaries() {
        let sysfs = Path::new("/missing");
        let cases = [
            ("/srv/team share/report", VolumeKind::Nfs, "/srv/team share"),
            (
                "/srv/team share/projects/src",
                VolumeKind::Smb,
                "/srv/team share/projects",
            ),
            ("/mnt/ssh\\share/src", VolumeKind::Sshfs, "/mnt/ssh\\share"),
            ("/srv/team shared", VolumeKind::Local, "/"),
            ("/var/fuse/a", VolumeKind::Unknown, "/var/fuse"),
        ];
        for (cwd, kind, mount_point) in cases {
            let volume = classify(Path::new(cwd), MOUNTS, sysfs);
            assert_eq!(volume.kind, kind, "{cwd}");
            assert_eq!(volume.mount_point.as_deref(), Some(Path::new(mount_point)));
        }
    }

    #[test]
    fn classifies_usb_using_the_partition_device_ancestry() -> std::io::Result<()> {
        let sysfs = tempfile::tempdir()?;
        let device = sysfs.path().join("devices/pci0/hub/1-2");
        let partition = device.join("block/sdb/sdb1");
        let block = sysfs.path().join("dev/block");
        fs::create_dir_all(&partition)?;
        fs::create_dir_all(&block)?;
        symlink(&partition, block.join("8:17"))?;
        symlink("../../../../bus/usb", device.join("subsystem"))?;
        let volume = classify(Path::new("/media/usb/src"), MOUNTS, sysfs.path());
        assert_eq!(volume.kind, VolumeKind::Usb);
        Ok(())
    }

    #[test]
    fn an_overmount_hides_nested_mounts_on_the_covered_volume() {
        let mut mounts = MOUNTS.to_vec();
        mounts.extend(b"26 21 0:34 / /srv/team\\040share rw - tmpfs tmpfs rw\n");
        let volume = classify(
            Path::new("/srv/team share/projects/src"),
            &mounts,
            Path::new("/missing"),
        );
        assert_eq!(volume.filesystem.as_deref(), Some("tmpfs"));
    }
}
