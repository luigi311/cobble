"""CobbleClient — the D-Bus proxy wearing libpebble_ble's API.

Everything D-Bus (bus name, object path, proxy setup, variant marshalling,
the (tag,payload) wire encoding) is hidden behind this class. Apps see methods
that take the same dicts libpebble_ble takes and decorators with the same
shapes its handlers have.
"""

from __future__ import annotations

import asyncio
import json
from collections.abc import Callable
from dataclasses import asdict, replace
from pathlib import Path

from dbus_fast import DBusError, Variant
from dbus_fast.aio import MessageBus
from dbus_fast.constants import BusType

from ._codec import decode_data_dict, encode_data_dict
from ._daemon_config import (
    ApplyDisposition,
    DaemonConfigPatch,
    DaemonConfigSnapshot,
    DaemonConfigUpdate,
    decode_daemon_config,
)
from ._device_config import (
    DeviceConfigSnapshot,
    DeviceConfigState,
    HealthConfigPatch,
    decode_device_config,
)
from ._weather import WeatherForecast

BUS_NAME = "org.cobble.Daemon"
OBJECT_PATH = "/org/cobble/Daemon"
INTERFACE = "org.cobble.Daemon"
USE_SESSION_BUS = True

# Same handler shapes libpebble_ble uses, so code reads identically either side.
AppMessageHandler = Callable[[str, dict], None]
AckHandler = Callable[[int], None]
NackHandler = Callable[[int], None]
ConnectionHandler = Callable[[bool], None]
# tag, app_uuid, session_timestamp, items_left, crc, item_type, item_size, data
HealthDataHandler = Callable[[int, bytes, int, int, int, int, int, bytes], None]
# the decoded health profile dict (see CobbleClient.HEALTH_PROFILE_FIELDS)
HealthProfileHandler = Callable[[dict], None]
# key, value (bool / int / str)
WatchSettingHandler = Callable[[str, object], None]
# battery percentage 0-100, or None when unknown/disconnected
BatteryHandler = Callable[[int | None], None]
# app uuid, running (True on launch, False on exit)
AppRunStateHandler = Callable[[str, bool], None]
# media-control action name from the watch (play/pause/next_track/…)
MusicActionHandler = Callable[[str], None]
# bytes acknowledged by the watch, total PBW or firmware payload bytes
InstallProgressHandler = Callable[[int, int], None]
DeviceConfigChangedHandler = Callable[[int, DeviceConfigState], None]
DaemonConfigChangedHandler = Callable[[int], None]
InstalledAppsChangedHandler = Callable[[], None]

_DBUS = "org.freedesktop.DBus"
_DBUS_PATH = "/org/freedesktop/DBus"


class DaemonNotRunningError(RuntimeError):
    """The cobbled daemon is not running (its bus name has no owner)."""


class NotConnectedError(RuntimeError):
    """The daemon is running but its BLE link to the watch is down."""


class CobbleClient:
    """Async client for the cobbled daemon.

    Usage as a context manager (recommended):

        async with CobbleClient() as cobble:
            await cobble.send_app_message(uuid, {0: "hi"})

    or manually:

        cobble = CobbleClient()
        await cobble.connect()
        ...
        await cobble.close()
    """

    def __init__(self) -> None:
        self._bus: MessageBus | None = None
        self._iface = None  # proxy interface for org.cobble.Daemon
        self._dbus_iface = None  # proxy for org.freedesktop.DBus (NameHasOwner)
        self._msg_handlers: list[AppMessageHandler] = []
        self._ack_handlers: list[AckHandler] = []
        self._nack_handlers: list[NackHandler] = []
        self._conn_handlers: list[ConnectionHandler] = []
        self._health_handlers: list[HealthDataHandler] = []
        self._health_profile_handlers: list[HealthProfileHandler] = []
        self._watch_setting_handlers: list[WatchSettingHandler] = []
        self._battery_handlers: list[BatteryHandler] = []
        self._app_run_state_handlers: list[AppRunStateHandler] = []
        self._music_action_handlers: list[MusicActionHandler] = []
        self._install_progress_handlers: list[InstallProgressHandler] = []
        self._firmware_progress_handlers: list[InstallProgressHandler] = []
        self._device_config_handlers: list[DeviceConfigChangedHandler] = []
        self._daemon_config_handlers: list[DaemonConfigChangedHandler] = []
        self._installed_apps_handlers: list[InstalledAppsChangedHandler] = []

    # ------------------------------------------------------------------ #
    # lifecycle
    # ------------------------------------------------------------------ #
    async def __aenter__(self) -> "CobbleClient":
        await self.connect()
        return self

    async def __aexit__(self, exc_type, exc, tb) -> None:
        await self.close()

    async def connect(self, *, require_daemon: bool = True) -> None:
        """Connect to the session bus and bind to the daemon's interface.

        If require_daemon is True (default) and the daemon isn't running, raise
        DaemonNotRunningError immediately rather than blocking. Set it False if
        you want to bind anyway and rely on D-Bus activation to start the
        daemon on the first method call.
        """
        bus_type = BusType.SESSION if USE_SESSION_BUS else BusType.SYSTEM
        self._bus = await MessageBus(bus_type=bus_type).connect()

        # Bind the freedesktop bus driver so we can do liveness checks.
        introspect = await self._bus.introspect(_DBUS, _DBUS_PATH)
        obj = self._bus.get_proxy_object(_DBUS, _DBUS_PATH, introspect)
        self._dbus_iface = obj.get_interface(_DBUS)

        if require_daemon and not await self.is_daemon_running():
            await self.close()
            msg = (
                f"the cobbled daemon ({BUS_NAME}) is not running. Start it "
                f"with `cobbled` or enable its systemd user service."
            )
            raise DaemonNotRunningError(msg)

        introspect = await self._bus.introspect(BUS_NAME, OBJECT_PATH)
        proxy = self._bus.get_proxy_object(BUS_NAME, OBJECT_PATH, introspect)
        self._iface = proxy.get_interface(INTERFACE)

        # Bridge daemon signals -> our local handler lists.
        self._iface.on_app_message_received(self._dispatch_app_message)
        self._iface.on_ack_received(self._dispatch_ack)
        self._iface.on_nack_received(self._dispatch_nack)
        self._iface.on_connection_changed(self._dispatch_connection)
        self._iface.on_health_data_received(self._dispatch_health_data)
        self._iface.on_health_profile_received(self._dispatch_health_profile)
        self._iface.on_daemon_config_changed(self._dispatch_daemon_config_changed)
        self._iface.on_device_config_changed(self._dispatch_device_config_changed)
        self._iface.on_watch_setting_received(self._dispatch_watch_setting)
        self._iface.on_battery_changed(self._dispatch_battery)
        self._iface.on_app_run_state_changed(self._dispatch_app_run_state)
        self._iface.on_music_action_received(self._dispatch_music_action)
        self._iface.on_install_pbw_progress(self._dispatch_install_progress)
        # Daemons that predate firmware installation do not export this signal.
        if hasattr(self._iface, "on_install_firmware_progress"):
            self._iface.on_install_firmware_progress(self._dispatch_firmware_progress)
        self._iface.on_installed_apps_changed(self._dispatch_installed_apps_changed)

    async def close(self) -> None:
        bus, self._bus = self._bus, None
        self._iface = None
        self._dbus_iface = None
        if bus is not None:
            bus.disconnect()

    # ------------------------------------------------------------------ #
    # liveness
    # ------------------------------------------------------------------ #
    async def is_daemon_running(self) -> bool:
        """True if the daemon process is alive (its bus name has an owner).

        This is the cheap, race-free liveness check: no socket connect, no
        timeout, no stale pidfile. Distinct from `connected` below, which asks
        whether the *watch* is reachable.
        """
        if self._dbus_iface is None:
            msg = "call connect() first"
            raise RuntimeError(msg)
        return await self._dbus_iface.call_name_has_owner(BUS_NAME)

    @property
    def connected(self) -> bool:
        """Whether the daemon currently has a live BLE link to the watch.

        Reads the cached `Connected` property; dbus-fast keeps proxy properties
        updated from PropertiesChanged, so this reflects the latest signalled
        value without a round trip.
        """
        if self._iface is None:
            return False
        # dbus-fast exposes a cached getter; fall back to False if unavailable.
        getter = getattr(self._iface, "get_connected", None)
        if getter is None:
            return False
        try:
            return bool(getter())  # cached, synchronous
        except Exception:  # noqa: BLE001
            return False

    async def is_connected(self) -> bool:
        """Authoritative check of the watch link via a fresh property read."""
        self._require_iface()
        return bool(await self._iface.get_connected())

    async def watch_address(self) -> str:
        """The watch Bluetooth address the daemon is configured to use."""
        self._require_iface()
        return await self._iface.get_watch_address()

    async def battery_level(self) -> int | None:
        """Watch battery percentage (0-100), or None if unknown/disconnected."""
        self._require_iface()
        level = int(await self._iface.get_battery_level())
        return None if level < 0 else level

    # ------------------------------------------------------------------ #
    # methods
    # ------------------------------------------------------------------ #
    async def send_app_message(self, app_uuid: str, data: dict, *, wait_ack: bool = False) -> int:
        """Push a key/value dict to a watchapp. Returns the transaction id.

        Same signature and same value types as libpebble_ble.send_app_message:
        ints, str, bytes, or u8/u16/u32/i8/i16/i32 width wrappers.

        If wait_ack is True, the call does not return until the watch has
        ACKed/NACKed the message. Use this to self-throttle a stream of updates
        to the watch's real receive rate: with one send in flight at a time you
        can't outrun the watch and build a backlog.
        """
        self._require_iface()
        wire = encode_data_dict(data)
        # Wrap each (tag, payload) payload into the Variant the a{i(sv)} wants.
        marshalled = {k: [tag, _wrap(tag, payload)] for k, (tag, payload) in wire.items()}
        try:
            return await self._iface.call_send_app_message(app_uuid, marshalled, wait_ack)
        except DBusError as e:
            raise self._translate(e) from e

    async def launch_app(self, app_uuid: str) -> None:
        self._require_iface()
        try:
            await self._iface.call_launch_app(app_uuid)
        except DBusError as e:
            raise self._translate(e) from e

    async def stop_app(self, app_uuid: str) -> None:
        self._require_iface()
        try:
            await self._iface.call_stop_app(app_uuid)
        except DBusError as e:
            raise self._translate(e) from e

    async def install_pbw(self, path: str | Path) -> dict:
        """Install a PBW file and return its UUID/name/version/platform metadata."""
        self._require_iface()
        pbw = Path(path).read_bytes()
        try:
            raw = await self._iface.call_install_pbw(pbw)
        except DBusError as e:
            raise self._translate(e) from e
        return {key: _unwrap(value) for key, value in raw.items()}

    async def inspect_firmware(self, path: str | Path) -> dict:
        """Check a PBZ firmware file against the watch without installing it.

        Returns the file's version and board, plus the watch's running_version.
        """
        self._require_iface()
        pbz = Path(path).read_bytes()
        try:
            raw = await self._iface.call_inspect_firmware(pbz)
        except DBusError as e:
            raise self._translate(e) from e
        return {key: _unwrap(value) for key, value in raw.items()}

    async def install_firmware(self, path: str | Path) -> dict:
        """Install a PBZ firmware file and return its version and board.

        Takes several minutes, and returns once the watch has disconnected to
        reboot into the new firmware.
        """
        self._require_iface()
        pbz = Path(path).read_bytes()
        try:
            raw = await self._iface.call_install_firmware(pbz)
        except DBusError as e:
            raise self._translate(e) from e
        return {key: _unwrap(value) for key, value in raw.items()}

    async def list_installed_apps(self) -> list[dict]:
        """List PBWs retained for installed and recoverable watch apps."""
        self._require_iface()
        try:
            apps = await self._iface.call_list_installed_apps()
        except DBusError as e:
            raise self._translate(e) from e
        return [{key: _unwrap(value) for key, value in app.items()} for app in apps]

    async def uninstall_app(self, app_uuid: str) -> None:
        """Remove an app from the connected watch and the daemon's PBW cache."""
        self._require_iface()
        try:
            await self._iface.call_uninstall_app(app_uuid)
        except DBusError as e:
            raise self._translate(e) from e

    async def request_app_configuration(self, app_uuid: str) -> str:
        """Start the app's PKJS session and return its configuration page URL."""
        self._require_iface()
        try:
            return str(await self._iface.call_request_app_configuration(app_uuid))
        except DBusError as e:
            raise self._translate(e) from e

    async def submit_app_configuration(self, app_uuid: str, response: str) -> None:
        """Deliver a configuration page response to the active PKJS session."""
        self._require_iface()
        try:
            await self._iface.call_submit_app_configuration(app_uuid, response)
        except DBusError as e:
            raise self._translate(e) from e

    async def ping_daemon(self) -> bool:
        """Round-trip probe that the daemon is actually servicing calls."""
        self._require_iface()
        return await self._iface.call_ping()

    async def update_time(self) -> None:
        """Sync the watch clock to the current system time."""
        self._require_iface()
        try:
            await self._iface.call_update_time()
        except DBusError as e:
            raise self._translate(e) from e

    async def ping(self) -> bool:
        """Return whether the daemon responds; alias matching the Rust client."""
        return await self.ping_daemon()

    async def notify(self, title: str, body: str, subtitle: str = "") -> int:
        """Send a notification to the watch. Returns the BlobDB token.

        subtitle is shown as the sender/app name and is used for icon selection.
        """
        self._require_iface()
        try:
            return await self._iface.call_notify(title, body, subtitle)
        except DBusError as e:
            raise self._translate(e) from e

    async def scan(self, timeout_secs: float = 10.0) -> list[tuple[str, str]]:
        """Scan for nearby Pebble devices. Returns [(address, name)] pairs."""
        self._require_iface()
        try:
            return await self._iface.call_scan(timeout_secs)
        except DBusError as e:
            raise self._translate(e) from e

    async def get_daemon_config(self) -> DaemonConfigSnapshot:
        """Return the running daemon's effective, revisioned configuration."""
        self._require_iface()
        try:
            raw = await self._iface.call_get_daemon_config()
        except DBusError as e:
            raise self._translate(e) from e
        return decode_daemon_config({k: _unwrap(v) for k, v in raw.items()})

    async def update_daemon_config(self, patch: DaemonConfigPatch) -> DaemonConfigUpdate:
        """Apply a revision-guarded daemon configuration patch."""
        self._require_iface()
        wire: dict[str, Variant] = {}
        if patch.address is not None:
            wire["address"] = Variant("s", patch.address)
        if patch.adapter is not None:
            wire["adapter"] = Variant("s", patch.adapter)
        if patch.verbose is not None:
            wire["verbose"] = Variant("b", patch.verbose)
        if patch.database_path is not None or patch.use_default_database_path:
            wire["database_path"] = Variant("s", patch.database_path or "")
        if intervals := patch.intervals_icu:
            if intervals.enabled is not None:
                wire["intervals_enabled"] = Variant("b", intervals.enabled)
            if intervals.athlete_id is not None:
                wire["intervals_athlete_id"] = Variant("s", intervals.athlete_id)
            if intervals.api_key is not None:
                wire["intervals_api_key_replace"] = Variant("s", intervals.api_key)
            if intervals.clear_api_key:
                wire["intervals_api_key_clear"] = Variant("b", True)
        try:
            raw = await self._iface.call_update_daemon_config(patch.expected_revision, wire)
        except DBusError as e:
            raise self._translate(e) from e
        values = {k: _unwrap(v) for k, v in raw.items()}
        fields = {
            key.removeprefix("apply."): ApplyDisposition(str(value))
            for key, value in values.items()
            if key.startswith("apply.")
        }
        return DaemonConfigUpdate(decode_daemon_config(values), fields)

    async def activate_health(
        self,
        height_cm: int,
        weight_kg: int,
        age: int,
        gender: int,
        *,
        hrm_enabled: bool = False,
    ) -> None:
        """Refresh and safely patch the health profile, then trigger a DataLog sync.

        Existing insight flags and firmware-specific HRM fields are preserved.
        gender: 0 = female, 1 = male, 2 = other (libpebble3 HealthGender).
        """
        self._require_iface()
        try:
            await self._iface.call_activate_health(height_cm, weight_kg, age, gender, hrm_enabled)
        except DBusError as e:
            raise self._translate(e) from e

    async def fetch_health_data(self) -> None:
        """Ask the watch to flush pending health records via DataLog sessions."""
        self._require_iface()
        try:
            await self._iface.call_fetch_health_data()
        except DBusError as e:
            raise self._translate(e) from e

    async def fetch_health_params(self) -> None:
        """Ask the watch to re-sync its health/watch settings (WatchPrefs)."""
        self._require_iface()
        try:
            await self._iface.call_fetch_health_params()
        except DBusError as e:
            raise self._translate(e) from e

    async def get_health_profile(self) -> dict:
        """Return the watch's health profile as a dict keyed by field name.

        Keys: height_cm, weight_kg, age, gender, tracking/insight flags, HRM
        settings, heart-rate zones, imperial_units. Raises if no profile has
        synced yet (call fetch_health_params first).
        """
        self._require_iface()
        try:
            raw = await self._iface.call_get_health_profile()
        except DBusError as e:
            raise self._translate(e) from e
        return {k: _unwrap(v) for k, v in raw.items()}

    async def get_watch_settings(self) -> dict:
        """Return all decoded general watch settings (db 12) as a key -> value dict.

        Values are plain bool / int / str. Empty until the watch syncs settings
        on connect; call fetch_health_params to force a re-sync.
        """
        self._require_iface()
        try:
            raw = await self._iface.call_get_watch_settings()
        except DBusError as e:
            raise self._translate(e) from e
        return {k: _unwrap(v) for k, v in raw.items()}

    async def get_device_config(self) -> DeviceConfigSnapshot:
        """Return the daemon's coherent typed device-configuration snapshot."""
        self._require_iface()
        try:
            raw = await self._iface.call_get_device_config()
        except DBusError as e:
            raise self._translate(e) from e
        return decode_device_config({k: _unwrap(v) for k, v in raw.items()})

    async def refresh_device_config(self) -> DeviceConfigSnapshot:
        """Refresh watch settings and return the completed typed snapshot."""
        self._require_iface()
        try:
            raw = await self._iface.call_refresh_device_config()
        except DBusError as e:
            raise self._translate(e) from e
        return decode_device_config({k: _unwrap(v) for k, v in raw.items()})

    async def update_device_config(
        self,
        expected_revision: int,
        patch: HealthConfigPatch | None = None,
        preferences: dict[str, bool | int | str] | None = None,
    ) -> DeviceConfigSnapshot:
        """Apply supplied health/general fields and return reconciled watch state."""
        self._require_iface()
        wire: dict[str, Variant] = {}
        patch = patch or HealthConfigPatch()
        fields = {
            "health.height_mm": ("q", patch.height_mm),
            "health.weight_dag": ("q", patch.weight_dag),
            "health.tracking_enabled": ("b", patch.tracking_enabled),
            "health.activity_insights_enabled": ("b", patch.activity_insights_enabled),
            "health.sleep_insights_enabled": ("b", patch.sleep_insights_enabled),
            "health.age": ("y", patch.age),
            "health.gender": ("y", patch.gender),
            "health.hrm.enabled": ("b", patch.hrm_enabled),
            "health.hrm.measurement_interval": ("y", patch.hrm_measurement_interval),
            "health.hrm.during_activity": ("b", patch.hrm_during_activity),
        }
        for key, (signature, value) in fields.items():
            if value is not None:
                wire[key] = Variant(signature, value)
        if patch.distance_units is not None:
            units = {"metric": 0, "imperial": 1}
            if patch.distance_units not in units:
                raise ValueError("distance_units must be 'metric' or 'imperial'")
            wire["health.distance_units"] = Variant("y", units[patch.distance_units])
        if patch.heart_rate_thresholds is not None:
            value = patch.heart_rate_thresholds
            for key, threshold in {
                "resting": value.resting,
                "elevated": value.elevated,
                "maximum": value.maximum,
                "zone1": value.zone_1,
                "zone2": value.zone_2,
                "zone3": value.zone_3,
            }.items():
                wire[f"health.thresholds.{key}"] = Variant("y", threshold)
        for key, value in (preferences or {}).items():
            if isinstance(value, bool):
                wire[f"preference.{key}"] = Variant("b", value)
            elif isinstance(value, int):
                wire[f"preference.{key}"] = Variant("u", value)
            elif isinstance(value, str):
                wire[f"preference.{key}"] = Variant("s", value)
            else:
                raise TypeError(f"unsupported preference value for {key}")
        try:
            raw = await self._iface.call_update_device_config(expected_revision, wire)
        except DBusError as e:
            raise self._translate(e) from e
        return decode_device_config({k: _unwrap(v) for k, v in raw.items()})

    async def reset_device_config_defaults(self, expected_revision: int) -> DeviceConfigSnapshot:
        """Reset observed editable general preferences; health and unknown records are untouched."""
        self._require_iface()
        try:
            raw = await self._iface.call_reset_device_config_defaults(expected_revision)
        except DBusError as e:
            raise self._translate(e) from e
        return decode_device_config({k: _unwrap(v) for k, v in raw.items()})

    async def get_watch_version(self) -> dict:
        """Return the watch's version info as a dict.

        Keys: firmware_version/major/minor/patch/suffix/git_hash, is_recovery,
        recovery_version (if present), board, serial, bt_address, bootloader/
        resource timestamps, language(+version), hardware_platform,
        platform_revision, watch_type, capabilities, is_unfaithful, and
        health_insights_version/javascript_version (if present).
        """
        self._require_iface()
        try:
            raw = await self._iface.call_get_watch_version()
        except DBusError as e:
            raise self._translate(e) from e
        return {k: _unwrap(v) for k, v in raw.items()}

    async def get_watch_color(self) -> dict:
        """Return the watch's color/variant as a dict.

        Keys: protocol_number, js_name, description, watch_type, supports_hrm.
        Raises if the watch reports an error or an unknown color.
        """
        self._require_iface()
        try:
            raw = await self._iface.call_get_watch_color()
        except DBusError as e:
            raise self._translate(e) from e
        return {k: _unwrap(v) for k, v in raw.items()}

    async def screenshot(self) -> bytes:
        """Capture the watch screen and return it as PNG bytes."""
        self._require_iface()
        try:
            data = await self._iface.call_screenshot()
        except DBusError as e:
            raise self._translate(e) from e
        return bytes(data)

    async def set_music_player_info(self, pkg: str, name: str) -> None:
        """Tell the watch which media app is the now-playing source."""
        self._require_iface()
        try:
            await self._iface.call_set_music_player_info(pkg, name)
        except DBusError as e:
            raise self._translate(e) from e

    async def set_music_track(
        self,
        artist: str,
        album: str,
        title: str,
        *,
        track_length_ms: int = 0,
        track_count: int = 0,
        track_number: int = 0,
    ) -> None:
        """Push the current track metadata to the watch."""
        self._require_iface()
        try:
            await self._iface.call_set_music_track(
                artist, album, title, track_length_ms, track_count, track_number
            )
        except DBusError as e:
            raise self._translate(e) from e

    async def set_music_playback_state(
        self,
        *,
        state: int,
        track_position_ms: int = 0,
        play_rate_pct: int = 100,
        shuffle: int = 0,
        repeat: int = 0,
    ) -> None:
        """Push playback state to the watch.

        state: 0=paused 1=playing 2=rewinding 3=fast-forwarding 4=unknown.
        shuffle: 0=unknown 1=off 2=on. repeat: 0=unknown 1=off 2=one 3=all.
        """
        self._require_iface()
        try:
            await self._iface.call_set_music_playback_state(
                state, track_position_ms, play_rate_pct, shuffle, repeat
            )
        except DBusError as e:
            raise self._translate(e) from e

    async def set_music_volume(self, volume_percent: int) -> None:
        """Push the current volume (0-100) to the watch."""
        if not 0 <= volume_percent <= 100:
            raise ValueError(f"volume_percent must be 0-100, got {volume_percent}")
        self._require_iface()
        try:
            await self._iface.call_set_music_volume(volume_percent)
        except DBusError as e:
            raise self._translate(e) from e

    async def reboot_watch(self) -> None:
        """Reboot the watch. It drops the link and the daemon reconnects."""
        self._require_iface()
        try:
            await self._iface.call_reboot_watch()
        except DBusError as e:
            raise self._translate(e) from e

    async def reset_into_recovery(self) -> None:
        """Reboot the watch into its recovery (PRF) firmware."""
        self._require_iface()
        try:
            await self._iface.call_reset_into_recovery()
        except DBusError as e:
            raise self._translate(e) from e

    async def create_core_dump(self) -> None:
        """Trigger a core dump on the watch."""
        self._require_iface()
        try:
            await self._iface.call_create_core_dump()
        except DBusError as e:
            raise self._translate(e) from e

    async def factory_reset(self, *, confirm: bool = False) -> None:
        """Factory-reset the watch. DESTRUCTIVE: wipes all data and unpairs.

        Pass ``confirm=True`` to proceed; otherwise raises (the daemon enforces
        the same guard).
        """
        if not confirm:
            msg = "factory_reset is destructive; pass confirm=True to proceed"
            raise ValueError(msg)
        self._require_iface()
        try:
            await self._iface.call_factory_reset(confirm)
        except DBusError as e:
            raise self._translate(e) from e

    async def forget(self) -> None:
        """Remove the watch's Bluetooth bond (unpair). Re-pairs on next reconnect."""
        self._require_iface()
        try:
            await self._iface.call_forget()
        except DBusError as e:
            raise self._translate(e) from e

    async def reprocess_health_data(self) -> None:
        """Rebuild the derived health tables from the raw stored blobs."""
        self._require_iface()
        try:
            await self._iface.call_reprocess_health_data()
        except DBusError as e:
            raise self._translate(e) from e

    async def reload_config(self) -> None:
        """Ask the daemon to re-read its config file (reconnects if address changed)."""
        self._require_iface()
        try:
            await self._iface.call_reload_config()
        except DBusError as e:
            raise self._translate(e) from e

    async def sync_wellness(self) -> None:
        """Request an immediate configured wellness-provider reconciliation."""
        self._require_iface()
        try:
            await self._iface.call_sync_wellness()
        except DBusError as e:
            raise self._translate(e) from e

    async def get_wellness_sync_status(self) -> dict:
        """Return the current wellness reconciliation status."""
        self._require_iface()
        try:
            raw = await self._iface.call_get_wellness_sync_status()
        except DBusError as e:
            raise self._translate(e) from e
        return {k: _unwrap(v) for k, v in raw.items()}

    async def push_weather(
        self,
        location_name: str,
        current_temp: int,
        current_weather: int,
        today_high: int,
        today_low: int,
        tomorrow_weather: int,
        tomorrow_high: int,
        tomorrow_low: int,
        forecast_short: str = "",
        *,
        is_current_location: bool = True,
        location_key: bytes | None = None,
    ) -> None:
        """Push weather data to the Pebble built-in weather app.

        location_key: 16-byte UUID identifying the location entry. Re-use the
            same bytes to update an existing entry. Defaults to a fixed UUID for
            the current-location slot.
        current_weather / tomorrow_weather: 0=PartlyCloudy, 1=CloudyDay,
            2=LightSnow, 3=LightRain, 4=HeavyRain, 5=HeavySnow, 6=Generic,
            7=Sun, 8=RainAndSnow, 255=Unknown.
        Temperatures are in Celsius.
        """
        self._require_iface()
        if location_key is None:
            # Fixed UUID for the single "current weather" slot so repeated calls
            # update the same entry rather than creating duplicates on the watch.
            location_key = bytes.fromhex("e4c75d6ae95f4b778c3251a1c2b1d5c4")
        if len(location_key) != 16:
            msg = f"location_key must be 16 bytes, got {len(location_key)}"
            raise ValueError(msg)
        try:
            await self._iface.call_push_weather(
                bytes(location_key),
                location_name,
                forecast_short,
                current_temp,
                current_weather,
                today_high,
                today_low,
                tomorrow_weather,
                tomorrow_high,
                tomorrow_low,
                is_current_location,
            )
        except DBusError as e:
            raise self._translate(e) from e

    async def push_weather_forecast(
        self,
        forecast: WeatherForecast,
        *,
        location_key: bytes | None = None,
    ) -> None:
        """Push extended weather using the watch's supported record format.

        Temperatures are Celsius. The same location key replaces the previous
        entry; omitting it uses the original PushWeather current-location slot.
        That default slot sets is_current_location=True in the sent copy only.
        """
        self._require_iface()
        if location_key is None:
            location_key = bytes.fromhex("e4c75d6ae95f4b778c3251a1c2b1d5c4")
            forecast = replace(forecast, is_current_location=True)
        if len(location_key) != 16:
            raise ValueError(f"location_key must be 16 bytes, got {len(location_key)}")
        payload = json.dumps(asdict(forecast), allow_nan=False)
        try:
            await self._iface.call_push_weather_forecast(bytes(location_key), payload)
        except DBusError as e:
            raise self._translate(e) from e

    # ------------------------------------------------------------------ #
    # handler registration (mirrors libpebble_ble's decorators)
    # ------------------------------------------------------------------ #
    def on_app_message(self, fn: AppMessageHandler) -> AppMessageHandler:
        self._msg_handlers.append(fn)
        return fn

    def on_ack(self, fn: AckHandler) -> AckHandler:
        self._ack_handlers.append(fn)
        return fn

    def on_nack(self, fn: NackHandler) -> NackHandler:
        self._nack_handlers.append(fn)
        return fn

    def on_connection_changed(self, fn: ConnectionHandler) -> ConnectionHandler:
        self._conn_handlers.append(fn)
        return fn

    def on_health_data(self, fn: HealthDataHandler) -> HealthDataHandler:
        self._health_handlers.append(fn)
        return fn

    def on_health_profile(self, fn: HealthProfileHandler) -> HealthProfileHandler:
        self._health_profile_handlers.append(fn)
        return fn

    def on_watch_setting(self, fn: WatchSettingHandler) -> WatchSettingHandler:
        self._watch_setting_handlers.append(fn)
        return fn

    def on_device_config_changed(
        self, fn: DeviceConfigChangedHandler
    ) -> DeviceConfigChangedHandler:
        self._device_config_handlers.append(fn)
        return fn

    def on_daemon_config_changed(
        self, fn: DaemonConfigChangedHandler
    ) -> DaemonConfigChangedHandler:
        self._daemon_config_handlers.append(fn)
        return fn

    def on_battery(self, fn: BatteryHandler) -> BatteryHandler:
        self._battery_handlers.append(fn)
        return fn

    def on_music_action(self, fn: MusicActionHandler) -> MusicActionHandler:
        self._music_action_handlers.append(fn)
        return fn

    def on_app_run_state(self, fn: AppRunStateHandler) -> AppRunStateHandler:
        self._app_run_state_handlers.append(fn)
        return fn

    def on_install_progress(
        self, fn: InstallProgressHandler
    ) -> InstallProgressHandler:
        """Register a handler receiving acknowledged and total PBW payload bytes."""
        self._install_progress_handlers.append(fn)
        return fn

    def on_firmware_progress(
        self, fn: InstallProgressHandler
    ) -> InstallProgressHandler:
        """Register a handler receiving acknowledged and total firmware payload bytes."""
        self._firmware_progress_handlers.append(fn)
        return fn

    def on_installed_apps_changed(
        self, fn: InstalledAppsChangedHandler
    ) -> InstalledAppsChangedHandler:
        """Register a handler for changes to the retained app registry."""
        self._installed_apps_handlers.append(fn)
        return fn

    # ------------------------------------------------------------------ #
    # signal dispatch (D-Bus -> local handlers)
    # ------------------------------------------------------------------ #
    def _dispatch_app_message(self, app_uuid: str, data: dict) -> None:
        # data is {int: [tag, Variant]}; unwrap variants, then decode to the
        # plain int/str/bytes an app expects.
        unwrapped = {k: (tag, v.value) for k, (tag, v) in data.items()}
        decoded = decode_data_dict(unwrapped)
        for h in self._msg_handlers:
            _safe(h, app_uuid, decoded)

    def _dispatch_ack(self, txn: int) -> None:
        for h in self._ack_handlers:
            _safe(h, txn)

    def _dispatch_device_config_changed(self, revision: int, state: str) -> None:
        try:
            parsed = DeviceConfigState(state)
        except ValueError:
            parsed = DeviceConfigState.INVALID
        for handler in self._device_config_handlers:
            _safe(handler, revision, parsed)

    def _dispatch_daemon_config_changed(self, revision: int) -> None:
        for handler in self._daemon_config_handlers:
            _safe(handler, revision)

    def _dispatch_nack(self, txn: int) -> None:
        for h in self._nack_handlers:
            _safe(h, txn)

    def _dispatch_connection(self, connected: bool) -> None:
        for h in self._conn_handlers:
            _safe(h, connected)

    def _dispatch_health_data(
        self,
        tag: int,
        app_uuid: bytes,
        session_timestamp: int,
        items_left: int,
        crc: int,
        item_type: int,
        item_size: int,
        data: bytes,
    ) -> None:
        for h in self._health_handlers:
            _safe(h, tag, app_uuid, session_timestamp, items_left, crc, item_type, item_size, data)

    def _dispatch_health_profile(self, profile) -> None:
        decoded = {k: _unwrap(v) for k, v in profile.items()}
        for h in self._health_profile_handlers:
            _safe(h, decoded)

    def _dispatch_watch_setting(self, key: str, value) -> None:
        unwrapped = _unwrap(value)
        for h in self._watch_setting_handlers:
            _safe(h, key, unwrapped)

    def _dispatch_battery(self, level: int) -> None:
        value = None if level < 0 else int(level)
        for h in self._battery_handlers:
            _safe(h, value)

    def _dispatch_app_run_state(self, uuid: str, running: bool) -> None:
        for h in self._app_run_state_handlers:
            _safe(h, uuid, bool(running))

    def _dispatch_music_action(self, action: str) -> None:
        for h in self._music_action_handlers:
            _safe(h, action)

    def _dispatch_install_progress(self, transferred_bytes: int, total_bytes: int) -> None:
        for h in self._install_progress_handlers:
            _safe(h, int(transferred_bytes), int(total_bytes))

    def _dispatch_firmware_progress(self, transferred_bytes: int, total_bytes: int) -> None:
        for h in self._firmware_progress_handlers:
            _safe(h, int(transferred_bytes), int(total_bytes))

    def _dispatch_installed_apps_changed(self) -> None:
        for handler in self._installed_apps_handlers:
            _safe(handler)

    # ------------------------------------------------------------------ #
    def _require_iface(self):
        if self._iface is None:
            msg = "not connected to the daemon; call connect() first"
            raise RuntimeError(msg)
        return self._iface

    @staticmethod
    def _translate(e: DBusError) -> Exception:
        if e.type and e.type.endswith(".NotConnected"):
            return NotConnectedError("watch is not connected")
        return e


def _unwrap(value):
    """Unwrap a dbus_fast Variant to its plain Python value (recursively)."""
    if isinstance(value, Variant):
        return _unwrap(value.value)
    return value


def _wrap(tag: str, payload) -> Variant:
    if tag in ("u8", "u16", "u32", "uint"):
        return Variant("u", int(payload) & 0xFFFFFFFF)
    if tag in ("i8", "i16", "i32", "int"):
        return Variant("i", int(payload))
    if tag == "str":
        return Variant("s", str(payload))
    if tag == "bytes":
        return Variant("ay", bytes(payload))
    msg = f"cannot wrap unknown tag {tag!r}"
    raise ValueError(msg)


def _safe(fn, *args) -> None:
    """Run a user handler, swallowing exceptions so one bad handler can't kill
    the signal pump. (Mirrors libpebble_ble's try/except around handlers.)"""
    try:
        result = fn(*args)
        if asyncio.iscoroutine(result):
            asyncio.ensure_future(result)  # noqa: RUF006
    except Exception:  # noqa: BLE001
        import traceback

        traceback.print_exc()
