//! Re-sync the watch clock when the system timezone changes.
//!
//! systemd-timedated announces timezone changes on the system bus, so this is
//! purely event-driven: no polling and no wakeups while nothing changes. A
//! change made while the watch is away is covered by the on-connect time sync.

use std::collections::HashMap;
use std::time::Duration;

use futures_util::StreamExt;
use tracing::{debug, error, info, warn};
use zbus::{Connection, MatchRule, MessageStream, OwnedVariant as OwnedValue, message::Type};

use crate::service::CobbleDaemon;

const TIMEDATE_NAME: &str = "org.freedesktop.timedate1";
const TIMEDATE_PATH: &str = "/org/freedesktop/timedate1";

/// chrono reuses a cached UTC offset for up to a second. Waiting longer than
/// that guarantees the offset sent to the watch was read after the change.
const SETTLE_DELAY: Duration = Duration::from_millis(1100);
const SYNC_RETRY_DELAY: Duration = Duration::from_secs(2);
const INITIAL_RETRY_DELAY: Duration = Duration::from_secs(2);
const MAX_RETRY_DELAY: Duration = Duration::from_secs(30);

pub async fn run_timezone_monitor(daemon: CobbleDaemon) {
    let mut retry_delay = INITIAL_RETRY_DELAY;
    loop {
        match subscribe().await {
            Ok(mut changes) => {
                retry_delay = INITIAL_RETRY_DELAY;
                // Reconcile changes missed before this subscription was established.
                sync_time(&daemon).await;
                while let Some(msg) = changes.next().await {
                    let msg = match msg {
                        Ok(msg) => msg,
                        Err(e) => {
                            error!("timezone-monitor: error receiving timezone change: {e}");
                            continue;
                        }
                    };
                    if !is_timezone_change(&msg) {
                        continue;
                    }
                    sync_time(&daemon).await;
                }
                warn!("timezone-monitor: system bus connection closed");
            }
            Err(e) => warn!("timezone-monitor: cannot watch for timezone changes: {e}"),
        }

        debug!(?retry_delay, "timezone-monitor: retrying subscription");
        tokio::time::sleep(retry_delay).await;
        retry_delay = (retry_delay * 2).min(MAX_RETRY_DELAY);
    }
}

async fn sync_time(daemon: &CobbleDaemon) {
    tokio::time::sleep(SETTLE_DELAY).await;

    loop {
        let Ok(pebble) = daemon.require_pebble() else {
            debug!("timezone-monitor: watch will sync on connect");
            break;
        };
        match pebble.update_time().await {
            Ok(()) => {
                info!("timezone-monitor: watch time updated");
                break;
            }
            Err(e) => warn!("timezone-monitor: time sync failed: {e}"),
        }
        tokio::select! {
            _ = pebble.wait_disconnected() => break,
            _ = tokio::time::sleep(SYNC_RETRY_DELAY) => {}
        }
    }
}

async fn subscribe() -> zbus::Result<MessageStream> {
    let conn = Connection::system().await?;
    let rule = MatchRule::builder()
        .msg_type(Type::Signal)
        .sender(TIMEDATE_NAME)
        .path(TIMEDATE_PATH)
        .interface("org.freedesktop.DBus.Properties")
        .member("PropertiesChanged")
        .build()?;
    MessageStream::for_match_rule(rule, &conn, None).await
}

/// timedated also reports NTP changes; only react to the timezone.
fn is_timezone_change(msg: &zbus::Message) -> bool {
    let body = msg.body();
    let Ok((iface, changed, invalidated)) =
        body.deserialize::<(String, HashMap<String, OwnedValue>, Vec<String>)>()
    else {
        return false;
    };
    iface == TIMEDATE_NAME
        && (changed.contains_key("Timezone") || invalidated.iter().any(|name| name == "Timezone"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn properties_changed(iface: &str, changed: &[&str], invalidated: &[&str]) -> zbus::Message {
        let changed: HashMap<&str, zbus::Variant<'_>> = changed
            .iter()
            .map(|name| (*name, zbus::Variant::from("value")))
            .collect();
        zbus::Message::signal(
            TIMEDATE_PATH,
            "org.freedesktop.DBus.Properties",
            "PropertiesChanged",
        )
        .build(&(iface, changed, invalidated))
        .unwrap()
    }

    #[test]
    fn reacts_only_to_timezone_property() {
        let is_change = |iface, changed: &[&str], invalidated: &[&str]| {
            is_timezone_change(&properties_changed(iface, changed, invalidated))
        };
        assert!(is_change(TIMEDATE_NAME, &["Timezone"], &[]));
        assert!(is_change(TIMEDATE_NAME, &[], &["Timezone"]));
        assert!(!is_change(TIMEDATE_NAME, &["NTP"], &[]));
        assert!(!is_change("org.example.Other", &["Timezone"], &[]));
    }
}
