"""Auto-update scheduler with gradual rollout support."""

import asyncio
import ipaddress
import json
import math
import logging
from datetime import date, datetime, time, timedelta, timezone
from typing import Callable, Optional
from zoneinfo import ZoneInfo

from . import database as db
from .firmware_policy import (
    classify_device_version,
    extract_version_from_filename as policy_extract_version_from_filename,
    parse_version as policy_parse_version,
)
from . import rollout_gate
from . import services
from .core.gates import MaintenanceSchedule, firmware_window_cutoff
from .services import format_temperature

logger = logging.getLogger(__name__)


def _weather_datetime(value):
    try:
        date.fromisoformat(value)
    except ValueError:
        pass
    else:
        raise ValueError("Weather timestamp must include a time of day")
    parsed = datetime.fromisoformat(value)
    if parsed.tzinfo is None:
        return parsed.replace(tzinfo=timezone.utc)
    return parsed.astimezone(timezone.utc)


# Do not start new scheduled jobs when the window has this many minutes or less remaining.
SCHEDULE_END_BUFFER_MINUTES = 15
QUEUE_CUTOFF_HOLD = "Firmware admission cutoff has passed"
_WINDOW_SETTINGS = (
    "schedule_days", "schedule_start_hour", "schedule_end_hour",
    "timezone", "schedule_timezone", "firmware_window_ramp_minutes",
)

# A confirmed-working device only counts toward clearing its family's Firmware
# Hold if it was seen this recently. One generous poll-day — a stale device that
# hasn't reported in proves nothing about the firmware's current health.
CONFIRMED_SEEN_WITHIN = timedelta(hours=24)

_DAY_INDEX = {"mon": 0, "tue": 1, "wed": 2, "thu": 3, "fri": 4, "sat": 5, "sun": 6}
_FIRMWARE_SELECTION_KEYS = {
    "tna-30x": "selected_firmware_30x",
    "tna-303l": "selected_firmware_303l",
    "tns-100": "selected_firmware_tns100",
}

_UNSET = object()


def _resolved_failure_recovery_ip(window_key) -> Optional[str]:
    """Return the latest prior resolved failure that has no later success record."""
    if not isinstance(window_key, (list, tuple)) or len(window_key) != 2:
        return None
    try:
        current_day = datetime.fromisoformat(window_key[1]).date()
        with db.get_db() as conn:
            stops = conn.execute(
                "SELECT window_key, device_ip, resolved_at FROM firmware_window_stops "
                "WHERE resolved_at IS NOT NULL ORDER BY resolved_at DESC, stopped_at DESC"
            ).fetchall()
            for stop in stops:
                try:
                    prior_key = json.loads(stop["window_key"])
                    prior_day = (
                        datetime.fromisoformat(prior_key[1]).date()
                        if isinstance(prior_key, list) and len(prior_key) == 2 else None
                    )
                except (TypeError, ValueError, json.JSONDecodeError):
                    continue
                if prior_day is None or prior_key[0] != window_key[0] or prior_day >= current_day:
                    continue
                verified = conn.execute(
                    "SELECT 1 FROM device_update_history "
                    "WHERE ip = ? AND status = 'success' AND completed_at > ? LIMIT 1",
                    (stop["device_ip"], stop["resolved_at"]),
                ).fetchone()
                return None if verified else stop["device_ip"]
    except Exception:
        raise
    return None


def _scheduled_freeze_hold_reason(now: datetime) -> Optional[str]:
    """Return a read-only freeze hold for the supplied admission time."""
    freeze = db.is_in_freeze_window(now.isoformat())
    if freeze:
        return f"Maintenance freeze: {freeze['name']}"
    return None


def _scheduled_failure_hold_reason(window_key) -> Optional[str]:
    """Return the shared firmware-stop admission hold."""
    if not window_key:
        return None
    try:
        if db.get_firmware_window_stop(window_key):
            return "This maintenance window stopped after a device failure"
        unresolved = db.get_unresolved_firmware_window_stops()
    except Exception:
        return "Could not verify firmware failure stops"
    if unresolved:
        stop = unresolved[0]
        return (
            f"Firmware queue stopped at {stop.get('device_ip', 'a device')}; "
            "resolve the failure before a later window"
        )
    return None


def _missing_serial_recovery_reason(ip: str, entry: dict, window_key) -> Optional[str]:
    """Explain why a current target cannot use read-only recovery without a saved serial."""
    if not entry.get("verify_recovery_if_current"):
        return None
    stop = db.get_latest_resolved_firmware_window_stop(ip, window_key)
    if stop and not stop.get("expected_serial"):
        return (
            f"Cannot verify {ip}: the prior failure has no saved serial, "
            "and the device already reports the target firmware"
        )
    return None


def _parse_schedule_days(schedule_days) -> set[int]:
    """Convert schedule_days (csv string or list) to a set of weekday integers."""
    if not schedule_days:
        return set()
    if isinstance(schedule_days, str):
        parts = [d.strip().lower() for d in schedule_days.split(",")]
    else:
        parts = [str(d).strip().lower() for d in schedule_days]
    return {_DAY_INDEX[p] for p in parts if p in _DAY_INDEX}


def upcoming_window_starts(
    now: datetime,
    schedule_days,
    start_hour: int,
    end_hour: int,
    count: int = 1,
    earliest_after: Optional[datetime] = None,
) -> list[datetime]:
    """Return the next `count` maintenance-window start datetimes after `now`.

    A window "starts" at `start_hour` on any day whose weekday is in
    `schedule_days`. Today's window counts if it has not yet ended (i.e.
    `now.hour < end_hour`); the start it returns is then clamped to `now`
    when we're already inside the window. Overnight windows use the day of
    their start. An end hour of zero is midnight on the following day when
    the window starts later in the day.

    `earliest_after` lets callers push the answer past a hold/freeze clear
    date (e.g. the new-firmware Firmware Hold).
    """
    active_days = _parse_schedule_days(schedule_days)
    if not active_days:
        return []

    floor = max(now, earliest_after) if earliest_after else now
    results: list[datetime] = []
    for offset in range(0, 60):
        candidate_date = floor.date() + timedelta(days=offset)
        if candidate_date.weekday() not in active_days:
            continue
        window_start = datetime.combine(
            candidate_date,
            datetime.min.time().replace(hour=start_hour),
            tzinfo=floor.tzinfo,
        )
        window_end_date = candidate_date + timedelta(days=1) if start_hour > end_hour else candidate_date
        window_end = datetime.combine(
            window_end_date,
            datetime.min.time().replace(hour=end_hour),
            tzinfo=floor.tzinfo,
        )
        if window_end <= floor:
            continue
        results.append(max(window_start, floor))
        if len(results) >= count:
            break
    return results


def next_window_start_after(
    window_key, schedule_days, start_hour: int, end_hour: int, timezone_name: str,
) -> Optional[datetime]:
    """Return the first enabled window start after this window's local start date."""
    try:
        if not isinstance(window_key, (list, tuple)) or len(window_key) != 2:
            return None
        start_date = datetime.fromisoformat(window_key[1]).date()
        zone = ZoneInfo(timezone_name)
        active_days = _parse_schedule_days(schedule_days)
        parts = (
            [day.strip().lower() for day in schedule_days.split(",")]
            if isinstance(schedule_days, str)
            else [str(day).strip().lower() for day in schedule_days]
        )
        if any(day not in _DAY_INDEX for day in parts):
            return None
        if not active_days or not (0 <= start_hour <= 23 and 0 <= end_hour <= 23):
            return None
        for offset in range(1, 61):
            candidate_date = start_date + timedelta(days=offset)
            if candidate_date.weekday() in active_days:
                return datetime(
                    candidate_date.year, candidate_date.month, candidate_date.day,
                    start_hour, tzinfo=zone,
                )
    except (TypeError, ValueError, OverflowError, KeyError):
        return None
    return None


def _deferral_report(deferred_count, deferral_reasons, success_count, settings, window_key):
    """Build the operator report for a queue that deferred one or more devices."""
    reasons = set((deferral_reasons or {}).values())
    reason_text = []
    if "cutoff_reached" in reasons:
        reason_text.append(
            "the firmware admission cutoff for this target has passed. "
            "Changing window hours does not reset it."
        )
    if "timing_unavailable" in reasons:
        reason_text.append("Firmware window timing is unavailable. Scheduled writes remain blocked.")
    if "window_closed" in reasons:
        reason_text.append("The maintenance window is closed.")
    if not reason_text:
        reason_text.append("The scheduled update was deferred.")

    start = next_window_start_after(
        window_key,
        settings.get("schedule_days", ""),
        _as_int(settings.get("schedule_start_hour", "3"), 3),
        _as_int(settings.get("schedule_end_hour", "4"), 4),
        settings.get("timezone", "America/Chicago"),
    )
    if start:
        next_text = f"{start.strftime('%d %b %Y, %H:%M')} {start.tzinfo.key}"
    else:
        next_text = "unavailable"
    updated_label = "device" if success_count == 1 else "devices"
    deferred_label = "device" if deferred_count == 1 else "devices"
    if success_count:
        lead = f"{success_count} {updated_label} updated. {deferred_count} {deferred_label} deferred: "
    else:
        lead = f"No devices updated. All {deferred_count} {deferred_label} deferred: "
    return f"{lead}{' '.join(reason_text)} Next scheduled window: {next_text}."


def _parse_version(version: str) -> tuple:
    """Parse version string into tuple for comparison.

    Handles formats like '1.12.3.54970' or '1.12.3.r54970'.
    Returns tuple of integers for comparison.
    """
    return policy_parse_version(version)


def _extract_version_from_filename(filename: str) -> str:
    """Extract normalized version from a firmware filename.

    Mirrors `app._extract_version_from_filename`; keep the two in sync.
    See that copy for why the regex must match the bare `tns-` prefix.
    """
    return policy_extract_version_from_filename(filename)


def _firmware_type_for_model(model: Optional[str]) -> str:
    """Map a device model to its firmware family."""
    if not model:
        return "tna-30x"
    model_lower = model.lower()
    if model_lower.startswith("tns-100"):
        return "tns-100"
    if model_lower.startswith("tna-303l"):
        return "tna-303l"
    return "tna-30x"


def _seen_within(last_seen: Optional[str], cutoff: datetime) -> bool:
    """True if `last_seen` (ISO) is at or after `cutoff` (an aware-UTC datetime).

    Stored timestamps may be naive UTC (container clock) — treat them as UTC so
    the comparison is absolute. Missing/unparseable -> False (fail-closed)."""
    if not last_seen:
        return False
    try:
        dt = datetime.fromisoformat(last_seen)
    except (ValueError, TypeError):
        return False
    if dt.tzinfo is None:
        dt = dt.replace(tzinfo=timezone.utc)
    return dt >= cutoff


def _device_needs_update(
    current_version: str,
    target_version: str,
    allow_downgrade: bool,
    last_update_iso: Optional[str] = None,
    cooldown_days: int = 0,
) -> bool:
    """Return True when a device should be included in a rollout."""
    if not target_version:
        return False
    if target_version == "__unknown__":
        return True

    if _device_cooldown_reason(last_update_iso, cooldown_days):
        return False

    return classify_device_version(current_version, target_version, allow_downgrade).needs_update


def _stored_timestamp_clock(value: str, evaluation_time: Optional[datetime] = None) -> tuple[datetime, datetime]:
    """Evaluate naive stored timestamps in host-local time and aware ones in their zone."""
    stored = datetime.fromisoformat(value)
    if evaluation_time is None:
        now = datetime.now(stored.tzinfo) if stored.tzinfo else datetime.now()
    elif stored.tzinfo is None:
        now = evaluation_time.astimezone().replace(tzinfo=None)
    else:
        now = evaluation_time.astimezone(stored.tzinfo)
    return stored, now


def _device_cooldown_reason(last_update_iso: Optional[str], cooldown_days: int, evaluation_time: Optional[datetime] = None) -> Optional[str]:
    """Return the queue hold reason when an otherwise-behind device is cooling down."""
    if cooldown_days <= 0 or not last_update_iso:
        return None
    try:
        last_update = datetime.fromisoformat(last_update_iso)
        now = datetime.now() if evaluation_time is None else evaluation_time.astimezone().replace(tzinfo=None)
        if now - last_update < timedelta(days=cooldown_days):
            return f"Device is in the {cooldown_days}-day firmware update cooldown"
    except (ValueError, TypeError):
        pass
    return None


def _known_firmware_family(model: Optional[str]) -> Optional[str]:
    """Return the supported firmware family, or None for an unknown model."""
    if not model:
        return None
    normalized = model.strip().lower()
    if normalized.startswith("tns-100"):
        return "tns-100"
    if normalized.startswith("tna-303l"):
        return "tna-303l"
    if normalized.startswith(("tna-301", "tna-302", "tna-303x")):
        return "tna-30x"
    return None


def _normalized_ip(ip: str) -> tuple[int, int]:
    """Sort IPv4 and IPv6 addresses by numeric value, independent of spelling."""
    address = ipaddress.ip_address(ip.strip())
    return address.version, int(address)


def _scheduled_window_bounds(schedule: MaintenanceSchedule, now: datetime):
    """Return the active or next window bounds and a probe inside that window."""
    if now.tzinfo is None or now.utcoffset() is None or not schedule.days:
        return None
    try:
        zone = ZoneInfo(schedule.tz) if schedule.tz else now.tzinfo
        local_now = now.astimezone(zone)
    except Exception:
        return None
    settings = {
        "schedule_days": ",".join(day for day, index in _DAY_INDEX.items() if index in schedule.days),
        "schedule_start_hour": schedule.start_hour,
        "schedule_end_hour": schedule.end_hour,
        "schedule_timezone": schedule.tz,
    }
    active_key = rollout_gate.firmware_window_key(settings, local_now)
    if active_key:
        start_date = date.fromisoformat(active_key[1])
        end_date = start_date + timedelta(days=1) if schedule.end_hour <= schedule.start_hour else start_date
        start = datetime.combine(start_date, time(schedule.start_hour), tzinfo=zone)
        end = datetime.combine(end_date, time(schedule.end_hour), tzinfo=zone)
        return active_key, start, end, local_now

    now_utc = local_now.astimezone(timezone.utc)
    for offset in range(0, 15):
        start_date = local_now.date() + timedelta(days=offset)
        if start_date.weekday() not in schedule.days:
            continue
        end_date = start_date + timedelta(days=1) if schedule.end_hour <= schedule.start_hour else start_date
        start = datetime.combine(start_date, time(schedule.start_hour), tzinfo=zone)
        end = datetime.combine(end_date, time(schedule.end_hour), tzinfo=zone)
        if start.astimezone(timezone.utc) <= now_utc:
            continue
        probe = start + timedelta(seconds=1)
        window_key = rollout_gate.firmware_window_key(settings, probe)
        if window_key:
            return window_key, start, end, probe
    return None


def _firmware_window_admission_timing(
    family: str,
    artifact: str,
    schedule: MaintenanceSchedule,
    now: datetime,
    window_key,
    ramp_minutes: list[int],
):
    """Resolve timing without writing; admission and preview use this decision."""
    target_sha256 = db.get_firmware_sha256(artifact) if artifact else None
    if not target_sha256:
        raise ValueError(f"Firmware artifact hash is unavailable for {family}")
    with db.get_db() as conn:
        prior = conn.execute(
            "SELECT ordinal, last_window_key, cutoff_utc FROM firmware_window_timing "
            "WHERE family = ? AND target_sha256 = ?",
            (family, target_sha256),
        ).fetchone()
    encoded_key = json.dumps(list(window_key), separators=(",", ":"))
    same_window = bool(prior and prior["last_window_key"] == encoded_key)
    ordinal = int(prior["ordinal"]) if same_window else (int(prior["ordinal"]) + 1 if prior else 1)
    stored_cutoff = prior["cutoff_utc"] if same_window else None
    cutoff = firmware_window_cutoff(schedule, now, ordinal, ramp_minutes, stored_cutoff)
    if cutoff is None:
        raise ValueError(f"Firmware cutoff is invalid for {family}")
    return family, target_sha256, cutoff, encoded_key, ordinal


def _queue_order_key(item: dict, recovery_ip: Optional[str] = None):
    """Return the serial queue order shared by admission and preview."""
    return (
        0 if item["ip"] == recovery_ip else 1,
        {"cpe": 0, "ap": 1, "switch": 2}[item["device_type"]],
        _normalized_ip(item["ip"]),
        _normalized_ip(item["parent_ip"]) if item.get("parent_ip") else (0, 0),
    )


def _as_int(value, default: int) -> int:
    """Parse int with fallback for malformed persisted settings."""
    try:
        return int(str(value))
    except (TypeError, ValueError):
        return default


def _as_float(value, default: float) -> float:
    """Parse float with fallback for malformed persisted settings."""
    try:
        return float(str(value))
    except (TypeError, ValueError):
        return default


def _cpe_auth_block_reason(parent_ip: str, cpe_ip: str, status: str) -> str:
    """Build the operator-visible hold reason from structured CPE details."""
    return (
        f"CPE {cpe_ip} under AP {parent_ip} failed the fresh login check "
        f"({status}); this wave is held"
    )


_scheduler: Optional["AutoUpdateScheduler"] = None


class AutoUpdateScheduler:
    """Background service that checks schedule and triggers firmware updates."""

    STATES = (
        "disabled",
        "idle",
        "waiting",
        "running",
        "blocked_weather",
        "blocked_time",
        "blocked_no_firmware",
        "blocked_all_current",
        "blocked_firmware_hold",
    )

    def __init__(
        self, broadcast_func: Callable, start_update_func: Callable, check_interval: int = 60,
        *, utc_clock: Callable[[], datetime] = lambda: datetime.now(timezone.utc),
    ):
        self.broadcast_func = broadcast_func
        self.start_update_func = start_update_func
        self.check_interval = check_interval
        self._utc_clock = utc_clock

        self._running = False
        self._task: Optional[asyncio.Task] = None
        self._weather_task: Optional[asyncio.Task] = None
        self._state = "disabled"
        self._block_reason: Optional[str] = None
        self._weather_info: Optional[dict] = None
        self._weather_attempt_state = "not_attempted"
        self._weather_last_attempt = None
        self._weather_last_success = None
        self._weather_failure_reason = None
        self._weather_next_retry = None
        self._weather_location = None
        self._weather_attempt_count = 0
        self._weather_window_timezone = None
        self._last_run_result: Optional[str] = None
        self._last_run_time: Optional[str] = None
        self._deferral_window_key = None
        self._deferral_timezone = None
        self._deferral_targets: dict[str, str] = {}
        self._all_deferred = False
        self._current_job_id: Optional[str] = None
        self._check_lock = asyncio.Lock()
        self._queue_job_context: dict[str, dict] = {}
        # Human-readable note when a family's Firmware Hold was cleared early
        # because a device is confirmed working on the new firmware (None when no
        # early clear is in effect).
        self._hold_clear_reason: Optional[str] = None

    @staticmethod
    def _firmware_changed(rollout: dict, fw_30x: str, fw_303l: str, fw_tns100: str) -> bool:
        """Return True if any selected firmware differs from the rollout's stored firmware."""
        if rollout["firmware_file"] != fw_30x:
            return True
        if (fw_303l or "") != (rollout.get("firmware_file_303l") or ""):
            return True
        if (fw_tns100 or "") != (rollout.get("firmware_file_tns100") or ""):
            return True
        return False

    async def start(self):
        """Start the scheduler check loop."""
        if self._running:
            return
        self._restore_deferral()
        self._running = True
        self._task = asyncio.create_task(self._check_loop())
        logger.info(f"Auto-update scheduler started (interval: {self.check_interval}s)")
        # Fetch weather eagerly so the header shows temperature immediately. Keep
        # the handle so stop() can cancel it — otherwise the fire-and-forget task
        # can outlive the scheduler (e.g. in tests, leaving "Task was destroyed but
        # it is pending" warnings at loop teardown).
        self._weather_task = asyncio.create_task(self._weather_loop())

    def _restore_deferral(self):
        saved = db.get_latest_scheduled_deferral()
        if not saved or saved["failed_count"] != 0 or saved["cancelled_count"] != 0:
            return
        try:
            details, encoded_key = saved["completion_details"].rsplit(" | window_key=", 1)
            summary, encoded_targets = details.rsplit(" | targets=", 1)
            targets = json.loads(encoded_targets)
            if not isinstance(targets, dict) or not targets or any(
                family not in _FIRMWARE_SELECTION_KEYS or not isinstance(file, str) or not file
                for family, file in targets.items()
            ):
                return
            window_key = json.loads(encoded_key)
            if (not summary.strip() or not isinstance(window_key, list) or len(window_key) != 2
                    or window_key[0] != "firmware"
                    or date.fromisoformat(window_key[1]).isoformat() != window_key[1]):
                return
            zone = ZoneInfo(saved["timezone"])
            datetime.fromisoformat(saved["completed_at"])
            devices = json.loads(saved["devices_json"])
            if not isinstance(devices, dict) or not all(isinstance(device, dict) for device in devices.values()):
                return
            reasons = {}
            for ip, device in devices.items():
                reason = device.get("deferral_reason")
                message = device.get("deferral_message")
                if reason is None and message is None:
                    continue
                if (reason not in ("cutoff_reached", "timing_unavailable", "window_closed")
                        or not isinstance(message, str) or not message.strip()):
                    return
                reasons[ip] = reason
            success_count = saved["success_count"]
            if not reasons or not isinstance(success_count, int) or success_count < 0:
                return
        except (AttributeError, IndexError, KeyError, TypeError, ValueError):
            return

        settings = db.get_all_settings() | {"timezone": zone.key}
        if any(settings.get(_FIRMWARE_SELECTION_KEYS[family]) != file for family, file in targets.items()):
            return
        start = _as_int(settings.get("schedule_start_hour", "3"), 3)
        end = _as_int(settings.get("schedule_end_hour", "4"), 4)
        next_start = next_window_start_after(window_key, settings.get("schedule_days", ""), start, end, zone.key)
        if next_start and datetime.now(zone) >= next_start:
            return

        report = _deferral_report(len(reasons), reasons, success_count, settings, window_key)
        self._deferral_window_key = tuple(window_key)
        self._deferral_timezone = zone.key
        self._deferral_targets = targets
        self._all_deferred = success_count == 0
        self._last_run_time = saved["completed_at"]
        self._last_run_result = report
        self._block_reason = report
        self._state = "waiting"

    def _deferral_target_changed(self, settings):
        return any(
            settings.get(_FIRMWARE_SELECTION_KEYS[family]) != file
            for family, file in self._deferral_targets.items()
        )

    def _deferral_next_start(self, days, start_hour, end_hour, timezone_name):
        if self._deferral_window_key:
            return next_window_start_after(
                self._deferral_window_key, days, start_hour, end_hour,
                self._deferral_timezone or timezone_name,
            )
        return None

    def _target_deferred(self, family, filename):
        return self._all_deferred and filename == self._deferral_targets.get(family)

    def _clear_deferral(self):
        if self._deferral_window_key is None:
            return
        if self._block_reason == self._last_run_result:
            self._block_reason = None
        self._last_run_result = None
        self._deferral_window_key = None
        self._deferral_timezone = None
        self._deferral_targets = {}
        self._all_deferred = False

    async def _weather_loop(self):
        while self._running:
            try:
                await self._refresh_weather_if_due()
            except Exception:
                logger.exception("Scheduler weather refresh failed")
            await asyncio.sleep(1)

    async def _refresh_weather_if_due(self):
        settings = db.get_all_settings()
        if settings.get("weather_check_enabled") != "true":
            return
        location = settings.get("zip_code", "")
        if location != self._weather_location:
            self._weather_location = location
            self._weather_info = None
            self._weather_last_success = None
            self._weather_attempt_count = 0
            self._weather_failure_reason = None
            self._weather_next_retry = None
        now = self._utc_clock()
        if self._weather_next_retry is not None and now < self._weather_next_retry:
            return

        self._weather_attempt_state = "fetching"
        self._weather_last_attempt = now
        try:
            async with asyncio.timeout(30):
                _, data = await services.check_weather_ok(location or None)
            received = self._utc_clock()
            if not isinstance(data, dict) or not data.get("time"):
                raise ValueError("Weather observation time is unavailable")
            observed = _weather_datetime(data["time"])
            lifetime = timedelta(minutes=15)
            expiry = min(observed + lifetime, received + lifetime)
            temperature = data.get("temperature_c")
            if (observed > received or received >= expiry
                    or not isinstance(temperature, (int, float)) or not math.isfinite(temperature)):
                raise ValueError("Weather reading is stale or invalid")
        except Exception as exc:
            self._weather_attempt_state = "failed"
            self._weather_attempt_count += 1
            self._weather_failure_reason = str(exc) or "Weather request timed out"
            delay = (1, 2, 5, 15)[min(self._weather_attempt_count - 1, 3)]
            self._weather_next_retry = self._utc_clock() + timedelta(minutes=delay)
        else:
            self._weather_info = {
                **data, "time": observed.isoformat(), "fetched_at": received.isoformat(),
                "expires_at": expiry.isoformat(),
            }
            self._weather_last_success = received
            self._weather_attempt_state = "succeeded"
            self._weather_attempt_count = 0
            self._weather_failure_reason = None
            self._weather_next_retry = expiry
        await self._broadcast_status()

    async def stop(self):
        """Stop the scheduler."""
        self._running = False
        for task in (self._task, self._weather_task):
            if task:
                task.cancel()
                try:
                    await task
                except asyncio.CancelledError:
                    pass
        self._weather_task = None
        logger.info("Auto-update scheduler stopped")

    async def force_check(self):
        """Force immediate re-evaluation of scheduler state."""
        try:
            await self._check_and_run()
        except Exception as e:
            logger.exception(f"Forced scheduler check error: {e}")
        await self._broadcast_status()

    async def _check_loop(self):
        """Main loop: check every interval."""
        while self._running:
            try:
                await self._check_and_run()
            except Exception as e:
                logger.exception(f"Scheduler check error: {e}")
            await asyncio.sleep(self.check_interval)

    async def _check_and_run(self):
        """Serialize scheduler ticks so one window cannot admit duplicate jobs."""
        async with self._check_lock:
            while await self._check_and_run_locked() is True:
                pass

    async def _check_and_run_locked(self):
        """Evaluate admission and request a restart if the window settings change."""
        settings = db.get_all_settings()
        schedule_enabled = settings.get("schedule_enabled")
        report_cleared = self._deferral_target_changed(settings)
        if report_cleared:
            self._clear_deferral()

        if schedule_enabled != "true":
            if self._state != "disabled" or report_cleared:
                logger.info(f"Scheduler disabled (schedule_enabled={schedule_enabled!r})")
                self._state = "disabled"
                self._block_reason = None
                await self._broadcast_status()
            return

        if self._current_job_id is not None:
            return

        if not self._scheduled_admission_allowed():
            await self._broadcast_status()
            return

        tz_str = settings.get("timezone", "auto")
        if tz_str == "auto":
            tz_str = await services.get_timezone()

        time_ok, time_result = await services.validate_time_sources(tz_str)
        if not time_ok:
            # Fall back to system clock with a warning instead of hard-blocking
            from zoneinfo import ZoneInfo
            try:
                tz = ZoneInfo(tz_str)
            except Exception:
                tz = ZoneInfo("America/Chicago")
            now = self._utc_clock().astimezone(tz)
            # Only hard-block if the error is clock drift (not just unreachable)
            if "drift" in str(time_result).lower():
                self._state = "blocked_time"
                self._block_reason = str(time_result)
                db.log_schedule_event("blocked_time", self._block_reason)
                logger.warning(f"Scheduler blocked: {self._block_reason}")
                await self._broadcast_status()
                return
            # External time unreachable — use system clock with degraded confidence
            logger.warning(f"Time source unavailable ({time_result}), falling back to system clock")
            if self._state == "blocked_time":
                db.log_schedule_event("time_fallback", "Using system clock — external time source unavailable")
        else:
            now = time_result
        clock_at_validation = self._utc_clock()
        logger.info(f"Time validation: {'passed' if time_ok else 'degraded (system clock)'}")

        schedule_days = [d.strip() for d in settings.get("schedule_days", "").split(",") if d.strip()]
        start_hour = _as_int(settings.get("schedule_start_hour", "3"), 3)
        end_hour = _as_int(settings.get("schedule_end_hour", "4"), 4)
        next_start = self._deferral_next_start(schedule_days, start_hour, end_hour, tz_str)
        if next_start and now.astimezone(next_start.tzinfo) >= next_start:
            self._clear_deferral()
            report_cleared = True

        environment_hold = _scheduled_freeze_hold_reason(now)
        if environment_hold:
            if self._state != "frozen" or report_cleared:
                self._state = "frozen"
                self._block_reason = environment_hold
                db.log_schedule_event("frozen", self._block_reason)
                logger.info("Scheduler frozen or held: %s", environment_hold)
                await self._broadcast_status()
            return

        allow_downgrade = settings.get("allow_downgrade", "false") == "true"

        current_day = now.strftime("%a").lower()
        current_hour = now.hour

        logger.info(
            f"Schedule check: day={current_day} (in {schedule_days}?), hour={current_hour} (in {start_hour}-{end_hour}?)"
        )

        if not services.is_in_schedule_window(current_hour, current_day, schedule_days, start_hour, end_hour):
            if self._state != "idle" or report_cleared:
                logger.info(
                    f"Outside maintenance window (day={current_day}, hour={current_hour}), setting state to idle"
                )
                self._state = "idle"
                self._block_reason = None
                await self._broadcast_status()
            return

        logger.info(f"Inside maintenance window! day={current_day}, hour={current_hour}, window={start_hour}-{end_hour}")

        minutes_until_end = services.minutes_until_window_end(now, start_hour, end_hour)
        if minutes_until_end <= SCHEDULE_END_BUFFER_MINUTES:
            self._state = "waiting"
            self._block_reason = "Too close to maintenance window end"
            await self._broadcast_status()
            return

        self._weather_window_timezone = now.tzinfo
        if await self._hold_for_current_weather():
            return

        fw_30x = settings.get("selected_firmware_30x", "")
        if self._firmware_admission_reason(settings):
            self._state = "blocked_no_firmware"
            self._block_reason = self._firmware_admission_reason(settings)
            await self._broadcast_status()
            return

        fw_303l = settings.get("selected_firmware_303l", "")
        fw_tns100 = settings.get("selected_firmware_tns100", "")
        return await self._run_derived_queue(
            settings, now, schedule_days, start_hour, end_hour, tz_str,
            fw_30x, fw_303l, fw_tns100, allow_downgrade,
            clock_at_validation=clock_at_validation, weather_hold=self._hold_for_current_weather,
        )

    async def _run_derived_queue(
        self, settings, now, schedule_days, start_hour, end_hour,
        timezone_name, fw_30x, fw_303l, fw_tns100, allow_downgrade,
        *, clock_at_validation=None, weather_hold=None,
    ):
        """Admit the selected firmware queue under its persisted family cutoffs."""
        clock_at_start = clock_at_validation or self._utc_clock()
        window_key = rollout_gate.firmware_window_key({
            "schedule_days": ",".join(schedule_days),
            "schedule_start_hour": start_hour,
            "schedule_end_hour": end_hour,
            "schedule_timezone": timezone_name,
        }, now)
        if window_key is None:
            self._state = "waiting"
            self._block_reason = "Maintenance window identity is invalid"
            await self._broadcast_status()
            return

        try:
            recovery_ip = _resolved_failure_recovery_ip(window_key)
        except Exception as exc:
            logger.warning("Could not read resolved firmware stop; holding queue: %s", exc)
            self._state = "blocked_safety"
            self._block_reason = "Could not verify the previously failed device"
            await self._broadcast_status()
            return

        environment_hold = _scheduled_failure_hold_reason(window_key)
        if environment_hold:
            self._state = "blocked_safety"
            self._block_reason = environment_hold
            await self._broadcast_status()
            return

        queue, state, reason = self._queue_admission_decision(
            settings, allow_downgrade, recovery_ip, window_key,
        )
        if state:
            self._state, self._block_reason = state, reason
            await self._broadcast_status()
            return

        filenames = {
            "tna-30x": fw_30x,
            "tna-303l": fw_303l,
            "tns-100": fw_tns100,
        }
        if self._all_deferred:
            queue = [
                entry for entry in queue
                if not self._target_deferred(entry["family"], filenames[entry["family"]])
            ]
            if not queue:
                self._state = "waiting"
                self._block_reason = self._last_run_result
                await self._broadcast_status()
                return

        schedule = MaintenanceSchedule(
            schedule_id=window_key[0],
            days=frozenset(_parse_schedule_days(schedule_days)),
            start_hour=start_hour,
            end_hour=end_hour,
            tz=timezone_name,
        )
        entries = [
            ({"ip": item["ip"], "role": item["device_type"], "parent_ap": item["parent_ip"]}
             | ({"verify_recovery_if_current": True}
                if item.get("verify_recovery_if_current") else {}))
            for item in queue
        ]
        self._state = "running"
        self._block_reason = None
        await self._broadcast_status()
        if not self._scheduled_admission_allowed():
            await self._broadcast_status()
            return
        current_settings = db.get_all_settings()
        if any(current_settings.get(key) != settings.get(key) for key in _WINDOW_SETTINGS):
            return True
        timing_admissions = []
        try:
            ramp_minutes = json.loads(settings.get("firmware_window_ramp_minutes", "[30, 120]"))
            families = dict.fromkeys(entry["family"] for entry in queue)
            for family in families:
                artifact = filenames.get(family)
                timing_admissions.append(_firmware_window_admission_timing(
                    family, artifact, schedule, now, window_key, ramp_minutes,
                ))
        except Exception as exc:
            logger.warning("Could not persist firmware window timing; holding queue: %s", exc)
            self._state = "waiting"
            self._block_reason = "Firmware window timing is unavailable"
            await self._broadcast_status()
            return

        latest_clock = self._utc_clock()
        admission_time = now.astimezone(timezone.utc) + max(
            timedelta(0), latest_clock - clock_at_start,
        )
        if admission_time >= min(timing[2] for timing in timing_admissions):
            self._state = "waiting"
            self._block_reason = QUEUE_CUTOFF_HOLD
            await self._broadcast_status()
            return
        if weather_hold is not None and await weather_hold():
            return
        db.log_schedule_event(
            "job_starting", f"Derived queue: {len(entries)} device(s), concurrency=1",
        )
        try:
            job_id = await self.start_update_func(
                ap_ips=[], switch_ips=[], device_entries=entries,
                firmware_file=fw_30x, firmware_file_303l=fw_303l,
                firmware_file_tns100=fw_tns100, bank_mode="one", concurrency=1,
                start_hour=start_hour, end_hour=end_hour,
                schedule_days=schedule_days, schedule_timezone=timezone_name,
                window_key=window_key,
            )
        except Exception as exc:
            self._state = "waiting"
            self._block_reason = f"Queue admission failed: {exc}"
            db.log_schedule_event("job_start_failed", str(exc))
            logger.error("Scheduler failed to admit derived firmware queue: %s", exc)
            await self._broadcast_status()
            return

        report_cleared = any(filenames[family] == self._deferral_targets.get(family) for family in families)
        if report_cleared:
            self._clear_deferral()

        # Count a target window only after the update runner has accepted the
        # queue. An admission block or rejected job must leave its ordinal alone.
        try:
            for family, target_sha256, cutoff, encoded_key, ordinal in timing_admissions:
                timing = db.record_firmware_window_admission(
                    family, target_sha256, window_key, cutoff.isoformat(),
                )
                if timing["last_window_key"] != encoded_key or int(timing["ordinal"]) != ordinal:
                    raise ValueError(f"Firmware timing changed during admission for {family}")
        except Exception as exc:
            logger.error("Could not persist admitted firmware window timing: %s", exc)
            self._state = "waiting"
            self._block_reason = "Firmware window timing is unavailable"
            await self._broadcast_status()
            return

        self._current_job_id = job_id
        self._queue_job_context[job_id] = {
            "window_key": window_key,
            "entries": queue,
            "timezone": timezone_name,
            "filenames": filenames,
        }
        db.log_schedule_event("job_started", f"Job {job_id} for derived firmware queue", job_id=job_id)
        if report_cleared:
            await self._broadcast_status()
        return

    def _firmware_admission_reason(self, settings):
        return None if settings.get("selected_firmware_30x") else "No firmware selected"

    def _weather_reading_state(self, settings, now):
        if self._weather_info is None or self._weather_location != settings.get("zip_code", ""):
            return "not_checked"
        try:
            observed = _weather_datetime(self._weather_info["time"])
            received = _weather_datetime(self._weather_info["fetched_at"])
            expiry = _weather_datetime(self._weather_info["expires_at"])
        except (KeyError, TypeError, ValueError):
            return "stale"
        return "fresh" if observed <= received <= now < expiry else "stale"

    def _weather_admission_reason(self, settings, now):
        if settings.get("weather_check_enabled") != "true":
            return None
        if self._weather_reading_state(settings, now) != "fresh":
            return "Weather admission is unverified for this window"
        temperature = self._weather_info["temperature_c"]
        minimum = _as_float(settings.get("min_temperature_c", "-10"), -10.0)
        if temperature >= minimum:
            return None
        temperature_unit = settings.get("temperature_unit", "auto")
        if temperature_unit == "auto":
            temperature_unit = "f"
        actual = format_temperature(temperature, temperature_unit)
        required = format_temperature(minimum, temperature_unit)
        return f"Temperature {actual} is below minimum {required}"

    async def _hold_for_current_weather(self):
        reason = self._weather_admission_reason(
            db.get_all_settings(), self._utc_clock(),
        )
        if reason is None:
            return False
        if self._state != "blocked_weather" or self._block_reason != reason:
            db.log_schedule_event("blocked_weather", reason)
            logger.warning("Scheduler blocked by weather: %s", reason)
        self._state, self._block_reason = "blocked_weather", reason
        await self._broadcast_status()
        return True

    def _queue_admission_decision(
        self, settings, allow_downgrade, recovery_ip, window_key, evaluation_time=None,
    ):
        """Return the eligible queue and its admission hold without writes."""
        held_families: set[str] = set()
        family_holds: dict = {}
        try:
            held_families, family_holds = self._held_families(settings, None) if evaluation_time is None else self._held_families(settings, None, evaluation_time)
            if recovery_ip:
                recovery_queue = self._derive_pending_queue(
                    settings, None, allow_downgrade, held_families=set(),
                    recovery_ip=recovery_ip, evaluation_time=evaluation_time,
                )
                recovery_entry = next(
                    (entry for entry in recovery_queue if entry["ip"] == recovery_ip), None,
                )
                if recovery_entry is None:
                    return [], "blocked_safety", "Could not verify the previously failed device"
                recovery_block = _missing_serial_recovery_reason(
                    recovery_ip, recovery_entry, window_key,
                )
                if recovery_block:
                    return [], "blocked_safety", recovery_block
                if recovery_entry["family"] in held_families:
                    return [], "blocked_firmware_hold", self._firmware_hold_block_reason(
                        {recovery_entry["family"]}, family_holds,
                    )
                queue = [recovery_entry]
            else:
                queue = self._derive_pending_queue(
                    settings, None, allow_downgrade, held_families=held_families, evaluation_time=evaluation_time,
                )
        except Exception as exc:
            logger.warning("Derived firmware queue failed closed: %s", exc)
            if held_families:
                state = "blocked_firmware_hold"
                reason = self._firmware_hold_block_reason(held_families, family_holds)
            else:
                state = "waiting"
                reason = str(exc) or "Could not build firmware queue"
            return [], state, reason

        if not queue:
            try:
                held_queue = self._derive_pending_queue(
                    settings, None, allow_downgrade, held_families=set(),
                    recovery_ip=recovery_ip, evaluation_time=evaluation_time,
                ) if held_families else []
            except Exception as exc:
                logger.warning("Could not verify held queue entries: %s", exc)
                held_queue = [True]
            if held_queue:
                state = "blocked_firmware_hold"
                reason = self._firmware_hold_block_reason(held_families, family_holds)
            else:
                state = "blocked_all_current"
                reason = "All devices up to date"
            return [], state, reason

        return queue, None, None

    def _scheduled_admission_allowed(self) -> bool:
        """Check Auto-Update without yielding before admission."""
        admitted, reason = rollout_gate.current_scheduled_admission_decision()
        if not admitted:
            if self._state != "disabled":
                db.log_schedule_event("disabled", reason)
            self._state = "disabled"
            self._block_reason = reason
        return admitted

    async def _precheck_cpe_credentials(
        self, parent_ap_ips: list[str], settings: dict, now: datetime
    ) -> tuple[tuple[str, str, str], ...]:
        """Fresh-check CPE credentials for APs in this candidate wave."""
        if not parent_ap_ips:
            return ()

        from .poller import get_poller

        poller = get_poller()
        failures = []
        for parent_ip in parent_ap_ips:
            generation = poller._cpe_credentials_generation if poller is not None else None
            ap = db.get_access_point(parent_ip)
            cpes = db.get_cpes_for_ap(parent_ip)
            for cpe in cpes:
                cpe_ip = cpe.get("ip") or "unknown"
                status = "precheck_unavailable"
                if cpe_ip == "unknown":
                    status = "missing_ip"
                elif ap and poller is not None:
                    try:
                        status = await poller.check_cpe_auth_for_period(
                            cpe_ip, ap["username"], ap["password"], settings, now,
                            force_fresh_login=True,
                            validate_cached_session=False,
                            credential_generation=generation,
                        )
                        db.update_cpe_auth_status(parent_ip, cpe_ip, status)
                    except Exception:
                        logger.exception("CPE credential precheck failed for %s", cpe_ip)
                        status = "precheck_unavailable"
                if status != "ok":
                    failures.append((parent_ip, cpe_ip, status))
        return tuple(failures)

    def _target_versions(self, settings: dict, rollout: Optional[dict]) -> dict[str, str]:
        """Build target versions for each firmware family."""
        rollout = rollout or {}
        file_names = {
            "tna-30x": rollout.get("firmware_file") or settings.get("selected_firmware_30x", ""),
            "tna-303l": rollout.get("firmware_file_303l") or settings.get("selected_firmware_303l", ""),
            "tns-100": rollout.get("firmware_file_tns100") or settings.get("selected_firmware_tns100", ""),
        }
        targets = {
            "tna-30x": _extract_version_from_filename(file_names["tna-30x"]) or rollout.get("target_version") or "",
            "tna-303l": _extract_version_from_filename(file_names["tna-303l"]) or rollout.get("target_version_303l") or "",
            "tns-100": _extract_version_from_filename(file_names["tns-100"]) or rollout.get("target_version_tns100") or "",
        }
        for fw_type, file_name in file_names.items():
            if file_name and not targets[fw_type]:
                targets[fw_type] = "__unknown__"
        return targets

    def _confirmed_family_devices(
        self, settings: dict, rollout: dict, targets: dict[str, str]
    ) -> dict[str, str]:
        """For each firmware family, return the IP of an in-scope managed device
        (AP/switch) CONFIRMED WORKING on the target version, or omit the family.

        Confirmed = a recorded confirmation event (updated to the version + passed
        post-update smoke tests) AND currently healthy on it (on-version, no
        `last_error`, seen within CONFIRMED_SEEN_WITHIN). This is the operator's
        manual canary: one confirmed device clears its family's Firmware Hold.
        Per-family — a confirmed tna-30x never clears tna-303l. Proof is restricted
        to the rollout's resolved scope. Fail-closed: an unreadable fleet yields no
        confirmations, so families stay held.
        """
        try:
            scope_ips = set(self._resolve_scope(settings))
            switch_scope = set(self._resolve_switch_scope(settings))
            ap_dict = db.get_all_access_points_dict(enabled_only=True)
            switch_dict = db.get_all_switches_dict(enabled_only=True)
        except Exception as e:  # pragma: no cover - defensive
            logger.warning(f"Confirmed-family check could not read fleet, holding: {e}")
            return {}

        devices = (
            [ap_dict[ip] for ip in scope_ips if ip in ap_dict]
            + [switch_dict[ip] for ip in switch_scope if ip in switch_dict]
        )
        cutoff = datetime.now(timezone.utc) - CONFIRMED_SEEN_WITHIN
        confirmed_ips_cache: dict[str, set] = {}
        result: dict[str, str] = {}
        for dev in devices:
            fam = _firmware_type_for_model(dev.get("model"))
            if fam in result:
                continue
            target_v = targets.get(fam, "")
            if not target_v or target_v == "__unknown__":
                continue
            if dev.get("firmware_version") != target_v or dev.get("last_error"):
                continue
            if not _seen_within(dev.get("last_seen"), cutoff):
                continue
            if target_v not in confirmed_ips_cache:
                confirmed_ips_cache[target_v] = db.get_confirmed_ips_for_version(target_v)
            if dev["ip"] in confirmed_ips_cache[target_v]:
                result[fam] = dev["ip"]
        return result

    def _held_families(self, settings: dict, rollout: Optional[dict], evaluation_time: Optional[datetime] = None) -> tuple[set, dict]:
        """Per-family Firmware Hold state for the firmware this rollout is rolling.

        A family is HELD when its target firmware's release-date hold has not
        elapsed AND no in-scope healthy device of that family is confirmed working
        on it. Returns (held_families, family_holds); family_holds maps each family
        with a selected firmware to {held, clears_at, confirmed_by, version,
        cleared_by_device}. `cleared_by_device` is True when the release-date hold
        has NOT elapsed but a confirmed device cleared the family early (for the
        honest UI/log note). Fail-closed via _confirmed_family_devices.
        """
        rollout = rollout or {}
        targets = self._target_versions(settings, rollout)
        files = {
            "tna-30x": rollout.get("firmware_file") or settings.get("selected_firmware_30x", ""),
            "tna-303l": rollout.get("firmware_file_303l") or settings.get("selected_firmware_303l", ""),
            "tns-100": rollout.get("firmware_file_tns100") or settings.get("selected_firmware_tns100", ""),
        }
        hold_days = _as_int(settings.get("firmware_canary_hold_days", "6"), 6)
        confirmed_by = (
            self._confirmed_family_devices(settings, rollout, targets) if hold_days > 0 else {}
        )

        held_families: set = set()
        family_holds: dict = {}
        for fam, fname in files.items():
            if not fname:
                continue
            target_v = targets.get(fam, "")
            if not target_v or target_v == "__unknown__":
                continue
            if hold_days <= 0:
                family_holds[fam] = {"held": False, "clears_at": None, "confirmed_by": None,
                                     "version": target_v, "cleared_by_device": False}
                continue
            info = db.get_firmware_hold_info(fname, hold_days)
            cleared_by_time = bool(info.get("cleared", True))
            if evaluation_time is not None and info.get("clears_at"):
                clears_at, hold_now = _stored_timestamp_clock(info["clears_at"], evaluation_time)
                cleared_by_time = hold_now >= clears_at
            prover = confirmed_by.get(fam)
            is_held = (not cleared_by_time) and (prover is None)
            family_holds[fam] = {
                "held": is_held,
                "clears_at": info.get("clears_at"),
                "confirmed_by": prover,
                "version": target_v,
                "cleared_by_device": (not cleared_by_time) and (prover is not None),
            }
            if is_held:
                held_families.add(fam)
        return held_families, family_holds

    @staticmethod
    def _firmware_hold_block_reason(held_families: set, family_holds: dict) -> str:
        """Human reason for a blocked_firmware_hold state."""
        soonest = None
        for fam in held_families:
            ca = (family_holds.get(fam) or {}).get("clears_at")
            if ca and (soonest is None or ca < soonest):
                soonest = ca
        models = ", ".join(sorted(held_families)) or "new firmware"
        if soonest:
            try:
                day = datetime.fromisoformat(soonest).date().isoformat()
                return (
                    f"Firmware hold — soaking {models} until {day} "
                    f"(or until a device is confirmed working on it)"
                )
            except (TypeError, ValueError):
                pass
        return f"Firmware hold — soaking {models} before the first fleet wave"

    def _ap_or_children_need_update(self, ap: dict, target_versions: dict[str, str], allow_downgrade: bool,
                                     cpes_by_ap: Optional[dict[str, list[dict]]] = None, cooldown_days: int = 0) -> bool:
        """Return True when an AP or any attached manageable CPE needs an update."""
        ap_target = target_versions.get(_firmware_type_for_model(ap.get("model")), "")
        if _device_needs_update(
            ap.get("firmware_version", ""),
            ap_target,
            allow_downgrade,
            last_update_iso=ap.get("last_firmware_update"),
            cooldown_days=cooldown_days
        ):
            return True

        cpes = cpes_by_ap.get(ap["ip"], []) if cpes_by_ap is not None else db.get_cpes_for_ap(ap["ip"])
        for cpe in cpes:
            if cpe.get("auth_status") != "ok":
                continue
            cpe_target = target_versions.get(_firmware_type_for_model(cpe.get("model")), "")
            if _device_needs_update(
                cpe.get("firmware_version", ""),
                cpe_target,
                allow_downgrade,
                last_update_iso=cpe.get("last_firmware_update"),
                cooldown_days=cooldown_days
            ):
                return True
        return False

    def _filter_devices_needing_update(self, scope_ips: list[str], target_versions: dict[str, str], allow_downgrade: bool = False, cooldown_days: int = 0) -> list[str]:
        """Filter scope APs to those whose firmware differs from target."""
        ap_dict = db.get_all_access_points_dict(enabled_only=False)
        cpes_by_ap = db.get_all_cpes_grouped()
        needs_update = []

        for ip in scope_ips:
            ap = ap_dict.get(ip)
            if not ap:
                continue
            if self._ap_or_children_need_update(ap, target_versions, allow_downgrade, cpes_by_ap=cpes_by_ap, cooldown_days=cooldown_days):
                needs_update.append(ip)
        return needs_update

    def _filter_switches_needing_update(self, scope_ips: list[str], target_versions: dict[str, str], allow_downgrade: bool = False, cooldown_days: int = 0) -> list[str]:
        """Filter scope switches to those whose firmware differs from target."""
        switch_dict = db.get_all_switches_dict(enabled_only=False)
        needs_update = []

        for ip in scope_ips:
            switch = switch_dict.get(ip)
            if not switch:
                continue
            target_version = target_versions.get(_firmware_type_for_model(switch.get("model")), "")
            if _device_needs_update(
                switch.get("firmware_version", ""),
                target_version,
                allow_downgrade,
                last_update_iso=switch.get("last_firmware_update"),
                cooldown_days=cooldown_days
            ):
                needs_update.append(ip)
        return needs_update

    def _derive_pending_queue(
        self,
        settings: dict,
        rollout: Optional[dict] = None,
        allow_downgrade: bool = False,
        held_families: Optional[set[str]] = None,
        recovery_ip: Optional[str] = None,
        include_all: bool = False,
        evaluation_time: Optional[datetime] = None,
    ) -> list[dict]:
        """Build the ordered queue from enabled Manager inventory.

        `include_all` exposes the same decisions for read-only previews,
        including current, held, and unauthenticated CPE entries.
        """
        target_versions = self._target_versions(settings, rollout or {})
        cooldown_days = _as_int(settings.get("firmware_update_cooldown_days", "30"), 30)
        if held_families is None:
            held_families, family_holds = self._held_families(settings, rollout)
        elif include_all:
            family_holds = self._held_families(settings, rollout, evaluation_time)[1]
        else:
            family_holds = {}
        ap_scope = set(self._resolve_scope(settings))
        switch_scope = set(self._resolve_switch_scope(settings))
        aps = db.get_all_access_points_dict(enabled_only=True)
        switches = db.get_all_switches_dict(enabled_only=True)
        cpes_by_ap = db.get_all_cpes_grouped()
        entries: list[dict] = []
        address_owners: dict[tuple[int, int], dict] = {}

        def add_device(
            device: dict, role: str, parent_ip: Optional[str] = None,
            cpe_auth_ok: bool = True,
        ) -> None:
            if include_all and role == "cpe" and not cpe_auth_ok:
                isolated = self._derive_excluded_cpe(settings, device, parent_ip, allow_downgrade)
                entries.append(isolated)
                return
            ip = device.get("ip")
            family = _known_firmware_family(device.get("model"))
            if not family:
                if include_all and ip:
                    entries.append({
                        "ip": ip, "device_type": role, "parent_ip": parent_ip,
                        "model": device.get("model"), "family": None,
                        "current_version": device.get("firmware_version"),
                        "target_version": None, "needs_update": False,
                        "held": True,
                        "hold_reason": f"Unsupported model for scheduled firmware updates: {device.get('model') or 'unknown'}",
                    })
                    return
                if not any(target_versions.values()):
                    return
                raise ValueError(f"Pending queue held: unknown model for {role} {ip or 'without address'}")
            target = target_versions.get(family, "")
            if not target:
                if include_all:
                    entries.append({
                        "ip": ip, "device_type": role, "parent_ip": parent_ip,
                        "model": device.get("model"), "family": family,
                        "current_version": device.get("firmware_version"),
                        "target_version": None, "needs_update": False,
                        "held": True, "hold_reason": "No target firmware is selected for this model",
                    })
                return
            if target == "__unknown__":
                if include_all:
                    entries.append({
                        "ip": ip, "device_type": role, "parent_ip": parent_ip,
                        "model": device.get("model"), "family": family,
                        "current_version": device.get("firmware_version"),
                        "target_version": None, "needs_update": False,
                        "held": True, "hold_reason": "Target firmware version is unreadable",
                        "queue_blocking": True,
                    })
                    return
                raise ValueError(f"Pending queue held: target version is unreadable for {family}")
            address_reason = None
            if not ip:
                address_reason = f"Pending queue held: {role} has no management address"
            try:
                address_key = _normalized_ip(ip) if ip else None
            except (ValueError, AttributeError):
                address_key = None
                address_reason = f"Pending queue held: invalid management address for {role} {ip}"
            is_duplicate = address_key is not None and address_key in address_owners
            duplicate_owner = address_owners.get(address_key) if is_duplicate else None
            if is_duplicate:
                address_reason = f"Pending queue held: duplicate management address {ip}"
                if include_all:
                    if isinstance(duplicate_owner, dict):
                        duplicate_owner["held"] = True
                        duplicate_owner["hold_reason"] = address_reason
                        duplicate_owner["queue_blocking"] = True
            elif address_key is not None:
                # Keep the row so preview can explain an admission failure.
                address_owners[address_key] = None

            if address_reason:
                if not include_all:
                    raise ValueError(address_reason)
                entry = {
                    "ip": ip, "device_type": role, "parent_ip": parent_ip,
                    "model": device.get("model"), "family": family,
                    "current_version": device.get("firmware_version"),
                    "target_version": target, "needs_update": True,
                    "held": True, "hold_reason": address_reason,
                    "queue_blocking": True,
                }
                entries.append(entry)
                if address_key is not None and not is_duplicate:
                    address_owners[address_key] = entry
                return

            version = device.get("firmware_version")
            if not version:
                if include_all:
                    entry = {
                        "ip": ip, "device_type": role, "parent_ip": parent_ip,
                        "model": device.get("model"), "family": family,
                        "current_version": version,
                        "target_version": target, "needs_update": False,
                        "held": True, "hold_reason": "Reported firmware version is unreadable",
                        "queue_blocking": True,
                    }
                    entries.append(entry)
                    if address_key is not None and not is_duplicate:
                        address_owners[address_key] = entry
                    return
                raise ValueError(f"Pending queue held: reported version is unreadable for {role} {ip}")
            if family in held_families and not include_all:
                return
            needs_update = _device_needs_update(version, target, allow_downgrade)
            cooldown_reason = _device_cooldown_reason(
                device.get("last_firmware_update"), cooldown_days, evaluation_time,
            ) if needs_update else None
            eligible_update = needs_update and cooldown_reason is None
            if not eligible_update and ip != recovery_ip and not include_all:
                return
            held = needs_update and (
                family in held_families or cooldown_reason is not None
            )
            hold_reason = cooldown_reason
            if not hold_reason and family in held_families:
                hold_reason = self._firmware_hold_block_reason({family}, {
                    family: (family_holds.get(family) or {})
                })
            entries.append({
                "ip": ip,
                "device_type": role,
                "parent_ip": parent_ip,
                "model": device.get("model"),
                "family": family,
                "current_version": version,
                "target_version": target,
                "verify_recovery_if_current": ip == recovery_ip and not eligible_update,
                "needs_update": needs_update,
                "held": held,
                "hold_reason": hold_reason,
            })
            if address_key is not None and not is_duplicate:
                address_owners[address_key] = entries[-1]

        for parent_ip in sorted(ap_scope):
            ap = aps.get(parent_ip)
            if not ap:
                continue
            add_device(ap, "ap")
            for cpe in cpes_by_ap.get(parent_ip, []):
                # The cache is populated by the AP peer report. Keep the same
                # authenticated-peer eligibility used by existing scheduling.
                if cpe.get("auth_status") == "ok" or include_all:
                    add_device(cpe, "cpe", parent_ip, cpe.get("auth_status") == "ok")
        for ip in sorted(switch_scope):
            switch = switches.get(ip)
            if switch:
                add_device(switch, "switch")

        if include_all:
            def preview_order(item):
                try:
                    return (0, _queue_order_key(item, recovery_ip))
                except (ValueError, AttributeError):
                    return (
                        1, (1, {"cpe": 0, "ap": 1, "switch": 2}[item["device_type"]],
                            (0, 0), (0, 0)),
                        str(item.get("ip") or ""),
                    )
            entries.sort(key=preview_order)
        else:
            entries.sort(key=lambda item: _queue_order_key(item, recovery_ip))
        return entries

    def _derive_excluded_cpe(self, settings, device, parent_ip, allow_downgrade):
        family = _known_firmware_family(device.get("model"))
        target = self._target_versions(settings, None).get(family, "")
        current = device.get("firmware_version")
        needs_update = bool(target and _device_needs_update(current or "", target, allow_downgrade))
        held = needs_update or not family or not current or target == "__unknown__"
        return {
            "ip": device.get("ip"), "device_type": "cpe", "parent_ip": parent_ip,
            "model": device.get("model"), "family": family,
            "current_version": current, "target_version": target or None,
            "needs_update": needs_update, "held": held, "excluded": True,
            "hold_reason": "CPE credentials are not verified" if held else None,
        }

    def on_job_completed(
        self,
        job_id: str,
        success_count: int,
        failed_count: int,
        learned_versions: Optional[dict[str, str]] = None,
        device_statuses: Optional[dict[str, str]] = None,
        cancel_reason: Optional[str] = None,
        deferred_count: int = 0,
        deferral_reasons: Optional[dict[str, str]] = None,
    ):
        """Record completion for an admitted derived-queue job."""
        queue_context = self._queue_job_context.pop(job_id, None)
        if queue_context is None:
            logger.warning("Scheduler: ignoring completion for unknown job %s", job_id)
            return

        if self._current_job_id == job_id:
            self._current_job_id = None
        self._last_run_time = datetime.now().isoformat()
        self._clear_deferral()
        window_key = queue_context["window_key"]
        entries = queue_context["entries"]
        if failed_count > 0:
            failed_ip = next(
                (ip for ip, status in (device_statuses or {}).items()
                 if status not in ("success", "updated", "deferred", "skipped")),
                entries[0]["ip"] if entries else "unknown",
            )
            stop = db.stop_firmware_window(
                window_key, job_id, failed_ip, "scheduled_update",
                f"{failed_count} device(s) failed during the derived firmware queue",
            )
            reason = (stop or {}).get("reason") or "A device failed during the firmware queue"
            self._last_run_result = f"Firmware queue stopped: {reason}"
            db.log_schedule_event("firmware_window_stopped", reason, job_id=job_id)
            logger.warning("Firmware queue stopped for job %s: %s", job_id, reason)
        elif cancel_reason:
            self._last_run_result = cancel_reason
            db.log_schedule_event("job_deferred", cancel_reason, job_id=job_id)
        elif deferred_count:
            settings = db.get_all_settings()
            self._last_run_result = _deferral_report(
                deferred_count, deferral_reasons, success_count,
                settings | {"timezone": queue_context.get("timezone") or settings.get("timezone")},
                window_key,
            )
            self._deferral_window_key = window_key
            self._deferral_timezone = queue_context.get("timezone")
            self._all_deferred = success_count == 0
            filenames = queue_context.get("filenames", {})
            self._deferral_targets = {
                entry["family"]: filenames[entry["family"]]
                for entry in entries
                if entry["ip"] in (deferral_reasons or {})
            }
            db.log_schedule_event(
                "job_deferred",
                f"{self._last_run_result} | targets={json.dumps(self._deferral_targets)}"
                f" | window_key={json.dumps(window_key)}",
                job_id=job_id,
            )
        else:
            self._last_run_result = f"Queue job completed ({success_count} device(s))"
            db.log_schedule_event("job_completed", self._last_run_result, job_id=job_id)
        if self._state != "blocked_safety":
            self._state = "waiting"
            self._block_reason = self._last_run_result
        task = asyncio.create_task(self._broadcast_status())
        task.add_done_callback(lambda t: t.exception() if not t.cancelled() and t.exception() else None)

    def _resolve_scope(self, settings: dict) -> list[str]:
        """Resolve which AP IPs to update based on scope settings."""
        scope = settings.get("schedule_scope", "all")
        scope_data = settings.get("schedule_scope_data", "")

        if scope == "all":
            aps = db.get_access_points(enabled_only=True)
            return [ap["ip"] for ap in aps]

        if scope == "sites":
            site_ids = [int(s.strip()) for s in scope_data.split(",") if s.strip().isdigit()]
            ips = []
            for site_id in site_ids:
                aps = db.get_access_points(tower_site_id=site_id, enabled_only=True)
                ips.extend(ap["ip"] for ap in aps)
            return ips

        if scope == "aps":
            return [ip.strip() for ip in scope_data.split(",") if ip.strip()]

        return []

    def _resolve_switch_scope(self, settings: dict) -> list[str]:
        """Resolve which switches participate in rollout phases."""
        scope = settings.get("schedule_scope", "all")
        scope_data = settings.get("schedule_scope_data", "")

        if scope == "all":
            return [sw["ip"] for sw in db.get_switches(enabled_only=True)]

        if scope == "sites":
            site_ids = [int(s.strip()) for s in scope_data.split(",") if s.strip().isdigit()]
            ips = []
            for site_id in site_ids:
                ips.extend(sw["ip"] for sw in db.get_switches(tower_site_id=site_id, enabled_only=True))
            return ips

        if scope == "aps":
            ap_ips = [ip.strip() for ip in scope_data.split(",") if ip.strip()]
            site_ids = {
                ap.get("tower_site_id")
                for ap_ip in ap_ips
                for ap in [db.get_access_point(ap_ip)]
                if ap and ap.get("tower_site_id") is not None
            }
            ips = []
            for site_id in site_ids:
                ips.extend(sw["ip"] for sw in db.get_switches(tower_site_id=site_id, enabled_only=True))
            return ips

        return []

    def compute_next_attempt(
        self,
        ip: str,
        role: str,
        parent_ap_ip: Optional[str] = None,
        settings: Optional[dict] = None,
        rollout: Optional[dict] = _UNSET,
        rollout_devices_by_ip: Optional[dict] = None,
        scope_ips: Optional[set] = None,
        switch_scope: Optional[set] = None,
        hold_clears_at_iso: Optional[str] = None,
    ) -> dict:
        """Return the next scheduled window when this device can be considered.

        Returns a dict with:
          - auto_update_eligible: bool — whether the scheduler will ever pick
            this device up given current scope/settings
          - next_attempt_iso: ISO datetime string or None
          - reason: short user-facing string when eligible is False or the
            attempt is blocked (e.g. waiting on the firmware hold to clear)

        `hold_clears_at_iso` is the device's Firmware Hold clear time (ISO), or
        None when its model family's hold is already clear. When set, the hold
        pushes the next eligible window past that date. Callers iterating over
        many devices (e.g. /api/fleet-status) can pre-resolve `settings`,
        `scope_ips`, and `switch_scope` to avoid repeated scope queries.
        """
        settings = settings or db.get_all_settings()

        if settings.get("schedule_enabled") != "true":
            return {"auto_update_eligible": False, "next_attempt_iso": None,
                    "reason": "Auto-update is off"}

        admitted, reason = rollout_gate.scheduled_admission_decision(settings)
        if not admitted:
            return {"auto_update_eligible": False, "next_attempt_iso": None,
                    "reason": reason}

        schedule_days = settings.get("schedule_days", "")
        start_hour = _as_int(settings.get("schedule_start_hour", "3"), 3)
        end_hour = _as_int(settings.get("schedule_end_hour", "4"), 4)
        if not _parse_schedule_days(schedule_days):
            return {"auto_update_eligible": False, "next_attempt_iso": None,
                    "reason": "No maintenance days configured"}

        # Resolve scope membership. CPEs piggy-back on their parent AP.
        if role == "switch":
            if switch_scope is None:
                switch_scope = set(self._resolve_switch_scope(settings))
            in_scope = ip in switch_scope
        elif role == "cpe":
            if scope_ips is None:
                scope_ips = set(self._resolve_scope(settings))
            in_scope = bool(parent_ap_ip) and parent_ap_ip in scope_ips
        else:
            if scope_ips is None:
                scope_ips = set(self._resolve_scope(settings))
            in_scope = ip in scope_ips
        if not in_scope:
            return {"auto_update_eligible": False, "next_attempt_iso": None,
                    "reason": "Not in auto-update scope"}

        fw_30x = settings.get("selected_firmware_30x", "")
        if not fw_30x:
            return {"auto_update_eligible": True, "next_attempt_iso": None,
                    "reason": "Waiting for firmware to be selected"}

        # The Firmware Hold (computed per family by the caller) delays this
        # device until its family clears.
        hold_clears_at: Optional[datetime] = None
        if hold_clears_at_iso:
            try:
                hold_clears_at = datetime.fromisoformat(hold_clears_at_iso)
            except (TypeError, ValueError):
                hold_clears_at = None

        # Firmware Hold delays a device until its family is clear. The queue
        # does not assign devices to later percentage waves.
        earliest = hold_clears_at

        windows = upcoming_window_starts(
            datetime.now(), schedule_days, start_hour, end_hour,
            count=1, earliest_after=earliest,
        )
        if not windows:
            return {"auto_update_eligible": True, "next_attempt_iso": None,
                    "reason": None}
        target = windows[0]
        reason = None
        if earliest and target.date() == earliest.date():
            reason = "Waiting for the firmware hold to clear"
        return {"auto_update_eligible": True,
                "next_attempt_iso": target.isoformat(),
                "reason": reason}

    def get_status(self) -> dict:
        """Return current scheduler status for UI."""
        settings = db.get_all_settings()
        start_hour = _as_int(settings.get("schedule_start_hour", "3"), 3)
        end_hour = _as_int(settings.get("schedule_end_hour", "4"), 4)
        schedule_days = settings.get("schedule_days", "")

        rollout_info = None
        rollout = db.get_current_rollout()
        if rollout and db.get_rollout_devices(rollout["id"]):
            rollout = None
        if rollout:
            progress = db.get_rollout_progress(rollout["id"])
            remaining_devices = None
            cutoff_utc = None
            ramp_ordinal = None
            try:
                pending = self._derive_pending_queue(
                    settings, rollout, settings.get("allow_downgrade", "false") == "true",
                    held_families=set(),
                )
                remaining_devices = len(pending)
                if pending:
                    family = pending[0]["family"]
                    artifact = {
                        "tna-30x": rollout.get("firmware_file") or settings.get("selected_firmware_30x", ""),
                        "tna-303l": rollout.get("firmware_file_303l") or settings.get("selected_firmware_303l", ""),
                        "tns-100": rollout.get("firmware_file_tns100") or settings.get("selected_firmware_tns100", ""),
                    }.get(family)
                    target_sha256 = db.get_firmware_sha256(artifact) if artifact else None
                    window_key = rollout_gate.firmware_window_key(settings, datetime.now())
                    if target_sha256 and window_key:
                        encoded_key = json.dumps(list(window_key), separators=(",", ":"))
                        with db.get_db() as conn:
                            timing = conn.execute(
                                "SELECT ordinal, last_window_key, cutoff_utc FROM firmware_window_timing "
                                "WHERE family = ? AND target_sha256 = ?",
                                (family, target_sha256),
                            ).fetchone()
                        if timing and timing["last_window_key"] == encoded_key:
                            cutoff_utc = timing["cutoff_utc"]
                            ramp_ordinal = timing["ordinal"]
            except Exception as exc:
                logger.debug("Could not calculate current queue status: %s", exc)
            rollout_info = {
                "id": rollout["id"],
                "phase": rollout["phase"],
                "status": rollout["status"],
                "target_version": rollout.get("target_version"),
                "firmware_file": rollout["firmware_file"],
                "firmware_file_tns100": rollout.get("firmware_file_tns100"),
                "progress": progress,
                "remaining_devices": remaining_devices,
                "pause_reason": rollout.get("pause_reason") or self._block_reason,
                "cutoff_utc": cutoff_utc,
                "ramp_ordinal": ramp_ordinal,
            }

        # Per-family Firmware Hold state for the selected firmware (or the active
        # rollout's): the release-date soak, clearable early by a confirmed device.
        hold_days = _as_int(settings.get("firmware_canary_hold_days", "6"), 6)
        firmware_hold = None
        try:
            held_families, family_holds = self._held_families(
                settings, rollout if rollout and rollout.get("status") in ("active", "paused") else None
            )
            if family_holds:
                firmware_hold = {
                    "hold_days": hold_days,
                    "any_held": bool(held_families),
                    "families": family_holds,
                }
        except Exception as e:  # pragma: no cover - defensive
            logger.debug(f"Firmware-hold status computation failed: {e}")

        if self._deferral_window_key:
            next_start = next_window_start_after(
                self._deferral_window_key,
                settings.get("schedule_days", ""),
                start_hour,
                end_hour,
                self._deferral_timezone or settings.get("timezone", "America/Chicago"),
            )
            next_window_iso = next_start.isoformat() if next_start else None
        else:
            next_windows = upcoming_window_starts(
                datetime.now(), schedule_days, start_hour, end_hour, count=1
            )
            next_window_iso = next_windows[0].isoformat() if next_windows else None

        now = self._utc_clock()
        reading_state = self._weather_reading_state(settings, now)
        matching_location = self._weather_location == settings.get("zip_code", "")
        weather = self._weather_info if matching_location else None
        attempt_state = self._weather_attempt_state if matching_location else "not_attempted"
        failure_reason = self._weather_failure_reason if matching_location else None
        weather_status = None
        if settings.get("weather_check_enabled") == "true" and failure_reason:
            weather_status = "Weather or location data unavailable. Weather Guard did not run."

        weather_reason = None
        if self._state == "blocked_weather" and settings.get("schedule_enabled") == "true":
            local_now = now.astimezone(self._weather_window_timezone or timezone.utc)
            days = [day.strip() for day in schedule_days.split(",")]
            in_window = services.is_in_schedule_window(
                local_now.hour, local_now.strftime("%a").lower(), days, start_hour, end_hour,
            )
            minutes_left = services.minutes_until_window_end(local_now, start_hour, end_hour)
            if in_window and minutes_left > SCHEDULE_END_BUFFER_MINUTES:
                weather_reason = self._weather_admission_reason(settings, now)

        return {
            "state": self._state,
            "block_reason": weather_reason if self._state == "blocked_weather" else self._block_reason,
            "weather": weather,
            "weather_status": weather_status,
            "weather_reading_state": reading_state,
            "weather_attempt_state": attempt_state,
            "weather_admission_reason": weather_reason,
            "weather_observation_time": (weather or {}).get("time"),
            "weather_last_success": self._weather_last_success.isoformat()
            if matching_location and self._weather_last_success else None,
            "weather_last_attempt": self._weather_last_attempt.isoformat()
            if matching_location and self._weather_last_attempt else None,
            "weather_failure_reason": failure_reason,
            "weather_next_retry": self._weather_next_retry.isoformat()
            if matching_location and self._weather_next_retry else None,
            "last_run_result": self._last_run_result,
            "last_run_time": self._last_run_time,
            "current_job_id": self._current_job_id,
            "next_window": f"{start_hour}:00-{end_hour}:00 on {schedule_days}",
            "next_window_iso": next_window_iso,
            "schedule_start_hour": start_hour,
            "schedule_end_hour": end_hour,
            "rollout": rollout_info,
            "firmware_hold": firmware_hold,
            "hold_clear_reason": self._hold_clear_reason,
        }

    def get_preview(
        self,
        settings: dict,
        now: datetime,
        timezone_name: str,
        scheduler_enabled: bool = True,
    ) -> dict:
        """Build a read-only view of the next serial scheduled firmware window."""
        schedule_enabled = settings.get("schedule_enabled") == "true"
        manager_auto_updates_enabled = settings.get("autoupdate_enabled") == "true"
        auto_update_enabled = schedule_enabled
        timing_error = None
        ramp_minutes = [30, 120]
        try:
            start_hour = int(settings.get("schedule_start_hour", "3"))
            end_hour = int(settings.get("schedule_end_hour", "4"))
        except (TypeError, ValueError):
            start_hour, end_hour = 3, 4
            timing_error = "Maintenance window timing is invalid or unavailable"
        days = _parse_schedule_days(settings.get("schedule_days", ""))
        if not (0 <= start_hour <= 23 and 0 <= end_hour <= 23) or not days:
            timing_error = "Maintenance window timing is invalid or unavailable"
        schedule = MaintenanceSchedule(
            schedule_id="firmware", days=frozenset(days),
            start_hour=start_hour, end_hour=end_hour, tz=timezone_name,
        )
        try:
            window = _scheduled_window_bounds(schedule, now) if not timing_error else None
        except (TypeError, ValueError, OverflowError):
            window = None
            timing_error = "Maintenance window timing is invalid or unavailable"
        if window is None and timing_error is None:
            timing_error = "Maintenance window timing is unavailable"
        window_key = window[0] if window else None
        timing_now = window[3] if window else None

        global_hold_reason = None
        if not scheduler_enabled:
            global_hold_reason = "Scheduler is not initialized"
        elif not schedule_enabled:
            global_hold_reason = "Auto-update is off"

        recovery_ip = None
        if window_key:
            try:
                recovery_ip = _resolved_failure_recovery_ip(window_key)
            except Exception:
                global_hold_reason = "Could not verify firmware failure stops"
        projected_admission_time = now
        if window and window[1] > now.astimezone(window[1].tzinfo):
            projected_admission_time = window[1]
        try:
            environment_hold = _scheduled_freeze_hold_reason(projected_admission_time)
        except Exception:
            environment_hold = "Could not verify maintenance freeze windows"
        environment_hold = environment_hold or _scheduled_failure_hold_reason(window_key)
        if environment_hold:
            global_hold_reason = environment_hold

        if not global_hold_reason and settings.get("weather_check_enabled") == "true" and projected_admission_time > now:
            global_hold_reason = "Weather admission is unverified for this window"
        if not global_hold_reason:
            global_hold_reason = self._weather_admission_reason(
                settings, projected_admission_time,
            )
        if not global_hold_reason:
            global_hold_reason = self._firmware_admission_reason(settings)

        devices = []
        timing_by_family = {}
        next_start = None
        queue_timing = None
        try:
            held_families, _family_holds = self._held_families(settings, None, projected_admission_time)
            candidates = self._derive_pending_queue(
                settings, None,
                settings.get("allow_downgrade", "false") == "true",
                held_families=held_families,
                recovery_ip=recovery_ip,
                include_all=True, evaluation_time=projected_admission_time,
            )
            admitted_queue, queue_state, queue_reason = self._queue_admission_decision(
                settings, settings.get("allow_downgrade", "false") == "true",
                recovery_ip, window_key, projected_admission_time,
            )
            if queue_state and queue_state != "blocked_all_current" and not global_hold_reason:
                global_hold_reason = queue_reason
            admitted_keys = {(entry["ip"], entry["device_type"]) for entry in admitted_queue}
            deferred_keys = set()
            deferred_until = self._deferral_next_start(
                settings.get("schedule_days", ""), start_hour, end_hour, timezone_name,
            )
            if not self._deferral_target_changed(settings) and (
                deferred_until is None
                or projected_admission_time.astimezone(deferred_until.tzinfo) < deferred_until
            ):
                deferred_keys = {
                    (entry["ip"], entry["device_type"]) for entry in admitted_queue
                    if self._target_deferred(
                        entry["family"], settings.get(_FIRMWARE_SELECTION_KEYS[entry["family"]], ""),
                    )
                }
            if deferred_keys and not global_hold_reason:
                next_start = deferred_until
            for item in candidates:
                held = bool(item.get("held"))
                reason = item.get("hold_reason")
                actionable = item.get("needs_update") or item.get("verify_recovery_if_current")
                if actionable and global_hold_reason and not (item.get("excluded") or item.get("queue_blocking")):
                    held, reason = True, global_hold_reason
                elif (item["ip"], item["device_type"]) in deferred_keys:
                    held, reason = True, self._last_run_result
                elif actionable and recovery_ip and (item["ip"], item["device_type"]) not in admitted_keys and not reason:
                    held, reason = True, "Waiting for the previously failed device to recover"
                devices.append({
                    "ip": item["ip"],
                    "role": item["device_type"],
                    "model": item.get("model"),
                    "current_firmware": item.get("current_version"),
                    "target_firmware": item.get("target_version"),
                    "needs_update": bool(item.get("needs_update")),
                    "held": held,
                    "hold_reason": reason,
                })
            if window_key and timing_now:
                ramp_minutes = json.loads(settings.get("firmware_window_ramp_minutes", "[30, 120]"))
                artifacts = {
                    "tna-30x": settings.get("selected_firmware_30x", ""),
                    "tna-303l": settings.get("selected_firmware_303l", ""),
                    "tns-100": settings.get("selected_firmware_tns100", ""),
                }
                eligible_families = {
                    item.get("family") for item, device in zip(candidates, devices)
                    if item.get("family") and item.get("target_version")
                    and (item.get("needs_update") or item.get("verify_recovery_if_current")) and not device["held"]
                }
                candidate_families = dict.fromkeys(
                    item.get("family") for item in candidates
                    if item.get("family") and item.get("target_version") and not item.get("excluded")
                    and (item.get("needs_update") or item.get("verify_recovery_if_current"))
                )
                families = {}
                for family in candidate_families:
                    if (
                        family not in eligible_families
                        and not db.get_firmware_sha256(artifacts.get(family))
                    ):
                        continue
                    families[family] = None
                for family in families:
                    timing_by_family[family] = _firmware_window_admission_timing(
                        family, artifacts.get(family), schedule, timing_now,
                        window_key, ramp_minutes,
                    )
                queue_timings = (
                    timing_by_family[entry["family"]] for entry in admitted_queue
                    if (entry["ip"], entry["device_type"]) not in deferred_keys
                    and entry["family"] in timing_by_family
                )
                queue_timing = min(queue_timings, key=lambda timing: timing[2], default=None)
                active_window = window[1] <= now.astimezone(window[1].tzinfo) < window[2]
                if active_window and not global_hold_reason and queue_timing and now >= queue_timing[2]:
                    global_hold_reason = QUEUE_CUTOFF_HOLD
                    for device in devices:
                        key = device["ip"], device["role"]
                        if key in admitted_keys and not device["held"]:
                            device["held"] = True
                            device["hold_reason"] = rollout_gate.FIRMWARE_CUTOFF_MESSAGE
                            device["deferral_reason"] = rollout_gate.FIRMWARE_CUTOFF_REASON
                    if next_start is None:
                        next_start = next_window_start_after(
                            window_key, settings.get("schedule_days", ""),
                            start_hour, end_hour, timezone_name,
                        )
        except Exception as exc:
            timing_error = "Firmware window timing or queue data is unavailable"
            logger.warning("Could not build scheduler preview: %s", exc)

        if timing_error:
            for item in devices:
                if item["needs_update"]:
                    item["held"] = True
                    item["hold_reason"] = timing_error

        selected_timing = queue_timing or next(iter(timing_by_family.values()), None)
        cutoff = selected_timing[2] if selected_timing else None
        ramp_limit = None
        ramp_ordinal = None
        if selected_timing:
            ramp_ordinal = selected_timing[4]
            if ramp_ordinal <= len(ramp_minutes):
                ramp_limit = ramp_minutes[ramp_ordinal - 1]

        scope_type = settings.get("schedule_scope", "all")
        scope_names = []
        if scope_type == "sites":
            site_ids = [
                int(value.strip()) for value in settings.get("schedule_scope_data", "").split(",")
                if value.strip().isdigit()
            ]
            for site_id in site_ids:
                site = db.get_tower_site(site_id)
                scope_names.append(site.get("name") if site else f"Site {site_id}")
        elif scope_type == "aps":
            ap_ips = [value.strip() for value in settings.get("schedule_scope_data", "").split(",") if value.strip()]
            for ap_ip in ap_ips:
                ap = db.get_access_point(ap_ip)
                scope_names.append((ap or {}).get("system_name") or ap_ip)
                site_id = (ap or {}).get("tower_site_id")
                if site_id is not None:
                    site = db.get_tower_site(site_id)
                    site_name = site.get("name") if site else None
                    if site_name and site_name not in scope_names:
                        scope_names.append(site_name)
        elif scope_type == "all":
            for ap in db.get_access_points(enabled_only=True):
                ap_name = ap.get("system_name") or ap.get("ip")
                if ap_name and ap_name not in scope_names:
                    scope_names.append(ap_name)
                site_id = ap.get("tower_site_id")
                if site_id is not None:
                    site = db.get_tower_site(site_id)
                    site_name = site.get("name") if site else None
                    if site_name and site_name not in scope_names:
                        scope_names.append(site_name)
        scope_label = ", ".join(scope_names) if scope_names else {
            "all": "All enabled sites", "sites": "Selected sites",
            "aps": "Selected access points and their sites",
        }.get(scope_type, "No devices selected")
        return {
            "timezone": timezone_name,
            "window_start": window[1].isoformat() if window else None,
            "window_end": window[2].isoformat() if window else None,
            "next_window_start": next_start.isoformat() if next_start else None,
            "cutoff_utc": cutoff.isoformat() if cutoff else None,
            "ramp_limit_minutes": ramp_limit,
            "ramp_ordinal": ramp_ordinal,
            "family_timing": {
                family: {
                    "ramp_ordinal": timing[4],
                    "ramp_limit_minutes": (
                        ramp_minutes[timing[4] - 1]
                        if timing[4] <= len(ramp_minutes) else None
                    ),
                    "cutoff_utc": timing[2].isoformat(),
                }
                for family, timing in timing_by_family.items()
            },
            "scope": scope_type,
            "scope_label": scope_label,
            "scope_names": scope_names,
            "scheduler_enabled": scheduler_enabled,
            "schedule_enabled": schedule_enabled,
            "auto_update_enabled": auto_update_enabled,
            "manager_auto_updates_enabled": manager_auto_updates_enabled,
            "devices": devices,
            "hold_reason": global_hold_reason or timing_error,
        }

    async def _broadcast_status(self):
        """Send scheduler_status WebSocket message."""
        if self.broadcast_func:
            await self.broadcast_func({"type": "scheduler_status", **self.get_status()})


def get_scheduler() -> Optional[AutoUpdateScheduler]:
    """Get the global scheduler instance."""
    return _scheduler


def init_scheduler(broadcast_func: Callable, start_update_func: Callable, check_interval: int = 60) -> AutoUpdateScheduler:
    """Initialize the global scheduler instance."""
    global _scheduler
    _scheduler = AutoUpdateScheduler(broadcast_func, start_update_func, check_interval)
    return _scheduler
