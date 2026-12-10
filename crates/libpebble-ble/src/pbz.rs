//! PBZ firmware bundle parsing and the checks that decide whether a bundle may
//! be flashed onto a particular watch.

use serde::Deserialize;

use crate::{
    PebbleError, WatchVersionInfo, archive,
    endpoints::{put_bytes::calculate_crc32, system::parse_version_tag},
};

/// Archive kind named in error messages.
const KIND: &str = "PBZ";
const MAX_PBZ_SIZE: usize = 32 * 1024 * 1024;

/// Start of the PBLBOOT header on dual-slot images (PebbleOS's `pblboot.py`).
const PBLBOOT_MAGIC: u32 = 0x96f3_b83d;
/// Boot priority band of development builds; the low 32 bits are the build time.
const DEV_PRIORITY: u64 = 0x80 << 56;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FirmwareInfo {
    /// Version tag, e.g. "v4.48.1".
    pub version: String,
    /// Board revision the firmware was built for, e.g. "obelix_pvt".
    pub board: String,
    /// Slot the image is linked for, or `None` on single-slot watches.
    pub slot: Option<u8>,
}

/// A normal firmware image verified against one watch.
#[derive(Debug)]
pub struct PbzBundle {
    pub info: FirmwareInfo,
    pub firmware: Vec<u8>,
    pub resources: Vec<u8>,
}

#[derive(Debug, Deserialize)]
struct Manifest {
    firmware: ManifestFirmware,
    resources: Option<ManifestBlob>,
}

#[derive(Debug, Deserialize)]
struct ManifestFirmware {
    #[serde(flatten)]
    blob: ManifestBlob,
    #[serde(rename = "type")]
    kind: String,
    hwrev: String,
    /// Commit time of the build, also reported by the watch once it is running.
    timestamp: u32,
    #[serde(rename = "versionTag")]
    version_tag: Option<String>,
    slot: Option<u8>,
}

#[derive(Debug, Deserialize)]
struct ManifestBlob {
    name: String,
    size: u64,
    crc: u32,
}

impl PbzBundle {
    /// Select and verify the firmware in `bytes` for `watch`.
    ///
    /// Anything that could leave the watch unbootable is refused here, before
    /// the watch is touched: another board, the wrong slot, recovery images,
    /// missing resources, corrupt payloads, and downgrades.
    pub fn parse(bytes: &[u8], watch: &WatchVersionInfo) -> Result<Self, PebbleError> {
        if bytes.len() > MAX_PBZ_SIZE {
            return refuse(format!("PBZ is too large ({} bytes)", bytes.len()));
        }
        // Images are linked for one slot, and the running one cannot be
        // overwritten. Recovery reports slot 1, so it always updates slot 0.
        let target_slot = watch.running.slot().map(|running| 1 - running);
        let (prefix, manifest) = load_manifest(bytes, target_slot)?;
        let firmware = manifest.firmware;

        if firmware.kind != "normal" {
            return refuse(format!(
                "Firmware type {:?} is not supported; choose a normal firmware file",
                firmware.kind
            ));
        }
        let board = watch.platform_revision();
        if matches!(board, "unknown" | "unk") {
            return refuse("Firmware cannot be matched to this watch's unknown board".into());
        }
        if firmware.hwrev != board {
            return refuse(format!(
                "Firmware is for board {}, but this watch is {board}",
                firmware.hwrev
            ));
        }
        if firmware.slot != target_slot {
            return refuse(format!(
                "Firmware is for {}, but this watch needs {}",
                describe_slot(firmware.slot),
                describe_slot(target_slot)
            ));
        }

        let Some(version) = firmware.version_tag else {
            return refuse("Firmware file does not state its version".into());
        };
        let Some((major, minor, patch, _)) = parse_version_tag(&version) else {
            return refuse(format!("Firmware version {version:?} is not recognized"));
        };
        let running = &watch.running;
        if !running.is_recovery
            && (major, minor, patch, firmware.timestamp)
                < (
                    running.major,
                    running.minor,
                    running.patch,
                    running.timestamp,
                )
        {
            return refuse(format!(
                "Firmware {version} is older than the running {}; downgrades are not supported",
                running.string_version
            ));
        }
        // The watch only applies an update once it holds both parts.
        let Some(resources) = manifest.resources else {
            return refuse("Firmware file does not contain system resources".into());
        };
        let image = verified_blob(bytes, &prefix, &firmware.blob)?;

        // The dual-slot bootloader starts the slot with the highest priority.
        // Development builds rank above every release, by build time. The watch
        // only reports the commit time of the running one, which is the earliest
        // it can have been built, so a build from between the two is let through.
        if !running.is_recovery
            && running.is_dual_slot
            && !is_release(&running.string_version)
            && boot_priority(&image)
                .is_none_or(|priority| priority < DEV_PRIORITY | u64::from(running.timestamp))
        {
            return refuse(format!(
                "Firmware {version} would not start, because the watch prefers its running \
                 development build {}; reboot into recovery to install it",
                running.string_version
            ));
        }
        Ok(Self {
            info: FirmwareInfo {
                version,
                board: firmware.hwrev,
                slot: firmware.slot,
            },
            firmware: image,
            resources: verified_blob(bytes, &prefix, &resources)?,
        })
    }
}

fn refuse<T>(message: String) -> Result<T, PebbleError> {
    Err(PebbleError::Other(message))
}

/// Whether a version tag names a release (vX.Y.Z, optionally -betaN or -rcN) as
/// classified by PebbleOS's `pblboot.py`. Point releases with a fourth number
/// are ranked as development builds there.
fn is_release(tag: &str) -> bool {
    let (numbers, suffix) = match tag.split_once('-') {
        Some((numbers, suffix)) => (numbers, Some(suffix)),
        None => (tag, None),
    };
    numbers.split('.').count() <= 3
        && suffix.is_none_or(|suffix| {
            ["beta", "rc"].iter().any(|stage| {
                suffix.strip_prefix(stage).is_some_and(|number| {
                    !number.is_empty() && number.bytes().all(|byte| byte.is_ascii_digit())
                })
            })
        })
}

/// Priority the dual-slot bootloader gives `image`, from its PBLBOOT header:
/// `[magic u32 LE][header length u32 LE][priority u64 LE]…`.
fn boot_priority(image: &[u8]) -> Option<u64> {
    let magic = u32::from_le_bytes(image.get(..4)?.try_into().ok()?);
    let priority = u64::from_le_bytes(image.get(8..16)?.try_into().ok()?);
    (magic == PBLBOOT_MAGIC).then_some(priority)
}

fn describe_slot(slot: Option<u8>) -> String {
    slot.map_or_else(
        || "a single-slot watch".into(),
        |slot| format!("slot {slot}"),
    )
}

/// Load the root manifest, or the target slot's manifest from a combined bundle.
fn load_manifest(bytes: &[u8], slot: Option<u8>) -> Result<(String, Manifest), PebbleError> {
    for prefix in [String::new(), format!("slot{}/", slot.unwrap_or(0))] {
        let path = format!("{prefix}manifest.json");
        if let Some(data) = archive::optional_entry(bytes, KIND, &path)? {
            let manifest = serde_json::from_slice(&data).map_err(|error| {
                PebbleError::Other(format!("invalid PBZ firmware {path}: {error}"))
            })?;
            return Ok((prefix, manifest));
        }
    }
    refuse("invalid PBZ: no firmware manifest for this watch".into())
}

fn verified_blob(bytes: &[u8], prefix: &str, blob: &ManifestBlob) -> Result<Vec<u8>, PebbleError> {
    let data = archive::manifest_entry(bytes, KIND, prefix, &blob.name, blob.size)?;
    if data.is_empty() {
        return refuse(format!("Firmware file {} is empty", blob.name));
    }
    let crc = calculate_crc32(&data);
    if crc != blob.crc {
        return refuse(format!(
            "Firmware file {} is corrupt: expected CRC {:#010x}, got {crc:#010x}",
            blob.name, blob.crc
        ));
    }
    Ok(data)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::FirmwareVersion;
    use serde_json::{Value, json};
    use std::io::{Cursor, Write};
    use zip::{ZipWriter, write::SimpleFileOptions};

    const OBELIX_PVT: u8 = 18;
    const ASTERIX: u8 = 15;

    pub(crate) fn watch(hardware_platform: u8, slot: Option<u8>) -> WatchVersionInfo {
        WatchVersionInfo {
            running: FirmwareVersion {
                string_version: "v4.48.0".into(),
                timestamp: 0,
                major: 4,
                minor: 48,
                patch: 0,
                suffix: String::new(),
                git_hash: String::new(),
                is_recovery: false,
                is_dual_slot: slot.is_some(),
                is_slot0: slot == Some(0),
            },
            recovery: None,
            bootloader_timestamp: 0,
            board: String::new(),
            serial: String::new(),
            bt_address: String::new(),
            resource_crc: 0,
            resource_timestamp: 0,
            language: String::new(),
            language_version: 0,
            hardware_platform,
            capabilities: 0,
            is_unfaithful: false,
            health_insights_version: None,
            javascript_version: None,
        }
    }

    /// The payload identifies the slot it came from.
    fn part(slot: Option<u8>) -> (Vec<u8>, Value) {
        let firmware = vec![slot.unwrap_or(9); 5001];
        let resources = vec![7; 3000];
        let mut manifest = json!({
            "firmware": {
                "name": "pebbleos.bin", "type": "normal", "timestamp": 1, "commit": "abc",
                "hwrev": "obelix_pvt", "size": firmware.len(),
                "crc": calculate_crc32(&firmware), "versionTag": "v4.48.1",
            },
            "resources": {
                "name": "system_resources.pbpack", "timestamp": 1,
                "size": resources.len(), "crc": calculate_crc32(&resources),
            },
            "type": "firmware",
        });
        if let Some(slot) = slot {
            manifest["firmware"]["slot"] = slot.into();
        }
        (firmware, manifest)
    }

    fn pbz(parts: &[(&str, Vec<u8>, Value)]) -> Vec<u8> {
        let mut zip = ZipWriter::new(Cursor::new(Vec::new()));
        for (prefix, firmware, manifest) in parts {
            for (name, data) in [
                ("manifest.json", manifest.to_string().as_bytes()),
                ("pebbleos.bin", firmware),
                ("system_resources.pbpack", &[7; 3000][..]),
            ] {
                zip.start_file(format!("{prefix}{name}"), SimpleFileOptions::default())
                    .unwrap();
                zip.write_all(data).unwrap();
            }
        }
        zip.finish().unwrap().into_inner()
    }

    pub(crate) fn single_slot_pbz() -> Vec<u8> {
        let (firmware, manifest) = part(None);
        pbz(&[("", firmware, manifest)])
    }

    pub(crate) fn dual_slot_pbz() -> Vec<u8> {
        let (slot0, manifest0) = part(Some(0));
        let (slot1, manifest1) = part(Some(1));
        pbz(&[("slot0/", slot0, manifest0), ("slot1/", slot1, manifest1)])
    }

    /// A single-slot-image bundle for slot 1 with one manifest field changed.
    fn edited(edit: impl FnOnce(&mut Value)) -> Vec<u8> {
        let (firmware, mut manifest) = part(Some(1));
        edit(&mut manifest);
        pbz(&[("", firmware, manifest)])
    }

    /// A slot 1 bundle whose image carries a PBLBOOT header.
    fn with_priority(tag: &str, priority: u64) -> Vec<u8> {
        let (mut firmware, mut manifest) = part(Some(1));
        firmware[..4].copy_from_slice(&PBLBOOT_MAGIC.to_le_bytes());
        firmware[8..16].copy_from_slice(&priority.to_le_bytes());
        manifest["firmware"]["crc"] = calculate_crc32(&firmware).into();
        manifest["firmware"]["versionTag"] = tag.into();
        pbz(&[("", firmware, manifest)])
    }

    fn error(bytes: &[u8], watch: &WatchVersionInfo) -> String {
        PbzBundle::parse(bytes, watch).unwrap_err().to_string()
    }

    #[test]
    fn combined_bundle_targets_the_inactive_slot() {
        for running in [0, 1] {
            let target = 1 - running;
            let bundle =
                PbzBundle::parse(&dual_slot_pbz(), &watch(OBELIX_PVT, Some(running))).unwrap();
            assert_eq!(bundle.info.slot, Some(target));
            assert_eq!(bundle.info.version, "v4.48.1");
            assert_eq!(bundle.firmware[0], target);
            assert_eq!(bundle.resources.len(), 3000);
        }
    }

    #[test]
    fn slot_must_match_the_inactive_slot_exactly() {
        let slot1 = edited(|_| {});
        assert!(PbzBundle::parse(&slot1, &watch(OBELIX_PVT, Some(0))).is_ok());
        assert!(error(&slot1, &watch(OBELIX_PVT, Some(1))).contains("needs slot 0"));
        assert!(error(&slot1, &watch(OBELIX_PVT, None)).contains("needs a single-slot watch"));
        assert!(error(&dual_slot_pbz(), &watch(OBELIX_PVT, None)).contains("is for slot 0"));
        let slotless = edited(|m| {
            m["firmware"].as_object_mut().unwrap().remove("slot");
        });
        assert!(PbzBundle::parse(&slotless, &watch(OBELIX_PVT, None)).is_ok());
        assert!(error(&slotless, &watch(OBELIX_PVT, Some(0))).contains("needs slot 1"));
    }

    #[test]
    fn refuses_bundles_that_do_not_fit_the_watch() {
        let on_slot0 = watch(OBELIX_PVT, Some(0));
        assert!(error(&dual_slot_pbz(), &watch(ASTERIX, None)).contains("this watch is asterix"));
        assert!(error(&dual_slot_pbz(), &watch(200, Some(0))).contains("unknown board"));
        for (bytes, expected) in [
            (
                edited(|m| m["firmware"]["type"] = "recovery".into()),
                "not supported",
            ),
            (edited(|m| m["resources"] = Value::Null), "system resources"),
            (edited(|m| m["firmware"]["crc"] = 1.into()), "corrupt"),
            (edited(|m| m["resources"]["crc"] = 1.into()), "corrupt"),
            (
                edited(|m| m["firmware"]["size"] = 1.into()),
                "size mismatch",
            ),
            (
                edited(|m| m["firmware"]["name"] = "../pebbleos.bin".into()),
                "entry name",
            ),
            (
                edited(|m| m["firmware"]["versionTag"] = Value::Null),
                "version",
            ),
            (b"not a zip".to_vec(), "invalid PBZ"),
            (pbz(&[]), "invalid PBZ"),
        ] {
            let message = error(&bytes, &on_slot0);
            assert!(message.contains(expected), "{message}");
        }
    }

    #[test]
    fn downgrades_are_only_allowed_from_recovery() {
        let older = edited(|m| m["firmware"]["versionTag"] = "v4.47.9".into());
        let same = edited(|m| m["firmware"]["versionTag"] = "v4.48.0-rc1".into());
        let mut info = watch(OBELIX_PVT, Some(0));
        assert!(error(&older, &info).contains("downgrades"));
        // Equal version numbers are ordered by build time: the test file's is 1.
        info.running.timestamp = 1;
        assert!(PbzBundle::parse(&same, &info).is_ok());
        info.running.timestamp = 2;
        assert!(error(&same, &info).contains("downgrades"));
        info.running.is_recovery = true;
        assert!(PbzBundle::parse(&older, &info).is_ok());
    }

    #[test]
    fn release_is_refused_over_a_dual_slot_development_build() {
        let release = with_priority("v4.48.1", 0x0104_3001 << 32 | 1);
        let beta = with_priority("v4.49.0-beta2", 0x0104_3100 << 32 | 1);
        let development = with_priority("v4.48.1-3-gabc1234", DEV_PRIORITY | 100);
        let mut info = watch(OBELIX_PVT, Some(0));
        info.running.string_version = "v4.48.0-12-gabc1234".into();
        assert!(error(&release, &info).contains("development build"));
        assert!(error(&beta, &info).contains("development build"));
        info.running.string_version = "v4.48.0.1".into();
        assert!(error(&release, &info).contains("development build"));
        // Development builds start in order of build time, not version.
        info.running.timestamp = 100;
        assert!(PbzBundle::parse(&development, &info).is_ok());
        info.running.timestamp = 101;
        assert!(error(&development, &info).contains("development build"));
        let unbootable = edited(|m| m["firmware"]["versionTag"] = "v4.48.1-3-gabc1234".into());
        assert!(error(&unbootable, &info).contains("development build"));
        info.running.timestamp = 0;
        info.running.string_version = "v4.48.0-rc1".into();
        assert!(PbzBundle::parse(&release, &info).is_ok());
        info.running.string_version = "v4.48.0-12-gabc1234".into();
        info.running.is_recovery = true;
        assert!(PbzBundle::parse(&release, &info).is_ok());
        // Single-slot watches run whatever was installed last.
        let slotless = edited(|m| {
            m["firmware"].as_object_mut().unwrap().remove("slot");
        });
        info = watch(OBELIX_PVT, None);
        info.running.string_version = "v4.48.0-12-gabc1234".into();
        assert!(PbzBundle::parse(&slotless, &info).is_ok());
    }

    /// Checks real release files: `PBZ_DIR=<dir> cargo test -- --ignored real_release`.
    #[test]
    #[ignore = "needs downloaded PebbleOS release files"]
    fn real_release_files_verify() {
        let dir = std::path::PathBuf::from(std::env::var("PBZ_DIR").unwrap());
        let read = |name: &str| std::fs::read(dir.join(name)).unwrap();
        let combined = read("normal_obelix_pvt_v4.48.1.pbz");
        for running in [0, 1] {
            let bundle = PbzBundle::parse(&combined, &watch(OBELIX_PVT, Some(running))).unwrap();
            assert_eq!(bundle.info.slot, Some(1 - running));
            assert_eq!(boot_priority(&bundle.firmware).unwrap() >> 32, 0x0104_3001);
        }
        let asterix = read("normal_asterix_v4.48.1.pbz");
        assert!(PbzBundle::parse(&asterix, &watch(ASTERIX, None)).is_ok());
        assert!(error(&asterix, &watch(OBELIX_PVT, Some(0))).contains("is for board asterix"));
        let recovery = read("recovery_obelix_pvt_v4.48.1.pbz");
        assert!(error(&recovery, &watch(OBELIX_PVT, Some(0))).contains("recovery"));
    }
}
