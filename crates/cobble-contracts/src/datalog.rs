//! Transport-neutral Pebble DataLog record batch types shared between
//! `libpebble-ble` and `cobble-db`.

/// DataLog tag values for Pebble Health (all sessions have app_uuid = all-zeros).
pub mod tag {
    /// Per-minute step / activity data.
    pub const ACTIVITY_STEPS: u32 = 81;
    /// Per-minute sleep-state data.
    pub const SLEEP: u32 = 83;
    /// Aggregated activity-session records (workouts, open sessions).
    pub const ACTIVITY_SESSIONS: u32 = 84;
    /// Per-minute heart-rate data (Pebble Time Round and later).
    pub const HEART_RATE: u32 = 85;
}

/// A batch of records delivered in one SENDDATA message.
#[derive(Debug, Clone)]
pub struct DatalogData {
    pub tag: u32,
    /// 16-byte UUID; all-zeros for health sessions.
    pub app_uuid: [u8; 16],
    /// Unix timestamp when the session was opened on the watch.
    pub session_timestamp: u32,
    /// Records still queued on the watch after this batch (65535 = ongoing sentinel).
    pub items_left: u32,
    /// CRC-32 of `data` as computed by the watch; use for deduplication on reconnect.
    pub crc: u32,
    pub item_type: u8,
    pub item_size: u16,
    /// Raw record bytes. Contains `data.len() / item_size as usize` complete records.
    pub data: Vec<u8>,
}
