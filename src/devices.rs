use anyhow::{Context, Result, ensure};
use plugbak::disk::validate_uuid;
use serde::Deserialize;
use std::collections::BTreeMap;
use std::process::Command;

#[derive(Debug)]
pub struct Disk {
    pub uuid: String,
    pub path: String,
    pub label: String,
    pub bytes: u64,
}

pub fn discover() -> Result<Vec<Disk>> {
    // USB bridges can report RM=0, and partitions may lack a transport.
    let output = Command::new("lsblk")
        .args([
            "--json",
            "--list",
            "--bytes",
            "--output",
            "PATH,TYPE,FSTYPE,UUID,LABEL,SIZE,RO,MOUNTPOINTS",
        ])
        .output()
        .context("cannot run lsblk")?;
    ensure!(output.status.success(), "lsblk failed ({})", output.status);
    from_lsblk(&output.stdout)
}

#[derive(Deserialize)]
struct Listing {
    blockdevices: Vec<Row>,
}

#[derive(Deserialize)]
struct Row {
    path: String,
    r#type: String,
    fstype: Option<String>,
    ro: bool,
    mountpoints: Vec<Option<String>>,
    uuid: Option<String>,
    label: Option<String>,
    size: u64,
}

fn system_mount(path: &str) -> bool {
    match path.split('/').nth(1) {
        Some("run") => !path.starts_with("/run/media/"),
        None
        | Some(
            "" | "bin" | "boot" | "dev" | "efi" | "etc" | "home" | "lib" | "lib64" | "opt" | "proc"
            | "root" | "sbin" | "srv" | "sys" | "tmp" | "usr" | "var",
        ) => true,
        _ => false,
    }
}

fn from_lsblk(bytes: &[u8]) -> Result<Vec<Disk>> {
    let listing: Listing = serde_json::from_slice(bytes).context("invalid lsblk JSON")?;
    // Count even excluded rows: a cloned system volume is still ambiguous.
    let mut by_uuid = BTreeMap::new();
    for mut row in listing.blockdevices {
        let Some(mut uuid) = row.uuid.take() else {
            continue;
        };
        uuid.make_ascii_lowercase();
        by_uuid
            .entry(uuid)
            .and_modify(|slot| *slot = None)
            .or_insert(Some(row));
    }
    let mut disks = Vec::new();
    for (uuid, row) in by_uuid {
        let Some(row) = row else { continue };
        if !matches!(row.r#type.as_str(), "disk" | "part")
            || row.fstype.as_deref() != Some("btrfs")
            || row.ro
            || row.size == 0
            || row
                .mountpoints
                .iter()
                .flatten()
                .any(|path| system_mount(path))
            || !row.path.starts_with("/dev/")
            || !row.path.bytes().all(|b| b.is_ascii_graphic())
            || validate_uuid(&uuid).is_err()
        {
            continue;
        }
        let mut label = row.label.unwrap_or_default();
        label.retain(|c| {
            !c.is_control() && !matches!(c, '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
        });
        disks.push(Disk {
            uuid,
            path: row.path,
            label,
            bytes: row.size,
        });
    }
    Ok(disks)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn partition() -> serde_json::Value {
        json!({
            "path": "/dev/sda1", "type": "part", "fstype": "btrfs", "ro": false,
            "uuid": "aaaa1111-1111-1111-1111-111111111111", "label": null,
            "size": 500000000000_u64, "mountpoints": [null]
        })
    }

    #[test]
    fn a_duplicate_uuid_is_ambiguous_even_when_one_copy_is_the_system_volume() {
        let mut root = partition();
        root["path"] = json!("/dev/sdb1");
        root["uuid"] = json!("AAAA1111-1111-1111-1111-111111111111");
        root["mountpoints"] = json!(["/"]);
        let data = json!({"blockdevices": [partition(), root]}).to_string();
        assert!(from_lsblk(data.as_bytes()).unwrap().is_empty());
    }

    #[test]
    fn malformed_reports_are_errors_instead_of_empty_lists() {
        for input in ["{", "{}", r#"{"blockdevices":[{"path":"/dev/sda"}]}"#] {
            let err = from_lsblk(input.as_bytes()).unwrap_err();
            assert!(err.to_string().contains("lsblk"));
        }
    }

    #[test]
    fn skips_system_volumes_even_if_another_mount_looks_suitable() {
        for mount in ["/", "/home", "/boot", "/boot/efi", "/var", "/var/lib"] {
            let mut row = partition();
            row["mountpoints"] = json!(["/mnt/copy", mount]);
            let data = json!({"blockdevices": [row]}).to_string();
            assert!(from_lsblk(data.as_bytes()).unwrap().is_empty(), "{mount}");
        }
    }

    #[test]
    fn skips_ineligible_devices() {
        for (key, value) in [
            ("type", json!("loop")),
            ("fstype", json!("ext4")),
            ("fstype", json!(null)),
            ("ro", json!(true)),
            ("size", json!(0)),
            ("uuid", json!(null)),
            ("uuid", json!("invalid")),
            ("path", json!("/dev/sda\n1")),
        ] {
            let mut row = partition();
            row[key] = value;
            let data = json!({"blockdevices": [row]}).to_string();
            assert!(from_lsblk(data.as_bytes()).unwrap().is_empty(), "{data}");
        }
    }

    #[test]
    fn offers_whole_disks_and_partitions_even_when_the_usb_bridge_reports_fixed_media() {
        let disks = from_lsblk(br#"{"blockdevices":[
            {"path":"/dev/sdb", "type":"disk", "fstype":"btrfs", "ro":false, "rm":false, "tran":"usb",
             "uuid":"11111111-1111-1111-1111-111111111111", "size":8000000000000, "label":null, "mountpoints":[null]},
            {"path":"/dev/sdc1", "type":"part", "fstype":"btrfs", "ro":false, "rm":false, "tran":null,
             "uuid":"22222222-2222-2222-2222-222222222222", "size":1000000000000, "label":"Week\nly\u001b", "mountpoints":["/run/media/me/Weekly"]}
        ]}"#).unwrap();
        assert_eq!(disks.len(), 2);
        assert_eq!(disks[0].path, "/dev/sdb");
        assert_eq!(disks[0].bytes, 8_000_000_000_000);
        assert_eq!(disks[0].label, "");
        assert_eq!(disks[1].path, "/dev/sdc1");
        assert_eq!(disks[1].uuid, "22222222-2222-2222-2222-222222222222");
        assert_eq!(disks[1].label, "Weekly");
    }
}
