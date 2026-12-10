//! Firmware installation from a PBZ bundle.

use super::*;
use crate::endpoints::put_bytes::build_init;
use crate::endpoints::system::{
    FirmwareUpdateStartStatus, build_firmware_update_start, build_system_message, system_message,
};
use crate::pbz::{FirmwareInfo, PbzBundle};

const START_TIMEOUT: Duration = Duration::from_secs(30);
/// The watch erases the whole flash region before acknowledging an init. This
/// matches the time PebbleOS itself allows for that.
const ERASE_TIMEOUT: Duration = Duration::from_secs(40);

/// How long the watch may take to show its completion screen (3s), reboot, and
/// for BlueZ to notice the lost link.
const REBOOT_TIMEOUT: Duration = Duration::from_secs(30);

/// Takes the watch back out of update mode unless the update completed.
struct FirmwareUpdateGuard<'a> {
    pebble: &'a Pebble,
    finished: bool,
}

impl Drop for FirmwareUpdateGuard<'_> {
    fn drop(&mut self) {
        self.pebble
            .inner
            .lock()
            .unwrap()
            .firmware_start_pending
            .take();
        if !self.finished {
            let _ = self.pebble.send_pebble(
                Endpoint::SystemMessage,
                &build_system_message(system_message::FIRMWARE_UPDATE_FAILED),
            );
        }
    }
}

impl Pebble {
    /// Verify that a PBZ can be installed on the connected watch, without
    /// changing watch state. Also returns the running version tag.
    pub async fn inspect_firmware(
        &self,
        pbz: &[u8],
    ) -> Result<(FirmwareInfo, String), PebbleError> {
        let watch = self.get_watch_version().await?;
        let info = PbzBundle::parse(pbz, &watch)?.info;
        Ok((info, watch.running.string_version))
    }

    /// Install normal firmware from a PBZ, reporting acknowledged payload bytes.
    ///
    /// Returns once the watch has disconnected to reboot into the new firmware.
    pub async fn install_firmware_with_progress<F>(
        &self,
        pbz: &[u8],
        mut on_progress: F,
    ) -> Result<FirmwareInfo, PebbleError>
    where
        F: FnMut(InstallProgress),
    {
        let _operation = self.install_operation.try_lock().map_err(|_| {
            PebbleError::Other("Firmware cannot be installed during another transfer".into())
        })?;
        self.ensure_not_rebooting()?;
        let watch = self.get_watch_version().await?;
        let bundle = PbzBundle::parse(pbz, &watch)?;
        // Both sizes are bounded by the archive reader, so they fit.
        let mut progress = InstallProgress {
            transferred_bytes: 0,
            total_bytes: (bundle.firmware.len() + bundle.resources.len()) as u32,
        };
        on_progress(progress);

        let mut guard = FirmwareUpdateGuard {
            pebble: self,
            finished: false,
        };
        let status = self.start_firmware_update(progress.total_bytes).await?;
        if status != FirmwareUpdateStartStatus::Started {
            // The watch never entered update mode, so there is nothing to undo.
            guard.finished = true;
            return Err(PebbleError::Other(match status {
                FirmwareUpdateStartStatus::Cancelled => {
                    "Firmware update refused: the watch battery is too low".into()
                }
                other => format!("Firmware update refused by the watch ({other:?})"),
            }));
        }

        let firmware = (PutBytesObjectType::Firmware, &bundle.firmware);
        let resources = (PutBytesObjectType::SystemResource, &bundle.resources);
        // A dual-slot bootloader starts the newest valid slot whether or not it
        // was "installed", so there the firmware must not be complete before its
        // resources are: booting without them drops the watch into recovery.
        // Single-slot watches wait for the install requests; use the order of
        // the official app.
        let order = if bundle.info.slot.is_some() {
            [resources, firmware]
        } else {
            [firmware, resources]
        };
        let mut cookies = [0; 2];
        let update = async {
            for ((object_type, data), cookie) in order.into_iter().zip(&mut cookies) {
                *cookie = self
                    .transfer_object(
                        &build_init(data.len() as u32, object_type),
                        ERASE_TIMEOUT,
                        data,
                        &mut progress,
                        &mut on_progress,
                    )
                    .await?;
            }
            for cookie in cookies {
                self.install_object(cookie).await?;
            }
            // Until it reboots, the watch would accept another install, which
            // would erase what was just written. Keep refusing them even if
            // the wait below gives up.
            {
                let mut inner = self.inner.lock().unwrap();
                inner.rebooting_connection = Some(inner.connection_id);
            }
            self.send_pebble(
                Endpoint::SystemMessage,
                &build_system_message(system_message::FIRMWARE_UPDATE_COMPLETE),
            )?;
            guard.finished = true;
            timeout(REBOOT_TIMEOUT, self.wait_disconnected())
                .await
                .map_err(|_| PebbleError::Timeout("waiting for the watch to restart".into()))
        };
        let result = update.await;
        // Once the watch holds every byte (the last chunk may have arrived
        // without its acknowledgement getting back), it may start the new
        // firmware on its next boot even though the update was not confirmed.
        // Retrying before that boot would erase the resources it needs.
        let unacknowledged = progress.total_bytes - progress.transferred_bytes;
        let delivered = unacknowledged as usize <= PUT_CHUNK_SIZE;
        result.map_err(|error| {
            // A rejected chunk or commit leaves an image that fails its checksum.
            // By the install step the image is complete, so it may still start.
            let incomplete = matches!(
                error,
                PebbleError::PutBytesNack { phase, .. } if phase != "install"
            );
            if !delivered || incomplete {
                return error;
            }
            PebbleError::Other(format!(
                "Firmware was sent, but the watch did not confirm the update. Restart the watch \
                 and check its version before trying again. ({error})"
            ))
        })?;
        Ok(bundle.info)
    }

    /// Refuse transfers while the watch still has to reboot into new firmware.
    pub(super) fn ensure_not_rebooting(&self) -> Result<(), PebbleError> {
        let inner = self.inner.lock().unwrap();
        if inner.rebooting_connection == Some(inner.connection_id) {
            return Err(PebbleError::Other(
                "Firmware was sent, but the watch has not restarted yet. Restart the watch before \
                 installing anything else."
                    .into(),
            ));
        }
        Ok(())
    }

    async fn start_firmware_update(
        &self,
        total_bytes: u32,
    ) -> Result<FirmwareUpdateStartStatus, PebbleError> {
        let (sender, receiver) = oneshot::channel();
        self.inner.lock().unwrap().firmware_start_pending = Some(sender);
        self.send_pebble(
            Endpoint::SystemMessage,
            &build_firmware_update_start(0, total_bytes),
        )?;
        timeout(START_TIMEOUT, receiver)
            .await
            .map_err(|_| PebbleError::Timeout("starting firmware update".into()))?
            // Disconnecting drops the sender.
            .map_err(|_| PebbleError::NotConnected)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::endpoints::pebble_unpack;
    use crate::pbz::tests::{dual_slot_pbz, single_slot_pbz, watch};
    use crate::transport::{TransportMode, test_transport};

    /// How the fake watch misbehaves.
    #[derive(Clone, Copy, PartialEq)]
    enum Fault {
        None,
        RefuseStart,
        RejectResourceChunk,
        RejectFirmwareChunk,
        DisconnectInResources,
        DisconnectInLastFirmwareChunk,
        RejectLastFirmwareChunk,
        RejectFirmwareCommit,
        RejectInstall,
        NeverReboot,
    }

    /// Install onto a fake `obelix_pvt` running `slot`, or with no slots.
    /// Returns the result, a compact log of every command the watch saw, and
    /// the final progress.
    async fn install(
        fault: Fault,
        slot: Option<u8>,
    ) -> (
        Result<FirmwareInfo, PebbleError>,
        Vec<String>,
        InstallProgress,
    ) {
        let pebble = Arc::new(Pebble::new("00:00:00:00:00:50", "firmware-test"));
        let (mut transport, mut rx) = test_transport(TransportMode::ReverseV2);
        transport.activate();
        pebble.inner.lock().unwrap().transport = Some(transport);
        pebble.connected_tx.send_replace(true);

        let device = pebble.clone();
        let fake_watch = tokio::spawn(async move {
            let mut log: Vec<String> = Vec::new();
            let mut object = 0;
            while let Some(message) = rx.recv().await {
                let (endpoint, payload) = pebble_unpack(&message).unwrap();
                let reply = |endpoint, payload: &[u8]| {
                    dispatch::on_pebble_message(
                        pebble_pack(endpoint, payload).unwrap(),
                        &device.inner,
                    );
                };
                match Endpoint::from_u16(endpoint) {
                    Some(Endpoint::WatchVersion) => {
                        let waiters =
                            std::mem::take(&mut device.inner.lock().unwrap().watch_version_pending);
                        for waiter in waiters {
                            let _ = waiter.send(watch(18, slot));
                        }
                    }
                    Some(Endpoint::SystemMessage) => match payload[1] {
                        system_message::FIRMWARE_UPDATE_START => {
                            let size = u32::from_le_bytes(payload[6..10].try_into().unwrap());
                            log.push(format!("start {size}"));
                            let status = if fault == Fault::RefuseStart { 2 } else { 1 };
                            reply(Endpoint::SystemMessage, &[0, 0x0a, status]);
                        }
                        system_message::FIRMWARE_UPDATE_COMPLETE => {
                            log.push("complete".into());
                            // Until the reboot, a second install must be rejected.
                            assert!(device.install_operation.try_lock().is_err());
                            tokio::task::yield_now().await;
                            assert!(device.install_operation.try_lock().is_err());
                            if fault != Fault::NeverReboot {
                                device.disconnect().await;
                            }
                        }
                        system_message::FIRMWARE_UPDATE_FAILED => log.push("failed".into()),
                        other => panic!("unexpected system message {other}"),
                    },
                    Some(Endpoint::PutBytes) => {
                        if payload[0] == 1 {
                            object = payload[5];
                        }
                        let entry = match payload[0] {
                            1 => format!("init {object}"),
                            2 => format!("put {object}"),
                            3 => format!("commit {object}"),
                            4 => format!("abort {object}"),
                            5 => format!("install {}", payload[4]),
                            other => panic!("unexpected PutBytes command {other}"),
                        };
                        // The test images are filled with their slot number.
                        if payload[0] == 2 && object == 1 {
                            let fill = if slot.is_some() { 1 } else { 9 };
                            assert!(payload[9..].iter().all(|byte| *byte == fill));
                        }
                        if log.last() != Some(&entry) {
                            log.push(entry);
                        }
                        let resource_put = payload[0] == 2 && object == 3;
                        let last_firmware_put =
                            payload[0] == 2 && object == 1 && payload[9..].len() < PUT_CHUNK_SIZE;
                        if (resource_put && fault == Fault::DisconnectInResources)
                            || (last_firmware_put && fault == Fault::DisconnectInLastFirmwareChunk)
                        {
                            device.disconnect().await;
                            continue;
                        }
                        let nack = (resource_put && fault == Fault::RejectResourceChunk)
                            || (payload[0] == 2
                                && object == 1
                                && fault == Fault::RejectFirmwareChunk)
                            || (last_firmware_put && fault == Fault::RejectLastFirmwareChunk)
                            || (payload[0] == 3
                                && object == 1
                                && fault == Fault::RejectFirmwareCommit)
                            || (payload[0] == 5 && fault == Fault::RejectInstall);
                        // The object type doubles as its cookie.
                        let cookie = if payload[0] == 5 { payload[4] } else { object };
                        reply(Endpoint::PutBytes, &[1 + u8::from(nack), 0, 0, 0, cookie]);
                    }
                    Some(Endpoint::AppFetch) => log.push("app fetch".into()),
                    other => panic!("unexpected endpoint {other:?}"),
                }
            }
            log
        });

        let pbz = if slot.is_some() {
            dual_slot_pbz()
        } else {
            single_slot_pbz()
        };
        let mut last = InstallProgress {
            transferred_bytes: 0,
            total_bytes: 0,
        };
        let result = pebble
            .install_firmware_with_progress(&pbz, |progress| last = progress)
            .await;
        if fault == Fault::NeverReboot {
            for error in [
                pebble
                    .install_firmware_with_progress(&pbz, |_| {})
                    .await
                    .unwrap_err(),
                pebble.install_pbw(&[]).await.unwrap_err(),
                pebble.fulfill_app_fetch(&[], 1).await.unwrap_err(),
            ] {
                assert!(error.to_string().contains("has not restarted"), "{error}");
            }
        }
        pebble.disconnect().await;
        assert!(pebble.ensure_not_rebooting().is_ok());
        let log = timeout(Duration::from_secs(1), fake_watch)
            .await
            .unwrap()
            .unwrap();
        (result, log, last)
    }

    #[tokio::test]
    async fn dual_slot_sends_resources_before_bootable_firmware() {
        let (result, log, progress) = install(Fault::None, Some(0)).await;
        assert_eq!(result.unwrap().slot, Some(1));
        assert_eq!(
            log.join(", "),
            "start 8001, init 3, put 3, commit 3, init 1, put 1, commit 1, \
             install 3, install 1, complete"
        );
        assert_eq!(
            (progress.transferred_bytes, progress.total_bytes),
            (8001, 8001)
        );
    }

    #[tokio::test]
    async fn single_slot_keeps_the_official_order() {
        let (result, log, _) = install(Fault::None, None).await;
        assert_eq!(result.unwrap().slot, None);
        assert_eq!(
            log.join(", "),
            "start 8001, init 1, put 1, commit 1, init 3, put 3, commit 3, \
             install 1, install 3, complete"
        );
    }

    #[tokio::test]
    async fn refused_start_leaves_the_watch_alone() {
        let (result, log, _) = install(Fault::RefuseStart, Some(0)).await;
        assert!(result.unwrap_err().to_string().contains("battery"));
        assert_eq!(log, ["start 8001"]);
    }

    #[tokio::test]
    async fn failed_resources_never_touch_the_firmware_slot() {
        let (result, log, _) = install(Fault::RejectResourceChunk, Some(0)).await;
        assert!(result.is_err());
        assert_eq!(log.join(", "), "start 8001, init 3, put 3, abort 3, failed");
        let (result, log, _) = install(Fault::DisconnectInResources, Some(0)).await;
        assert!(matches!(result, Err(PebbleError::NotConnected)));
        assert_eq!(log.join(", "), "start 8001, init 3, put 3");
    }

    #[tokio::test]
    async fn failed_firmware_aborts_without_committing_or_installing() {
        let (result, log, _) = install(Fault::RejectFirmwareChunk, Some(0)).await;
        assert!(result.is_err());
        assert_eq!(
            log.join(", "),
            "start 8001, init 3, put 3, commit 3, init 1, put 1, abort 1, failed"
        );
    }

    #[tokio::test]
    async fn unconfirmed_install_says_the_update_may_still_apply() {
        let (result, log, _) = install(Fault::RejectInstall, Some(0)).await;
        assert!(
            result
                .unwrap_err()
                .to_string()
                .starts_with("Firmware was sent")
        );
        assert_eq!(log[7..], ["install 3", "failed"]);

        let (result, log, progress) = install(Fault::DisconnectInLastFirmwareChunk, Some(0)).await;
        assert!(progress.transferred_bytes < progress.total_bytes);
        assert!(
            result
                .unwrap_err()
                .to_string()
                .starts_with("Firmware was sent")
        );
        assert_eq!(log.last().unwrap(), "put 1");
    }

    #[tokio::test]
    async fn rejected_final_data_reports_the_rejection() {
        for (fault, expected) in [
            (Fault::RejectLastFirmwareChunk, "put"),
            (Fault::RejectFirmwareCommit, "commit"),
        ] {
            let (result, _, _) = install(fault, Some(0)).await;
            assert!(matches!(
                result,
                Err(PebbleError::PutBytesNack { phase, .. }) if phase == expected
            ));
        }
    }

    #[tokio::test(start_paused = true)]
    async fn installs_stay_blocked_until_the_watch_reboots() {
        let (result, log, _) = install(Fault::NeverReboot, Some(0)).await;
        let error = result.unwrap_err().to_string();
        assert!(error.starts_with("Firmware was sent"), "{error}");
        // Only the refused app fetch was answered after the completed update.
        assert_eq!(log[log.len() - 2..], ["complete", "app fetch"]);
    }
}
