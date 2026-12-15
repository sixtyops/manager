"""Background poller for refreshing AP/CPE data."""

import asyncio
import hashlib
import json
import logging
import math
import re
import time
from datetime import datetime, timedelta, timezone
from typing import Callable, Optional
from zoneinfo import ZoneInfo

from . import config_write_guard
from . import database as db
from . import services
from .device import credentials
from .config_utils import (
    merge_template_config,
    fragment_matches,
    check_config_compliance,
    validate_fragment_safety,
    filter_templates_by_device_type,
)
from .tachyon import TachyonClient  # kept for fallback/type compat
from .vendors import get_driver
from .vendors.base import VendorDriver
from .models import SignalHealth
from .core.identity import _serial, record_identity

PHASE_ORDER = ["canary", "pct10", "pct50", "pct100"]


class TransientEnforceError(RuntimeError):
    """Network/auth/fetch failure during enforce — safe to retry once on canary.

    A canary device that fails for this reason is more likely flaky-right-now
    than evidence that the new policy breaks the device.
    """


class PolicyEnforceError(RuntimeError):
    """Dry-run/apply/permanent failure during enforce — do not retry.

    This is the signal canary is meant to catch: the new policy itself is the
    problem, retrying won't change the outcome, and the fleet should be
    protected from a wider rollout.
    """


logger = logging.getLogger(__name__)


def _scrub_config_secrets(config: dict, vendor: str) -> dict:
    """Replace configured vendor secret paths with value fingerprints."""
    import copy
    result = copy.deepcopy(config)
    try:
        paths = get_driver(vendor).CONFIG_SECRET_PATHS
    except (KeyError, AttributeError):
        return result

    def scrub(node, path):
        if not path:
            return
        key, *tail = path
        if key == "*":
            children = node if isinstance(node, list) else []
            for child in children:
                scrub(child, tail)
        elif isinstance(node, dict) and key in node:
            if tail:
                scrub(node[key], tail)
            elif node[key] is not None:
                digest = hashlib.sha256(str(node[key]).encode()).hexdigest()[:12]
                node[key] = f"[redacted:{digest}]"

    for secret_path in paths:
        scrub(result, secret_path)
    return result

CPE_SESSION_POLICY = "credential_change"
_CREDENTIAL_IP_UNSET = object()
_MAX_CLIENT_CACHE = 500
_CLIENT_IDLE_TTL_SECONDS = 600  # 10 minutes since last use, for APs and switches
_CPE_FRESH_LOGIN_LEAD = timedelta(minutes=15)
_CPE_LOGIN_RETRY_BASE_SECONDS = 300
_CPE_LOGIN_RETRY_MAX_SECONDS = 1800
_BACKOFF_THRESHOLD = 3  # consecutive failures before backoff
_MAX_BACKOFF_CYCLES = 16

# Global poller instance
_poller: Optional["NetworkPoller"] = None


def _port_sort_key(ap: dict) -> tuple:
    """Natural sort key for AP port strings like 'eth1', 'eth12', 'Port 3'."""
    port = ap.get("switch_port") or ""
    match = re.search(r"(\d+)", port)
    num = int(match.group(1)) if match else 10**9
    return (num, port)


def _classify_cpe_connect(result) -> str:
    """Map a VendorDriver.connect() result to a CPE auth_status.

    True -> "ok"; a "not reachable" message -> "unreachable"; anything else
    (a rejected login) -> "auth_failed". Shared by every connect attempt so a
    network failure is never misreported as a credential failure.
    """
    if result is True:
        return "ok"
    if isinstance(result, str) and "not reachable" in result.lower():
        return "unreachable"
    return "auth_failed"


class NetworkPoller:
    """Background service that polls APs for CPE data."""

    def __init__(self, broadcast_func: Callable = None, poll_interval: int = 60):
        self.poll_interval = poll_interval
        self.broadcast_func = broadcast_func
        self._running = False
        self._task: Optional[asyncio.Task] = None
        self._clients: dict[str, tuple[VendorDriver, float]] = {}  # IP -> (client, last_used)
        self._client_credentials_generation: dict[str, int] = {}
        # CPE tokens can remain valid after a password change. Keep them until
        # credentials change, the token check fails, or a fresh-login check is due.
        self._cpe_clients: dict[str, tuple[VendorDriver, float]] = {}  # CPE IP -> (client, cached_at)
        self._cpe_credentials_generation = 0
        self._cpe_fresh_login_periods: dict[str, set[object]] = {}
        self._cpe_login_retries: dict[str, tuple[int, int, float, str]] = {}
        self._cpe_auth_locks: dict[str, asyncio.Lock] = {}
        self._cpe_forced_login_checks: set[str] = set()
        self._cpe_request_locks: dict[str, asyncio.Lock] = {}
        # Keep only successful AP reports for recovery during this process.
        self._peer_snapshots: dict[str, dict] = {}
        self._last_config_poll: Optional[datetime] = None
        self._last_config_poll_hydrated = False
        self._poll_in_progress = False
        # Circuit breaker state
        self._failure_counts: dict[str, int] = {}
        self._backoff_until: dict[str, float] = {}
        # Alert cooldown tracking
        self._last_alert_time: dict[str, float] = {}
        self._enforce_running = False

    async def _check_config_backup_alert(self, ip: str) -> None:
        """Alert once when config polling fails repeatedly or stays stale."""
        status = db.get_config_backup_status(ip)
        if not status:
            return
        try:
            stale_hours = max(1, int(db.get_setting("config_backup_stale_hours", "48")))
        except (TypeError, ValueError):
            stale_hours = 48
        stale = True
        if status.get("backup_at"):
            try:
                stamp = datetime.fromisoformat(status["backup_at"])
                stale = datetime.now() - stamp > timedelta(hours=stale_hours)
            except (TypeError, ValueError):
                stale = True
        if int(status.get("config_poll_failures") or 0) < 3 and not stale:
            return
        if not db.claim_config_backup_alert(ip):
            return
        reason = "three config polls failed in a row" if int(status.get("config_poll_failures") or 0) >= 3 else f"no successful config backup for more than {stale_hours} hours"
        db.log_audit("scheduler", "config_backup.alert", "device", ip, reason)
        await self._notify_device_offline(ip, "config_backup", reason, skip_cooldown=True)

    async def start(self):
        """Start the background polling loop."""
        if self._running:
            return

        self._running = True
        self._task = asyncio.create_task(self._poll_loop())
        logger.info(f"Network poller started (interval: {self.poll_interval}s)")

    async def stop(self):
        """Stop the background polling loop."""
        self._running = False
        if self._task:
            self._task.cancel()
            try:
                await self._task
            except asyncio.CancelledError:
                pass
        logger.info("Network poller stopped")

    async def _poll_loop(self):
        """Main polling loop."""
        while self._running:
            try:
                await self._poll_all_aps()
                await self._poll_all_switches()

                # Prime configs for any device that has none yet, so the
                # compliance view isn't empty until the daily 4 AM poll runs.
                await self._poll_missing_configs()

                # Check if it's time for the scheduled daily config poll.
                await self._maybe_poll_configs()
            except Exception as e:
                logger.exception(f"Error in poll loop: {e}")

            await asyncio.sleep(self.poll_interval)

    def _evict_stale_clients(self):
        """Remove cached clients for devices no longer in the database, disabled, or expired by TTL."""
        known_ips = db.get_enabled_device_ips()
        now = time.time()
        stale = []
        for ip, (client, last_used) in self._clients.items():
            if ip not in known_ips or (now - last_used) > _CLIENT_IDLE_TTL_SECONDS:
                stale.append(ip)
        for ip in stale:
            del self._clients[ip]
        # Cap cache size by evicting oldest entries
        if len(self._clients) > _MAX_CLIENT_CACHE:
            sorted_by_age = sorted(self._clients.items(), key=lambda x: x[1][1])
            excess = len(self._clients) - _MAX_CLIENT_CACHE
            for ip, _ in sorted_by_age[:excess]:
                del self._clients[ip]
                stale.append(ip)
        if stale:
            logger.info(f"Evicted {len(stale)} stale client(s) from cache")
        self._evict_stale_cpe_clients(now)

    def _evict_stale_cpe_clients(self, now: float = None):
        """Enforce the CPE cache size limit without expiring sessions by age."""
        stale = []
        if len(self._cpe_clients) > _MAX_CLIENT_CACHE:
            sorted_by_age = sorted(self._cpe_clients.items(), key=lambda x: x[1][1])
            excess = len(self._cpe_clients) - _MAX_CLIENT_CACHE
            for ip, _ in sorted_by_age[:excess]:
                del self._cpe_clients[ip]
                stale.append(ip)
        if stale:
            logger.debug(f"Evicted {len(stale)} stale CPE client(s) from cache")

    def _get_cached_cpe_client(self, ip: str) -> Optional[VendorDriver]:
        """Return a cached CPE session, regardless of its age."""
        entry = self._cpe_clients.get(ip)
        if entry:
            return entry[0]
        return None

    def _credentials_current(self, generation: int, ip: str = None) -> bool:
        """Use a login result only while its credential generation is current.

        Capture the generation before reading credentials. Use or store a
        cached client, success marker, precheck result, or bank-info read only
        if that generation still matches. Otherwise discard the result and
        report failure, or retry with current credentials. All paths use this
        guard without an await between the guard and the use or store.
        An IP selects the AP/switch generation; otherwise use the CPE generation.
        """
        current = (self._cpe_credentials_generation if ip is None
                   else self._client_credentials_generation.get(ip, 0))
        return generation == current

    def _record_polled_identity(self, device_id: int, device_info,
                                generation: int, ip: str = None) -> None:
        """Record identity only from a current authenticated device-info read."""
        if not device_id or not self._credentials_current(generation, ip):
            return
        serial = _serial(getattr(device_info, "serial", None))
        if not serial:
            return
        mac = getattr(device_info, "mac", None)
        try:
            with db.get_db() as conn:
                result = record_identity(
                    conn, device_id, serial,
                    {"eth0": mac} if mac else {},
                )
            if result["status"] == "conflict":
                logger.warning("Identity conflict while polling device id %s", device_id)
            elif result["status"] == "failure":
                logger.warning("Identity observation failed for device id %s", device_id)
        except Exception:
            logger.exception("Identity observation failed for device id %s", device_id)

    def _cache_cpe_client(self, ip: str, client: VendorDriver,
                          generation: int = None):
        """Cache an authenticated CPE client."""
        if generation is not None and not self._credentials_current(generation):
            return False
        self._cpe_clients[ip] = (client, time.time())
        return True

    def _remove_cached_cpe_client(self, ip: str):
        """Remove a CPE client from the cache."""
        self._cpe_clients.pop(ip, None)

    def _cpe_login_retry_status(self, ip: str, generation: int) -> Optional[str]:
        """Return the last result while a failed-login retry delay is active."""
        retry = self._cpe_login_retries.get(ip)
        if retry is None or retry[0] != generation:
            return None
        if time.time() >= retry[2]:
            return None
        return retry[3]

    def _record_cpe_login_attempt(self, ip: str, generation: int, status: str):
        """Reset retry state on success or delay a failed fresh login."""
        if not self._credentials_current(generation):
            return
        if status == "ok":
            self._cpe_login_retries.pop(ip, None)
            return
        previous = self._cpe_login_retries.get(ip)
        failures = previous[1] + 1 if previous and previous[0] == generation else 1
        delay = min(
            _CPE_LOGIN_RETRY_BASE_SECONDS * (2 ** (failures - 1)),
            _CPE_LOGIN_RETRY_MAX_SECONDS,
        )
        self._cpe_login_retries[ip] = (
            generation, failures, time.time() + delay, status,
        )

    def _cpe_auth_check_period(self, settings: dict = None, now: datetime = None):
        """Return an active/near window key, or a daily key outside that window."""
        settings = settings if settings is not None else db.get_all_settings()
        if settings.get("schedule_enabled") == "true":
            days = {day.strip().lower()[:3] for day in settings.get("schedule_days", "").split(",")}
            active_days = days.intersection({"mon", "tue", "wed", "thu", "fri", "sat", "sun"})
            if active_days:
                from zoneinfo import ZoneInfo
                from .rollout_gate import firmware_window_key

                timezone_name = settings.get("schedule_timezone") or settings.get("timezone")
                try:
                    zone = ZoneInfo(timezone_name) if timezone_name and timezone_name != "auto" else None
                    if now is None:
                        now = datetime.now(zone) if zone else datetime.now().astimezone()
                    elif zone and now.tzinfo is None:
                        now = now.replace(tzinfo=zone)
                    elif zone:
                        now = now.astimezone(zone)
                    elif now.tzinfo is None:
                        now = now.astimezone()
                    active_key = firmware_window_key(settings, now)
                    if active_key:
                        return active_key

                    start_hour = int(settings["schedule_start_hour"])
                    for offset in range(8):
                        window_date = now.date() + timedelta(days=offset)
                        if window_date.strftime("%a").lower()[:3] not in active_days:
                            continue
                        window_start = datetime.combine(
                            window_date, datetime.min.time().replace(hour=start_hour), tzinfo=now.tzinfo
                        )
                        if now <= window_start <= now + _CPE_FRESH_LOGIN_LEAD:
                            return ("firmware", window_date.isoformat())
                    # The poller also runs without the scheduler. Keep its
                    # once-daily fresh-login check active between windows.
                    return now.date().isoformat()
                except (KeyError, TypeError, ValueError):
                    pass
        now = now or datetime.now().astimezone()
        return now.date().isoformat()

    def _fresh_cpe_login_due(self, cpe_ip: str, settings: dict = None,
                             now: datetime = None) -> bool:
        """Check each CPE once before a window or daily when no window applies."""
        period = self._cpe_auth_check_period(settings, now)
        return period is not None and not self._has_cpe_fresh_login_period(cpe_ip, period)

    def _get_cached_client(self, ip: str) -> Optional[VendorDriver]:
        """Get a cached client, updating its last-used timestamp."""
        entry = self._clients.get(ip)
        if entry:
            client, _ = entry
            self._clients[ip] = (client, time.time())
            return client
        return None

    def _cache_client(self, ip: str, client: VendorDriver):
        """Cache an authenticated client."""
        self._clients[ip] = (client, time.time())

    def _remove_cached_client(self, ip: str):
        """Remove a client from the cache."""
        self._clients.pop(ip, None)

    def _is_backed_off(self, ip: str) -> bool:
        """Check if a device is in backoff due to consecutive failures."""
        until = self._backoff_until.get(ip, 0)
        if time.time() < until:
            return True
        return False

    def _record_poll_success(self, ip: str):
        """Reset circuit breaker on successful poll."""
        self._failure_counts.pop(ip, None)
        self._backoff_until.pop(ip, None)

    def get_backoff_state(self, ip: str) -> dict:
        """Return the current backoff state for an API device row."""
        until = self._backoff_until.get(ip)
        active_until = None
        if until is not None and until > time.time():
            active_until = datetime.fromtimestamp(until, timezone.utc).isoformat()
        return {
            "consecutive_failures": self._failure_counts.get(ip, 0),
            "backoff_until": active_until,
        }

    def _clear_poll_backoff(self, ip: str):
        """End the current backoff wait without resetting failure history."""
        self._backoff_until.pop(ip, None)

    def _record_poll_failure(self, ip: str):
        """Increment failure count and set backoff if threshold exceeded."""
        count = self._failure_counts.get(ip, 0) + 1
        self._failure_counts[ip] = count
        if count >= _BACKOFF_THRESHOLD:
            cycles = min(2 ** (count - _BACKOFF_THRESHOLD), _MAX_BACKOFF_CYCLES)
            self._backoff_until[ip] = time.time() + (cycles * self.poll_interval)
            logger.debug(f"Device {ip} backed off for {cycles} cycles after {count} consecutive failures")

    async def _poll_all_aps(self):
        """Poll all enabled APs."""
        if self._poll_in_progress:
            logger.warning("Previous poll cycle still running, skipping AP poll")
            return

        self._poll_in_progress = True
        try:
            self._evict_stale_clients()
            generations = self._client_credentials_generation.copy()
            cpe_generation = self._cpe_credentials_generation
            aps = db.get_access_points(enabled_only=True)

            if not aps:
                return

            logger.debug(f"Polling {len(aps)} APs")

            concurrency = int(db.get_setting("poller_concurrency", "10"))
            semaphore = asyncio.Semaphore(concurrency)

            async def poll_with_limit(ap):
                async with semaphore:
                    await self._poll_ap(
                        ap, generation=generations.get(ap["ip"], 0),
                        cpe_generation=cpe_generation,
                    )

            await asyncio.gather(*[poll_with_limit(ap) for ap in aps], return_exceptions=True)

            # Broadcast updated topology
            if self.broadcast_func:
                topology = self.get_topology()
                await self.broadcast_func({
                    "type": "topology_update",
                    "topology": topology,
                })
        finally:
            self._poll_in_progress = False

    def _check_uptime_transition(self, ip: str, device_type: str, was_error, now_error):
        """Record uptime event if device state changed."""
        was_down = bool(was_error)
        is_down = bool(now_error)
        if was_down and not is_down:
            db.record_uptime_event(ip, device_type, "up")
            try:
                loop = asyncio.get_running_loop()
                loop.create_task(self._notify_device_recovered(ip, device_type))
            except RuntimeError:
                pass  # No event loop (e.g., in sync test context)
        elif not was_down and is_down:
            db.record_uptime_event(ip, device_type, "down", details=str(now_error)[:200] if now_error else None)
            try:
                loop = asyncio.get_running_loop()
                loop.create_task(self._notify_device_offline(ip, device_type, str(now_error)[:200] if now_error else "Unknown error"))
            except RuntimeError:
                pass  # No event loop (e.g., in sync test context)

    async def _notify_device_offline(self, ip: str, device_type: str, error: str,
                                    skip_cooldown: bool = False):
        """Send notifications when a device goes offline."""
        try:
            if db.get_setting("alert_device_offline_enabled", "true") != "true":
                return
            cooldown = int(db.get_setting("alert_device_offline_cooldown_minutes", "60")) * 60
            last_alert = self._last_alert_time.get(ip, 0)
            if not skip_cooldown and time.time() - last_alert < cooldown:
                return
            self._last_alert_time[ip] = time.time()

            from . import slack, snmp, email_notifier
            try:
                await slack.notify_device_offline(ip, device_type, error)
            except Exception as e:
                logger.debug(f"Slack device offline notification failed: {e}")
            try:
                await snmp.notify_device_offline(ip, device_type, error)
            except Exception as e:
                logger.debug(f"SNMP device offline notification failed: {e}")
            try:
                from . import webhooks
                await webhooks.notify_device_offline(ip, device_type, error)
            except Exception as e:
                logger.debug(f"Webhook device offline notification failed: {e}")
            try:
                await email_notifier.notify_device_offline(ip, device_type, error)
            except Exception as e:
                logger.debug(f"Email device offline notification failed: {e}")
        except Exception as e:
            logger.error(f"Device offline alert dispatch error: {e}")

    async def _notify_device_recovered(self, ip: str, device_type: str):
        """Send notifications when a device recovers."""
        try:
            if db.get_setting("alert_device_offline_enabled", "true") != "true":
                return
            # Only send recovery if we previously sent an offline alert
            if ip not in self._last_alert_time:
                return
            self._last_alert_time.pop(ip, None)

            from . import slack, snmp, email_notifier
            try:
                await slack.notify_device_recovered(ip, device_type)
            except Exception as e:
                logger.debug(f"Slack device recovered notification failed: {e}")
            try:
                await snmp.notify_device_recovered(ip, device_type)
            except Exception as e:
                logger.debug(f"SNMP device recovered notification failed: {e}")
            try:
                from . import webhooks
                await webhooks.notify_device_recovered(ip, device_type)
            except Exception as e:
                logger.debug(f"Webhook device recovered notification failed: {e}")
            try:
                await email_notifier.notify_device_recovered(ip, device_type)
            except Exception as e:
                logger.debug(f"Email device recovered notification failed: {e}")
        except Exception as e:
            logger.error(f"Device recovered alert dispatch error: {e}")

    async def _poll_ap(self, ap: dict, *, generation: int = None,
                       cpe_generation: int = None):
        """Poll a single AP for CPE data."""
        ip = ap["ip"]
        if generation is None:
            generation = self._client_credentials_generation.get(ip, 0)
        if cpe_generation is None:
            cpe_generation = self._cpe_credentials_generation
        username, password = ap["username"], ap["password"]
        prev_error = ap.get("last_error")

        if self._is_backed_off(ip):
            logger.debug(f"Skipping backed-off device {ip}")
            return

        try:
            # Get or create authenticated client
            client, error = await self._get_client(
                ip, username, password, generation=generation
            )

            if not client:
                db.update_ap_status(ip, last_error=error)
                self._check_uptime_transition(ip, "ap", prev_error, error)
                self._record_poll_failure(ip)
                return

            # Get AP info
            ap_info = await client.get_ap_info()

            # Detect stale session: if login succeeded but API returned no data,
            # the token likely expired on the device side.  Invalidate the cached
            # client, re-authenticate, and retry once.
            if not ap_info.get("model") and not ap_info.get("firmware_version") and not ap_info.get("system_name"):
                logger.info(f"Stale session detected for {ip}, re-authenticating")
                self._remove_cached_client(ip)
                client, error = await self._get_client(
                    ip, username, password, generation=generation
                )
                if not client:
                    db.update_ap_status(ip, last_error=error)
                    self._check_uptime_transition(ip, "ap", prev_error, error)
                    self._record_poll_failure(ip)
                    return
                ap_info = await client.get_ap_info()
            location = ap_info.get("location")  # Don't fall back to zone

            # Auto-assign to site based on location
            site_id = ap.get("tower_site_id")
            if location:
                # Check if we need to create/update site assignment
                current_site = None
                if site_id:
                    current_site = db.get_tower_site(site_id)

                # Update site if location changed or no site assigned
                if not site_id or (current_site and current_site["name"].lower() != location.lower()):
                    new_site_id = self._get_or_create_site(location)
                    if new_site_id:
                        site_id = new_site_id
                        db.upsert_access_point(
                            ip, ap["username"], ap["password"], site_id
                        )

            # Fetch bank info for AP
            bank_kwargs = {}
            bank_warning = None
            device_info = None
            try:
                device_info = await client.get_device_info()
                if hasattr(client, "get_bootbank_info"):
                    bank_read = await client.get_bootbank_info()
                    bank_warning = bank_read.warning
                    if not bank_warning:
                        bank_kwargs = {
                            "bank1_version": bank_read.bank1_version,
                            "bank2_version": bank_read.bank2_version,
                            "active_bank": bank_read.active_bank,
                        }
                else:
                    bank_kwargs = {
                        "bank1_version": device_info.bank1_version,
                        "bank2_version": device_info.bank2_version,
                        "active_bank": device_info.active_bank,
                    }
            except Exception as e:
                bank_warning = f"Boot bank read failed ({type(e).__name__})"
            if bank_warning:
                logger.warning("AP boot bank read warning: %s", bank_warning)

            if device_info is not None:
                self._record_polled_identity(ap.get("id"), device_info, generation, ip)

            db.update_ap_status(
                ip,
                last_seen=datetime.now().isoformat(),
                last_error=bank_warning,
                system_name=ap_info.get("system_name"),
                model=ap_info.get("model"),
                mac=ap_info.get("mac"),
                firmware_version=ap_info.get("firmware_version"),
                location=location,
                **bank_kwargs,
            )
            self._check_uptime_transition(ip, "ap", prev_error, None)

            # Get connected CPEs
            cpes = await client.get_connected_cpes()
            self._record_peer_snapshot(ip, client, cpes)

            # Capture this AP's live radio params (channel / BW / freq / kit)
            # so the link-budget UI has up-to-date inputs for every AP.
            radio = getattr(client, "last_radio_params", None) or {}
            channel = radio.get("channel")
            bw_mhz = radio.get("channel_width_mhz")
            db.update_ap_radio_params(
                ip,
                channel=channel,
                bandwidth_mhz=bw_mhz,
                frequency_mhz=radio.get("frequency_mhz"),
                antenna_kit=radio.get("antenna_kit"),
            )

            # Upsert current CPEs, then prune any that are no longer attached.
            # The previous clear-then-upsert pattern destroyed per-poll outcome
            # columns (last_config_poll_at/status/error) populated by the
            # config poller every cycle.
            from updater import link_budget
            peer_macs_by_ip = {}
            for cpe in cpes:
                mac = db._normalize_cpe_radio_mac(cpe.mac)
                if cpe.ip and mac:
                    peer_macs_by_ip.setdefault(cpe.ip, set()).add(mac)
            held_cpe_ips = {peer_ip for peer_ip, macs in peer_macs_by_ip.items()
                            if len(macs) > 1}
            for _ in held_cpe_ips:
                logger.warning("Held CPE observations: conflicting radio MACs in one AP poll")
            for cpe in cpes:
                if cpe.ip in held_cpe_ips:
                    continue
                # Derive how much rain this link can tolerate before signal
                # drops below the MCS1 floor. Skipped (None) when any input
                # is missing — frontend falls back to legacy dBm bucketing.
                # Use the same value we display (primary_signal, rxPower-first)
                # so the rain/reliability health agrees with the shown signal.
                rssi_for_budget = cpe.primary_signal
                cpe.max_rain_mm_hr = link_budget.max_survivable_rain_mm_hr(
                    rssi_dbm=rssi_for_budget,
                    distance_m=cpe.link_distance,
                    channel=channel,
                    channel_width_mhz=bw_mhz,
                )
                cpe_data = {
                    "ip": cpe.ip,
                    "mac": cpe.mac,
                    "system_name": cpe.system_name,
                    "model": cpe.model,
                    "firmware_version": cpe.firmware_version,
                    "link_distance": cpe.link_distance,
                    "rx_power": cpe.rx_power,
                    "combined_signal": cpe.combined_signal,
                    "last_local_rssi": cpe.last_local_rssi,
                    "tx_rate": cpe.tx_rate,
                    "rx_rate": cpe.rx_rate,
                    "mcs": cpe.mcs,
                    "link_uptime": cpe.link_uptime,
                    "signal_health": cpe.signal_health.value,
                    "target_rssi_dbm": cpe.target_rssi_dbm,
                    "snr_db": cpe.snr_db,
                    "sector_tx": cpe.sector_tx,
                    "sector_rx": cpe.sector_rx,
                    "antenna_kit": cpe.antenna_kit,
                    "max_rain_mm_hr": cpe.max_rain_mm_hr,
                }
                if db.upsert_cpe(ip, cpe_data) is False:
                    held_cpe_ips.add(cpe.ip)
            db.prune_stale_cpes(ip, [cpe.ip for cpe in cpes if cpe.ip])

            logger.debug(f"Polled {ip}: {len(cpes)} CPEs")

            # Probe CPE auth and fetch bank info concurrently
            cpe_ips_to_probe = [cpe.ip for cpe in cpes
                                if cpe.ip and cpe.ip not in held_cpe_ips]
            if cpe_ips_to_probe:
                cpe_sem = asyncio.Semaphore(3)

                async def probe_cpe(cpe_ip):
                    async with cpe_sem:
                        lock = self._cpe_request_locks.setdefault(cpe_ip, asyncio.Lock())
                        async with lock:
                            username, password = ap["username"], ap["password"]
                            status = await self._probe_cpe_auth(
                                cpe_ip, username, password,
                                credential_generation=cpe_generation,
                            )
                            if not self._credentials_current(cpe_generation):
                                return
                            db.update_cpe_auth_status(ip, cpe_ip, status)
                            if status == "ok":
                                cpe_client = self._get_cached_cpe_client(cpe_ip)
                                cpe_device = db.get_device(cpe_ip)
                                if cpe_client and cpe_device and cpe_device.get("role") == "cpe":
                                    try:
                                        cpe_info = await cpe_client.get_device_info()
                                        self._record_polled_identity(
                                            cpe_device.get("id"), cpe_info, cpe_generation,
                                        )
                                    except Exception as e:
                                        logger.debug("CPE identity read failed for %s: %s", cpe_ip, e)
                                await self._maybe_fetch_cpe_banks(
                                    ip, cpe_ip, username, password,
                                    credential_generation=cpe_generation,
                                )

                await asyncio.gather(
                    *[probe_cpe(cpe_ip) for cpe_ip in cpe_ips_to_probe],
                    return_exceptions=True,
                )

            # A failed boot bank read makes this poll a failure. Keep the last
            # good bank values, report its warning, and let backoff count it.
            if bank_warning:
                self._record_poll_failure(ip)
            else:
                self._record_poll_success(ip)

        except Exception as e:
            logger.error(f"Error polling {ip}: {e}")
            db.update_ap_status(ip, last_error=str(e))
            self._check_uptime_transition(ip, "ap", prev_error, str(e))
            self._record_poll_failure(ip)
            self._remove_cached_client(ip)

    async def _get_client(self, ip: str, username: str, password: str,
                          vendor: str = "tachyon", generation: int = None) -> tuple:
        """Get authenticated client, reusing existing session if possible.

        Returns (client, None) on success or (None, error_string) on failure.
        """
        if generation is None:
            generation = self._client_credentials_generation.get(ip, 0)
        if not self._credentials_current(generation, ip):
            return None, "Credentials changed during poll"
        cached = self._get_cached_client(ip)
        if cached:
            return cached, None

        try:
            driver_cls = get_driver(vendor)
        except KeyError:
            return None, f"Unknown vendor: {vendor}"

        client = driver_cls(ip, username, password)

        result = await client.connect()
        if not self._credentials_current(generation, ip):
            return None, "Credentials changed during login"
        if result is True:
            self._cache_client(ip, client)
            return client, None

        return None, result if isinstance(result, str) else "Login failed"

    def _get_or_create_site(self, location: str) -> Optional[int]:
        """Get or create a tower site by location name."""
        if not location:
            return None

        # Check if site exists
        existing = db.get_tower_site_by_name(location)
        if existing:
            return existing["id"]

        # Create new site
        try:
            site_id = db.create_tower_site(location)
            logger.info(f"Auto-created tower site: {location}")
            return site_id
        except Exception as e:
            logger.error(f"Failed to create site {location}: {e}")
            return None

    async def _check_cpe_auth(self, cpe_ip: str, username: str, password: str,
                              force_fresh_login: bool = False,
                              credential_generation: int = None) -> str:
        """Check if we can authenticate to a CPE.

        Tries authentication in order:
        1. Parent AP's credentials
        2. Global default device credentials (if enabled)

        Returns "ok", "auth_failed", or "unreachable".

        A lightweight authenticated call checks the cached token on every poll.
        A fresh login also runs once per active maintenance window, or once a
        day when no maintenance window applies.
        """
        generation = (self._cpe_credentials_generation
                      if credential_generation is None else credential_generation)
        if not self._credentials_current(generation):
            return "unreachable"
        force_fresh_login = force_fresh_login or cpe_ip in self._cpe_forced_login_checks
        # Fast path: a cached session we authenticated on an earlier cycle.
        cached = self._get_cached_cpe_client(cpe_ip)
        if cached:
            try:
                state = await cached.session_valid()
            except Exception as e:
                logger.debug(f"CPE session check failed for {cpe_ip}: {e}")
                state = "unreachable"
            if not self._credentials_current(generation):
                return "unreachable"
            if state == "ok":
                self._cpe_login_retries.pop(cpe_ip, None)
                if not force_fresh_login:
                    return "ok"
                self._remove_cached_cpe_client(cpe_ip)
            if state == "unreachable":
                # Don't re-login a device that's currently offline; report it and
                # keep the cached client so we can revalidate once it's back.
                return "unreachable"
            # "expired" — token no longer accepted; drop it and re-authenticate.
            self._remove_cached_cpe_client(cpe_ip)

        retry_status = self._cpe_login_retry_status(cpe_ip, generation)
        if retry_status is not None:
            return retry_status

        # Get effective credentials (device-specific or global defaults)
        effective_user, effective_pass = credentials.get_device_credentials(username, password)

        try:
            client = get_driver("tachyon")(cpe_ip, effective_user, effective_pass, timeout=10)
            status = _classify_cpe_connect(await client.connect())
            if not self._credentials_current(generation):
                return "unreachable"
            if status == "ok":
                self._cache_cpe_client(cpe_ip, client, generation)
                self._record_cpe_login_attempt(cpe_ip, generation, status)
                return "ok"
            if status != "auth_failed":
                self._record_cpe_login_attempt(cpe_ip, generation, status)
                return status

            # AP credentials were rejected — try global defaults as fallback.
            # Classify the fallback result the same way, so a network failure on
            # the second attempt reports "unreachable" rather than "auth_failed".
            if effective_user == username and credentials.is_device_auth_enabled():
                default_config = credentials.get_device_auth_config()
                # Retry with the global defaults unless they're identical to the
                # credentials we just tried — compare the full tuple, since a
                # client may share the AP's username but use a different password.
                if (default_config.username, default_config.password) != (effective_user, effective_pass):
                    logger.debug(f"Trying global default credentials for CPE {cpe_ip}")
                    client = get_driver("tachyon")(cpe_ip, default_config.username, default_config.password, timeout=10)
                    status = _classify_cpe_connect(await client.connect())
                    if not self._credentials_current(generation):
                        return "unreachable"
                    if status == "ok":
                        self._cache_cpe_client(cpe_ip, client, generation)
                    self._record_cpe_login_attempt(cpe_ip, generation, status)
                    return status

            self._record_cpe_login_attempt(cpe_ip, generation, "auth_failed")
            return "auth_failed"
        except Exception as e:
            logger.debug("CPE auth probe failed for %s (%s)", cpe_ip, type(e).__name__)
            self._record_cpe_login_attempt(cpe_ip, generation, "unreachable")
            return "unreachable"

    async def _probe_cpe_auth(self, cpe_ip: str, username: str, password: str,
                              settings: dict = None, now: datetime = None,
                              credential_generation: int = None) -> str:
        """Check a CPE and record a due period only after fresh login succeeds."""
        fresh_login_due = self._fresh_cpe_login_due(cpe_ip, settings, now)
        return await self.check_cpe_auth_for_period(
            cpe_ip, username, password, settings, now,
            force_fresh_login=fresh_login_due,
            validate_cached_session=True,
            credential_generation=credential_generation,
        )

    async def check_cpe_auth_for_period(
        self, cpe_ip: str, username: str, password: str,
        settings: dict = None, now: datetime = None, *,
        force_fresh_login: bool, validate_cached_session: bool,
        credential_generation: int = None,
    ) -> str:
        """Serialize CPE login checks and reuse a fresh login for this period."""
        generation = (self._cpe_credentials_generation
                      if credential_generation is None else credential_generation)
        lock = self._cpe_auth_locks.get(cpe_ip)
        if lock is None:
            lock = asyncio.Lock()
            self._cpe_auth_locks[cpe_ip] = lock
        async with lock:
            if not self._credentials_current(generation):
                return "unreachable"
            if self.has_successful_cpe_fresh_login(cpe_ip, settings, now):
                if not validate_cached_session:
                    return "ok"
                status = await self._check_cpe_auth(
                    cpe_ip, username, password,
                    credential_generation=generation,
                )
                return status if self._credentials_current(generation) else "unreachable"

            # Keep the three-argument hook used by the trusted session proof.
            # The per-CPE lock owns this flag until the auth check completes.
            if force_fresh_login:
                self._cpe_forced_login_checks.add(cpe_ip)
            try:
                status = await self._check_cpe_auth(
                    cpe_ip, username, password,
                    credential_generation=generation,
                )
            finally:
                self._cpe_forced_login_checks.discard(cpe_ip)
            if not self._credentials_current(generation):
                return "unreachable"
            if force_fresh_login and status == "ok":
                self.record_cpe_fresh_login_check(
                    cpe_ip, settings, now, credential_generation=generation,
                )
            return status

    def record_cpe_fresh_login_check(self, cpe_ip: str, settings: dict = None,
                                     now: datetime = None, *,
                                     credential_generation: int = None):
        """Record a successful login for this CPE's window and daily periods."""
        generation = (self._cpe_credentials_generation
                      if credential_generation is None else credential_generation)
        if not self._credentials_current(generation):
            return
        period = self._cpe_auth_check_period(settings, now)
        if period is not None:
            day_key = period[1] if isinstance(period, tuple) else period
            markers = self._cpe_fresh_login_periods.setdefault(cpe_ip, set())
            markers.difference_update(
                {
                    marker for marker in markers
                    if (marker[1] if isinstance(marker, tuple) else marker) != day_key
                }
            )
            markers.add(period)
            markers.add(day_key)

    def has_successful_cpe_fresh_login(self, cpe_ip: str, settings: dict = None,
                                       now: datetime = None) -> bool:
        """Return whether this CPE logged in successfully during this period."""
        period = self._cpe_auth_check_period(settings, now)
        return period is not None and self._has_cpe_fresh_login_period(cpe_ip, period)

    def _has_cpe_fresh_login_period(self, cpe_ip: str, period: object) -> bool:
        """Match daily and window markers without reusing across distinct windows."""
        markers = self._cpe_fresh_login_periods.get(cpe_ip, set())
        if period in markers:
            return True

        # A daily login cannot satisfy a window precheck: admission requires a
        # fresh login during that window. A successful window login can satisfy
        # the daily check later that day, avoiding an immediate second login.
        if isinstance(period, tuple):
            return False

        day_key = period
        day_windows = {
            marker for marker in markers
            if isinstance(marker, tuple) and marker[1] == day_key
        }
        # A successful window login also satisfies the daily poller check.
        return bool(day_windows)

    def invalidate_cpe_clients(self):
        """Drop all CPE sessions after credentials shared by CPEs change."""
        self._cpe_credentials_generation += 1
        self._cpe_clients.clear()
        self._cpe_fresh_login_periods.clear()
        self._cpe_login_retries.clear()

    async def _maybe_fetch_cpe_banks(self, ap_ip: str, cpe_ip: str,
                                      username: str, password: str,
                                      credential_generation: int = None):
        """Fetch CPE bank info if newly discovered or >24h since last fetch."""
        generation = (self._cpe_credentials_generation
                      if credential_generation is None else credential_generation)
        if not self._credentials_current(generation):
            return
        try:
            last_fetched = db.get_cpe_bank_last_fetched(ap_ip, cpe_ip)
            if last_fetched:
                age = (datetime.now() - datetime.fromisoformat(last_fetched)).total_seconds()
                if age < 86400:  # 24 hours
                    return

            # Reuse the session the auth probe just cached (this only runs after
            # _check_cpe_auth returned "ok", so the cached session was just
            # validated this cycle) — no extra login on the device's audit log.
            # Only log in fresh if there's no cached client.
            client = self._get_cached_cpe_client(cpe_ip)
            if not client:
                client = get_driver("tachyon")(cpe_ip, username, password, timeout=15)
                result = await client.connect()
                if result is not True or not self._credentials_current(generation):
                    return
                self._cache_cpe_client(cpe_ip, client, generation)

            info = await client.get_device_info()
            if not self._credentials_current(generation):
                return
            if info.bank1_version or info.bank2_version:
                db.update_cpe_bank_info(
                    ap_ip, cpe_ip,
                    info.bank1_version, info.bank2_version, info.active_bank
                )
                logger.debug(f"Fetched bank info for CPE {cpe_ip}: "
                           f"B1={info.bank1_version} B2={info.bank2_version} "
                           f"active={info.active_bank}")
        except Exception as e:
            logger.debug(f"Failed to get bank info for CPE {cpe_ip}: {e}")

    def invalidate_client(self, ip: str, *, invalidate_cpe_sessions: bool = True):
        """Remove a device client and, when needed, inherited CPE sessions."""
        self._client_credentials_generation[ip] = self._client_credentials_generation.get(ip, 0) + 1
        self._remove_cached_client(ip)
        self._clear_poll_backoff(ip)
        self._failure_counts.pop(ip, None)
        # CPE sessions inherit credentials from APs, not switches.
        if invalidate_cpe_sessions:
            self.invalidate_cpe_clients()

    def get_latest_peer_snapshots(self) -> dict[str, dict]:
        """Return copies of successful AP peer reports and their poll times."""
        return {
            ip: {"observed_at": snapshot["observed_at"],
                 "peers": list(snapshot["peers"])}
            for ip, snapshot in self._peer_snapshots.items()
        }

    def _record_peer_snapshot(self, ip: str, client, peers: list) -> None:
        """Store only a successful parsed peer report."""
        if getattr(client, "last_connected_cpes_valid", True) is True:
            self._peer_snapshots[ip] = {
                "observed_at": time.monotonic(),
                "peers": list(peers),
            }

    async def poll_ap_now(self, ip: str) -> bool:
        """Trigger immediate poll of a specific AP."""
        generation = self._client_credentials_generation.get(ip, 0)
        cpe_generation = self._cpe_credentials_generation
        ap = db.get_access_point(ip)
        if not ap:
            return False

        # A manual request ends the wait, but keeps the count so another failed
        # request resumes backoff instead of repeatedly bypassing the threshold.
        self._clear_poll_backoff(ip)
        await self._poll_ap(ap, generation=generation, cpe_generation=cpe_generation)
        refreshed = db.get_access_point(ip)

        # Broadcast update
        if self.broadcast_func:
            topology = self.get_topology()
            await self.broadcast_func({
                "type": "topology_update",
                "topology": topology,
            })

        return bool(refreshed and not refreshed.get("last_error"))

    async def _poll_all_switches(self):
        """Poll all enabled switches."""
        generations = self._client_credentials_generation.copy()
        switches = db.get_switches(enabled_only=True)
        if not switches:
            return

        logger.debug(f"Polling {len(switches)} switches")

        concurrency = int(db.get_setting("poller_concurrency", "10"))
        semaphore = asyncio.Semaphore(concurrency)

        async def poll_with_limit(sw):
            async with semaphore:
                await self._poll_switch(sw, generation=generations.get(sw["ip"], 0))

        await asyncio.gather(*[poll_with_limit(sw) for sw in switches], return_exceptions=True)

    async def _poll_switch(self, sw: dict, *, generation: int = None):
        """Poll a single switch for status info."""
        ip = sw["ip"]
        if generation is None:
            generation = self._client_credentials_generation.get(ip, 0)
        prev_error = sw.get("last_error")

        if self._is_backed_off(ip):
            logger.debug(f"Skipping backed-off switch {ip}")
            return

        try:
            client, error = await self._get_client(
                ip, sw["username"], sw["password"], generation=generation
            )

            if not client:
                db.update_switch_status(ip, last_error=error)
                self._check_uptime_transition(ip, "switch", prev_error, error)
                return

            ap_info = await client.get_ap_info()

            # Detect stale session (same logic as _poll_ap)
            if not ap_info.get("model") and not ap_info.get("firmware_version") and not ap_info.get("system_name"):
                logger.info(f"Stale session detected for switch {ip}, re-authenticating")
                self._remove_cached_client(ip)
                client, error = await self._get_client(
                    ip, sw["username"], sw["password"], generation=generation
                )
                if not client:
                    db.update_switch_status(ip, last_error=error)
                    self._check_uptime_transition(ip, "switch", prev_error, error)
                    return
                ap_info = await client.get_ap_info()

            location = ap_info.get("location")

            # Auto-assign to site based on location
            site_id = sw.get("tower_site_id")
            if location:
                current_site = None
                if site_id:
                    current_site = db.get_tower_site(site_id)

                if not site_id or (current_site and current_site["name"].lower() != location.lower()):
                    new_site_id = self._get_or_create_site(location)
                    if new_site_id:
                        site_id = new_site_id
                        db.upsert_switch(ip, sw["username"], sw["password"], site_id)

            bank_kwargs = {}
            device_info = None
            try:
                device_info = await client.get_device_info()
                bank_kwargs = {
                    "bank1_version": device_info.bank1_version,
                    "bank2_version": device_info.bank2_version,
                    "active_bank": device_info.active_bank,
                }
            except Exception as e:
                logger.debug(f"Failed to get bank info for switch {ip}: {e}")

            if device_info is not None:
                self._record_polled_identity(sw.get("id"), device_info, generation, ip)

            db.update_switch_status(
                ip,
                last_seen=datetime.now().isoformat(),
                last_error=None,
                system_name=ap_info.get("system_name"),
                model=ap_info.get("model"),
                mac=ap_info.get("mac"),
                firmware_version=ap_info.get("firmware_version"),
                location=location,
                **bank_kwargs,
            )

            self._check_uptime_transition(ip, "switch", prev_error, None)
            self._record_poll_success(ip)
            logger.debug(f"Polled switch {ip}")

            try:
                bridge_entries = await client.get_bridge_table()
                db.replace_switch_bridge_entries(ip, bridge_entries)
            except Exception as e:
                logger.debug(f"Failed to fetch bridge table for switch {ip}: {e}")

        except Exception as e:
            logger.error(f"Error polling switch {ip}: {e}")
            db.update_switch_status(ip, last_error=str(e))
            self._check_uptime_transition(ip, "switch", prev_error, str(e))
            self._record_poll_failure(ip)
            self._remove_cached_client(ip)

    async def poll_switch_now(self, ip: str) -> bool:
        """Trigger immediate poll of a specific switch."""
        generation = self._client_credentials_generation.get(ip, 0)
        sw = db.get_switch(ip)
        if not sw:
            return False

        await self._poll_switch(sw, generation=generation)

        if self.broadcast_func:
            topology = self.get_topology()
            await self.broadcast_func({
                "type": "topology_update",
                "topology": topology,
            })

        return True

    # ------------------------------------------------------------------
    # Config polling
    # ------------------------------------------------------------------

    async def _poll_missing_configs(self):
        """Fetch configs for enabled devices that have none cached yet.

        Runs every poll cycle but only polls devices without any stored config,
        so the work is O(new devices) after the first successful poll per device.
        Failures fall through quietly — they'll be retried next cycle.
        """
        try:
            if db.get_setting("config_poll_enabled", "true") != "true":
                return

            missing = db.get_enabled_ips_missing_device_configs()
            if not missing:
                return

            logger.info(f"Priming initial configs for {len(missing)} device(s)")
            await self.poll_configs_for_ips(missing)
        except Exception as e:
            logger.debug(f"_poll_missing_configs error: {e}")

    def _hydrate_last_config_poll(self) -> None:
        """Load the persisted last-poll timestamp from settings (one-time per process).

        Without this, a manager that restarts after the daily window would lose
        the in-memory _last_config_poll and skip the day silently.

        Fallback: if the `last_config_poll_at` setting is missing or
        unparseable but `device_configs` has live rows, derive the timestamp
        from MAX(fetched_at). This unblocks managers upgraded from a build
        that predates the persistence added in #67 — without it, those
        managers would silently wait for the next 04:00 window even though
        cached configs are days stale. Real fresh installs (no setting AND
        no rows) keep the previous behavior: `_last_config_poll` stays None
        and `_poll_missing_configs` handles brand-new devices.

        Note: _last_config_poll is intentionally a *naive* datetime — it
        records the wall-clock instant we polled, and the catch-up branch
        compares it via duration math (datetime.now() - _last_config_poll).
        Don't mix it with the tz-aware now_local used by the hour gate.
        """
        if self._last_config_poll_hydrated:
            return
        self._last_config_poll_hydrated = True
        raw = db.get_setting("last_config_poll_at")
        if raw:
            try:
                self._last_config_poll = datetime.fromisoformat(raw)
                return
            except (ValueError, TypeError):
                logger.warning("Stored last_config_poll_at is unparseable: %r", raw)

        fallback = db.get_latest_config_fetched_at()
        if fallback:
            self._last_config_poll = self._parse_fallback_fetched_at(fallback)

    @staticmethod
    def _parse_fallback_fetched_at(raw: str) -> Optional[datetime]:
        """Parse a `device_configs.fetched_at` value for hydration fallback.

        Two writers produce this column. `save_device_config` uses
        `datetime.now().isoformat()` — naive local, `T` separator. The
        schema's `CURRENT_TIMESTAMP` default would produce naive UTC with
        a space separator. Map both to naive local so catch-up math stays
        in one timezone, then clamp to `datetime.now()` so a future-dated
        row (clock skew, residual UTC quirk) can't suppress catch-up by
        making `stale_for` negative.
        """
        try:
            parsed = datetime.fromisoformat(raw)
        except (ValueError, TypeError):
            logger.warning("Fallback fetched_at unparseable: %r", raw)
            return None
        if "T" not in raw:
            parsed = (
                parsed.replace(tzinfo=timezone.utc)
                .astimezone()
                .replace(tzinfo=None)
            )
        now = datetime.now()
        return now if parsed > now else parsed

    def _record_last_config_poll(self) -> None:
        """Stamp _last_config_poll and persist it so a restart after the daily
        window doesn't silently skip a day."""
        ts = datetime.now()
        self._last_config_poll = ts
        self._last_config_poll_hydrated = True
        try:
            db.set_setting("last_config_poll_at", ts.isoformat())
        except Exception as e:
            logger.warning("Failed to persist last_config_poll_at: %s", e)

    async def _maybe_poll_configs(self):
        """Run config poll + auto-enforce daily at 4 AM local time, with
        catch-up if the manager was down during the configured window."""
        try:
            if db.get_setting("config_poll_enabled", "true") != "true":
                return

            self._hydrate_last_config_poll()

            # Resolve the configured zone before either daily polling or
            # stale catch-up. Automatic polling must not use the host zone.
            tz_name = db.get_setting("timezone", "auto")
            try:
                if not tz_name or tz_name == "auto":
                    tz_name = await services.get_timezone()
                if not tz_name:
                    raise ValueError("Manager timezone resolution returned no zone")
                tz = ZoneInfo(tz_name)
            except Exception as e:
                logger.error("Skipping automatic config poll: Manager timezone is unavailable: %s", e)
                return

            now_local = datetime.now(tz)
            try:
                target_hour = int(db.get_setting("config_enforce_hour", "4"))
            except (TypeError, ValueError):
                target_hour = 4

            # Catch-up: if we have a previous poll and it's been >25h since
            # then, the daily window was missed (manager was down). Run now,
            # outside the hour gate, so the day isn't silently skipped.
            # The 1-hour grace prevents triggering right before the next
            # scheduled window would fire on its own.
            if self._last_config_poll is not None:
                stale_for = datetime.now() - self._last_config_poll
                if stale_for > timedelta(hours=25):
                    logger.info(
                        "Config poll catch-up: last successful poll was %s ago "
                        "(threshold 25h); running now",
                        stale_for,
                    )
                    await self.poll_all_configs()
                    if (config_write_guard.automatic_config_writes_allowed()
                            and db.get_setting("config_auto_enforce", "false") == "true"):
                        await self._auto_enforce_compliance()
                    return

            # Only run during the target hour
            if now_local.hour != target_hour:
                return

            # Don't run again if we already polled today
            if self._last_config_poll:
                last_local = self._last_config_poll
                if not last_local.tzinfo:
                    last_local = last_local.replace(tzinfo=tz)
                if last_local.date() == now_local.date():
                    return

            logger.info(f"Starting scheduled config poll (daily at {target_hour}:00)")
            await self.poll_all_configs()

            # After polling, check if auto-enforce is enabled
            if (config_write_guard.automatic_config_writes_allowed()
                    and db.get_setting("config_auto_enforce", "false") == "true"):
                await self._auto_enforce_compliance()
        except Exception as e:
            logger.error(f"Error checking config poll schedule: {e}")

    async def poll_all_configs(self):
        """Fetch configs from all managed devices."""
        generations = self._client_credentials_generation.copy()
        cpe_generation = self._cpe_credentials_generation
        aps = db.get_access_points(enabled_only=True)
        switches = db.get_switches(enabled_only=True)
        all_cpes = db.get_all_cpes()

        # Build list of devices to poll: (ip, username, password, model, role)
        devices = []
        for ap in aps:
            devices.append((ap["ip"], ap["username"], ap["password"], ap.get("model"), "ap",
                            generations.get(ap["ip"], 0), ap["ip"]))
        for sw in switches:
            devices.append((sw["ip"], sw["username"], sw["password"], sw.get("model"), "switch",
                            generations.get(sw["ip"], 0), sw["ip"]))
        ap_dict = db.get_all_access_points_dict(enabled_only=False)
        for cpe in all_cpes:
            if cpe.get("auth_status") == "ok" and cpe.get("ip"):
                # Use parent AP credentials for CPE (batch lookup)
                ap = ap_dict.get(cpe["ap_ip"])
                if ap:
                    devices.append((cpe["ip"], ap["username"], ap["password"], cpe.get("model"), "cpe",
                                    cpe_generation, None))

        if not devices:
            self._record_last_config_poll()
            return

        logger.info(f"Config poll: fetching configs from {len(devices)} devices")
        sem = asyncio.Semaphore(5)

        async def fetch_config(ip, username, password, model, role, generation, credential_ip):
            async with sem:
                await self._fetch_and_store_config(
                    ip, username, password, model, generation, credential_ip,
                )

        await asyncio.gather(
            *[fetch_config(*device) for device in devices],
            return_exceptions=True,
        )

        self._record_last_config_poll()
        logger.info("Config poll completed")

        if self.broadcast_func:
            await self.broadcast_func({"type": "config_poll_complete"})

    async def poll_configs_for_ips(self, ips: list[str]):
        """Fetch configs for specific device IPs (e.g., after a config push)."""
        sem = asyncio.Semaphore(5)

        async def fetch_one(ip):
            generation = self._client_credentials_generation.get(ip, 0)
            cpe_generation = self._cpe_credentials_generation
            async with sem:
                # Find device credentials
                device = db.get_access_point(ip)
                if device:
                    await self._fetch_and_store_config(
                        ip, device["username"], device["password"], device.get("model"),
                        generation, ip,
                    )
                    return
                device = db.get_switch(ip)
                if device:
                    await self._fetch_and_store_config(
                        ip, device["username"], device["password"], device.get("model"),
                        generation, ip,
                    )
                    return
                cpe = db.get_cpe_by_ip(ip)
                if cpe:
                    ap = db.get_access_point(cpe["ap_ip"])
                    if ap:
                        await self._fetch_and_store_config(
                            ip, ap["username"], ap["password"], cpe.get("model"),
                            cpe_generation, None,
                        )

        await asyncio.gather(*[fetch_one(ip) for ip in ips], return_exceptions=True)

        if self.broadcast_func:
            await self.broadcast_func({"type": "config_poll_complete"})

    async def _fetch_and_store_config(self, ip: str, username: str, password: str,
                                      model: str = None, credential_generation: int = None,
                                      credential_ip=_CREDENTIAL_IP_UNSET):
        """Fetch config from a device and store if changed."""
        if credential_generation is None:
            credential_generation = self._client_credentials_generation.get(ip, 0)
        if credential_ip is _CREDENTIAL_IP_UNSET:
            credential_ip = ip
        lock = self._cpe_request_locks.setdefault(ip, asyncio.Lock())
        async with lock:
            if not self._credentials_current(credential_generation, credential_ip):
                return
            await self._fetch_and_store_config_unlocked(
                ip, username, password, model, credential_generation, credential_ip,
            )

    async def _fetch_and_store_config_unlocked(self, ip: str, username: str, password: str,
                                               model: str = None, credential_generation: int = None,
                                               credential_ip=_CREDENTIAL_IP_UNSET):
        """Fetch config while holding the per-CPE request lock."""
        try:
            if credential_generation is None:
                credential_generation = self._client_credentials_generation.get(ip, 0)
            if credential_ip is _CREDENTIAL_IP_UNSET:
                credential_ip = ip
            if not self._credentials_current(credential_generation, credential_ip):
                return
            # Reuse cached client if available, otherwise create new
            client = self._get_cached_client(ip)
            if not client:
                client = get_driver("tachyon")(ip, username, password, timeout=15)
                login_result = await client.connect()
                if not self._credentials_current(credential_generation, credential_ip):
                    return
                if login_result is not True:
                    logger.debug(f"Config poll: login failed for {ip}: {login_result}")
                    err = login_result if isinstance(login_result, str) else "login failed"
                    db.update_device_config_poll_status(ip, "auth", err)
                    await self._check_config_backup_alert(ip)
                    return

            if not self._credentials_current(credential_generation, credential_ip):
                return
            config, poll_status, poll_error = await client.fetch_config()
            if not self._credentials_current(credential_generation, credential_ip):
                return
            # 401/403 mid-session means our cached cookie expired (or perms
            # changed) — that's an auth problem, not a generic HTTP one.
            if poll_status == "http_status" and poll_error and (
                "401" in poll_error or "403" in poll_error
            ):
                poll_status = "auth"
            if config is None:
                db.update_device_config_poll_status(
                    ip, poll_status if poll_status != "ok" else "unknown", poll_error
                )
                await self._check_config_backup_alert(ip)
                logger.debug(f"Config poll: failed to get config from {ip}: {poll_status} {poll_error}")
                return
            db.update_device_config_poll_status(ip, "ok", None)
            await self._check_config_backup_alert(ip)

            # Use compact separators to match _compute_config_hash in app.py
            device = db.get_device(ip) or {}
            config = _scrub_config_secrets(config, device.get("vendor", "tachyon"))
            config_json = json.dumps(config, sort_keys=True, separators=(",", ":"))
            config_hash = hashlib.sha256(config_json.encode()).hexdigest()

            existing_hash = db.get_latest_config_hash(ip)
            if existing_hash == config_hash:
                logger.debug(f"Config poll: {ip} config unchanged")
                return

            # Determine hardware_id via vendor driver if available
            try:
                driver_cls = get_driver("tachyon")
                driver_inst = object.__new__(driver_cls)
                hardware_id = driver_inst.get_hardware_id((model or "").lower())
            except Exception:
                hardware_id = TachyonClient.MODEL_HARDWARE_IDS.get(
                    (model or "").lower(), "tn-110-prs"
                )

            # Look up MAC for per-unit identity (used for auto-rebind on IP change).
            # Falls through to None when the device's MAC hasn't been discovered yet,
            # which simply disables rebind for this snapshot — no false matches.
            mac = None
            try:
                dev_row = db.get_access_point(ip) or db.get_switch(ip)
                if dev_row and dev_row.get("mac"):
                    mac = dev_row["mac"]
                else:
                    cpe_row = db.get_cpe_by_ip(ip)
                    if cpe_row and cpe_row.get("mac"):
                        mac = cpe_row["mac"]
            except Exception:
                mac = None

            # Auto-rebind: if a different IP has live snapshots with this MAC
            # and is no longer a managed device, the device most likely changed IP
            # (DHCP renumber, replacement). Re-link the history to this IP. MAC is
            # a per-unit identifier so a single match is a strong identity signal.
            # Only rebind on the first poll for this IP — ambiguous cases stay
            # in the recycle bin for manual resolution.
            if existing_hash is None and mac:
                orphans = db.find_orphan_snapshots_by_mac(mac, ip)
                if len(orphans) == 1:
                    old_ip = orphans[0]
                    moved = db.rebind_snapshots(old_ip, ip, mac)
                    if moved > 0:
                        # Concurrent polls on the same orphan can race; only the
                        # first UPDATE moves rows. Skip broadcast/refresh on a
                        # zero-row move to avoid misleading "rebound 0" toasts.
                        logger.info(
                            f"Config poll: rebound {moved} snapshot(s) from {old_ip} → {ip} "
                            f"(mac={mac})"
                        )
                        if self.broadcast_func:
                            await self.broadcast_func({
                                "type": "config_history_rebound",
                                "old_ip": old_ip,
                                "new_ip": ip,
                                "mac": mac,
                                "snapshots_moved": moved,
                            })
                            if not self._credentials_current(credential_generation, credential_ip):
                                return
                        # Refresh existing_hash since rebind brought history under this IP.
                        existing_hash = db.get_latest_config_hash(ip)
                        if existing_hash == config_hash:
                            logger.debug(f"Config poll: {ip} matches rebound history, skipping save")
                            return
                elif len(orphans) > 1:
                    logger.warning(
                        f"Config poll: ambiguous MAC rebind for {ip} "
                        f"(mac={mac}) — {len(orphans)} candidate IPs: {orphans}. "
                        f"Skipping rebind; manual reconciliation needed."
                    )

            if not self._credentials_current(credential_generation, credential_ip):
                return
            db.save_device_config(ip, config_json, config_hash, model, hardware_id, mac)
            logger.info(f"Config poll: saved new config for {ip} (hash: {config_hash[:12]})")

        except Exception as e:
            # Capture the failure on the device row so the operator sees *why*
            # polling stopped, instead of an indefinite gap masquerading as
            # "config unchanged". connect() exceptions (timeout, ECONNREFUSED,
            # SSL errors, etc.) bubble here without ever reaching the
            # in-loop status writes — which is exactly the case we'd
            # otherwise lose visibility on.
            logger.warning(f"Config poll: error fetching config from {ip}: {e}")
            if not self._credentials_current(credential_generation, credential_ip):
                return
            try:
                db.update_device_config_poll_status(ip, "unknown", str(e)[:200])
                await self._check_config_backup_alert(ip)
            except Exception:
                pass

    # ------------------------------------------------------------------
    # Config auto-enforce
    # ------------------------------------------------------------------

    async def _auto_enforce_compliance(self):
        """Detect non-compliant devices and push corrections in phases."""
        if not config_write_guard.automatic_config_writes_allowed():
            return
        if self._enforce_running:
            logger.debug("Config enforce: already running, skipping")
            return

        self._enforce_running = True
        try:
            await self._run_enforce_phases()
        except Exception as e:
            logger.error(f"Config enforce error: {e}")
        finally:
            self._enforce_running = False

    async def _run_enforce_phases(self):
        """Core enforce loop: find non-compliant devices, push in phases."""
        if not config_write_guard.automatic_config_writes_allowed():
            return
        # Skip if an immediate (non-rollout) /api/config-push is in flight —
        # cached compliance reads would race against the operator's push and
        # the next enforce pass would clobber what the operator just changed.
        from . import app as _app  # lazy import to avoid module-load cycle
        active_pushes = _app.has_active_config_push()
        if active_pushes:
            logger.info(
                f"Config enforce: skipping — {active_pushes} manual push(es) in flight"
            )
            if self.broadcast_func:
                await self.broadcast_func({
                    "type": "config_enforce_status",
                    "status": "skipped",
                    "message": f"Manual config push in progress ({active_pushes} job(s))",
                })
            return

        # Get effective templates per device (global + site overrides resolved)
        effective = db.get_all_effective_templates()
        if not effective:
            return

        # Find non-compliant devices
        non_compliant = []  # [(ip, device_type, templates)]
        for ip, templates in effective.items():
            if not templates:
                continue
            radius_templates = [t for t in templates if t.get("category") == "radius"]
            for template in radius_templates:
                logger.warning(
                    "Config enforce: skipped radius template '%s' for %s",
                    template.get("name"), ip,
                )
            templates = [t for t in templates if t.get("category") != "radius"]
            if not templates:
                continue
            config_row = db.get_latest_device_config(ip)
            if not config_row:
                continue  # No config snapshot yet — skip
            try:
                config_data = json.loads(config_row["config_json"])
            except (json.JSONDecodeError, TypeError):
                continue
            # Determine device type
            ap = db.get_access_point(ip)
            device_type = "ap" if ap else "switch"
            # Filter templates by device_types (custom category may target specific types)
            applicable, _excluded = filter_templates_by_device_type(templates, device_type)
            if not applicable:
                continue
            if not check_config_compliance(config_data, applicable):
                non_compliant.append((ip, device_type, applicable))

        if not non_compliant:
            logger.info("Config enforce: all devices compliant")
            if self.broadcast_func:
                await self.broadcast_func({
                    "type": "config_enforce_status",
                    "status": "idle",
                    "message": "All devices compliant",
                })
            return

        logger.info(f"Config enforce: {len(non_compliant)} non-compliant device(s)")

        try:
            cooldown_minutes = int(db.get_setting("config_enforce_cooldown_minutes", "10"))
        except (TypeError, ValueError):
            cooldown_minutes = 10

        try:
            canary_retry_count = int(db.get_setting("config_enforce_canary_retry_count", "1"))
        except (TypeError, ValueError):
            canary_retry_count = 1
        canary_retry_count = max(0, min(canary_retry_count, 3))

        try:
            rollback_threshold_pct = int(db.get_setting("config_enforce_auto_rollback_threshold_pct", "0"))
        except (TypeError, ValueError):
            rollback_threshold_pct = 0
        rollback_threshold_pct = max(0, min(rollback_threshold_pct, 100))

        # Track per-IP pre-enforce snapshot IDs (used by auto-rollback) and
        # which devices were pushed in the most recently completed phase.
        pre_snapshots: dict[str, int] = {}
        last_phase: Optional[str] = None
        last_phase_ips: list[str] = []
        templates_by_ip: dict[str, list[dict]] = {ip: t for ip, _, t in non_compliant}
        device_type_by_ip: dict[str, str] = {ip: dt for ip, dt, _ in non_compliant}

        remaining = list(non_compliant)
        for phase in PHASE_ORDER:
            if not remaining:
                break

            if not config_write_guard.automatic_config_writes_allowed():
                return

            # Check if auto-enforce was toggled off
            if db.get_setting("config_auto_enforce", "false") != "true":
                logger.info("Config enforce: disabled mid-run, stopping")
                if self.broadcast_func:
                    await self.broadcast_func({
                        "type": "config_enforce_status",
                        "status": "stopped",
                        "message": "Auto-enforce disabled",
                    })
                return

            # Select batch for this phase (use remaining count for correct percentages)
            batch_size = self._phase_batch_size(phase, len(remaining))
            batch = remaining[:batch_size]

            logger.info(f"Config enforce phase {phase}: {len(batch)} device(s)")
            if self.broadcast_func:
                await self.broadcast_func({
                    "type": "config_enforce_status",
                    "status": "running",
                    "phase": phase,
                    "total": len(non_compliant),
                    "batch_size": len(batch),
                    "completed": len(non_compliant) - len(remaining),
                })

            # Push to batch concurrently
            sem = asyncio.Semaphore(5)
            results = await asyncio.gather(
                *[self._enforce_device(ip, dtype, templates, phase, sem)
                  for ip, dtype, templates in batch],
                return_exceptions=True,
            )

            # Decode results and, in canary phase only, retry transient failures
            # once (up to canary_retry_count) before logging a permanent failure.
            # Retrying in later phases would only delay the daily cycle without
            # adding safety — canary is the gate; later phases run on devices
            # that already passed it.
            batch_successes = 0
            batch_failures = 0
            for i, result in enumerate(results):
                ip, dtype, templates = batch[i]
                template_ids = [t["id"] for t in templates]

                if isinstance(result, BaseException):
                    # Unexpected raise (e.g., cancellation) — treat as policy.
                    failure_class = "policy"
                    error_msg = str(result)
                    snapshot_id = None
                    retries_used = 0
                elif isinstance(result, tuple) and result[0]:
                    batch_successes += 1
                    if len(result) >= 4 and result[3] is not None:
                        pre_snapshots[ip] = result[3]
                    continue
                elif isinstance(result, tuple):
                    failure_class = result[1]
                    error_msg = result[2]
                    snapshot_id = result[3] if len(result) >= 4 else None
                    retries_used = 0
                else:
                    failure_class = "policy"
                    error_msg = "Unknown enforce result"
                    snapshot_id = None
                    retries_used = 0

                if snapshot_id is not None:
                    pre_snapshots[ip] = snapshot_id

                # Canary retry loop for transient failures
                while (phase == "canary"
                       and failure_class == "transient"
                       and retries_used < canary_retry_count):
                    retries_used += 1
                    logger.info(
                        f"Config enforce: retrying transient canary failure for "
                        f"{ip} ({retries_used}/{canary_retry_count})"
                    )
                    await asyncio.sleep(3.0)
                    retry_result = await self._enforce_device(ip, dtype, templates, phase, sem)
                    if isinstance(retry_result, tuple):
                        retry_snapshot = retry_result[3] if len(retry_result) >= 4 else None
                        if retry_snapshot is not None:
                            pre_snapshots[ip] = retry_snapshot
                        if retry_result[0]:
                            batch_successes += 1
                            failure_class = None
                            error_msg = None
                            break
                        failure_class = retry_result[1]
                        error_msg = retry_result[2]

                if failure_class is None:
                    continue

                batch_failures += 1
                retry_suffix = ""
                if retries_used > 0:
                    retry_suffix = f" ({retries_used}/{canary_retry_count} retries)"
                db.save_config_enforce_log(
                    ip, dtype, phase, "failed",
                    error=f"{failure_class}: {error_msg}{retry_suffix}",
                    template_ids=template_ids,
                )

            # Remove all batch devices from remaining (don't retry failures)
            batch_ips = {b[0] for b in batch}
            remaining = [(ip, dt, t) for ip, dt, t in remaining
                         if ip not in batch_ips]

            # Remember which phase actually pushed devices, for the
            # post-enforce rollback decision below.
            last_phase = phase
            last_phase_ips = list(batch_ips)

            # If canary phase failed, stop the enforce run to protect the fleet
            if phase == "canary" and batch_failures > 0 and batch_successes == 0:
                logger.warning(
                    "Config enforce: canary device failed — stopping enforce run"
                )
                if self.broadcast_func:
                    await self.broadcast_func({
                        "type": "config_enforce_status",
                        "status": "idle",
                        "phase": phase,
                        "total": len(non_compliant),
                        "completed": len(non_compliant) - len(remaining),
                        "message": "Canary failed — enforce stopped. Investigate before next cycle.",
                        "canary_failed": True,
                    })
                return

            # Cooldown between phases (skip after last phase)
            if remaining and phase != PHASE_ORDER[-1]:
                logger.info(f"Config enforce: cooldown {cooldown_minutes}m before next phase")
                await asyncio.sleep(cooldown_minutes * 60)

        logger.info("Config enforce: completed all phases")

        # Re-poll configs for enforced devices to verify changes
        enforced_ips = [ip for ip, _, _ in non_compliant]
        if enforced_ips:
            await self.poll_configs_for_ips(enforced_ips)

        # Optional auto-rollback: if the last completed phase shows a mass
        # post-poll failure rate, push each affected device's pre-enforce
        # snapshot back. Default threshold is 0 → feature off.
        if rollback_threshold_pct > 0 and last_phase_ips:
            failures = []
            for ip in last_phase_ips:
                applicable = templates_by_ip.get(ip)
                if not applicable:
                    continue
                latest = db.get_latest_device_config(ip)
                if not latest:
                    failures.append(ip)
                    continue
                try:
                    cfg = json.loads(latest["config_json"])
                except (json.JSONDecodeError, TypeError):
                    failures.append(ip)
                    continue
                if not check_config_compliance(cfg, applicable):
                    failures.append(ip)

            if last_phase_ips:
                failure_pct = (len(failures) / len(last_phase_ips)) * 100
            else:
                failure_pct = 0

            if failure_pct > rollback_threshold_pct:
                logger.warning(
                    f"Config enforce: post-poll failure rate "
                    f"{failure_pct:.0f}% on phase {last_phase} exceeds "
                    f"threshold {rollback_threshold_pct}% — auto-rolling back "
                    f"{len(failures)} device(s)"
                )
                rolled = 0
                for ip in failures:
                    snapshot_id = pre_snapshots.get(ip)
                    if snapshot_id is None:
                        continue
                    if await self._auto_rollback_device(
                        ip, device_type_by_ip.get(ip, "ap"), snapshot_id
                    ):
                        rolled += 1
                if self.broadcast_func:
                    await self.broadcast_func({
                        "type": "config_enforce_status",
                        "status": "rolled_back",
                        "phase": last_phase,
                        "message": (
                            f"Auto-rollback triggered: {rolled} device(s) reverted "
                            f"(threshold={rollback_threshold_pct}%)"
                        ),
                    })
                return

        if self.broadcast_func:
            await self.broadcast_func({
                "type": "config_enforce_status",
                "status": "idle",
                "message": "Enforce completed",
            })

    async def _auto_rollback_device(self, ip: str, device_type: str,
                                    snapshot_id: int) -> bool:
        """Revert a device to a pre-enforce snapshot.

        Used by the post-enforce mass-failure path. Note: this does not take
        the per-IP `_config_push_lock` from app.py — a manual push that starts
        mid-rollback would race, but the #48 guard already prevents enforce
        *entry* while a push is in flight, and a rollback that finishes what
        enforce started is the safer of the two paths to finish first.
        """
        if not config_write_guard.automatic_config_writes_allowed():
            return False
        try:
            snapshot = db.get_device_config_by_id(snapshot_id)
            if not snapshot or not snapshot.get("config_json"):
                raise RuntimeError("Pre-enforce snapshot missing")
            rollback_cfg = json.loads(snapshot["config_json"])

            generation = self._client_credentials_generation.get(ip, 0)
            device = db.get_access_point(ip) or db.get_switch(ip)
            if not device:
                raise RuntimeError("Device not found")

            vendor = device.get("vendor", "tachyon")
            driver_cls = get_driver(vendor)
            client = driver_cls(ip, device["username"], device["password"], timeout=15)
            login_result = await client.connect()
            if not self._credentials_current(generation, ip):
                raise RuntimeError("Credentials changed during rollback")
            if login_result is not True:
                raise RuntimeError(f"Login failed: {login_result}")

            if not config_write_guard.automatic_config_writes_allowed():
                return False
            dry = await client.apply_config(rollback_cfg, dry_run=True)
            if not self._credentials_current(generation, ip):
                raise RuntimeError("Credentials changed during rollback")
            if not dry.get("success"):
                raise RuntimeError(
                    f"Dry run rejected: {dry.get('error') or dry.get('raw_response')}"
                )

            if not config_write_guard.automatic_config_writes_allowed():
                return False
            result = await client.apply_config(rollback_cfg)
            if not self._credentials_current(generation, ip):
                raise RuntimeError("Credentials changed during rollback")
            if not result.get("success"):
                raise RuntimeError(
                    f"Apply failed: {result.get('error') or result.get('raw_response')}"
                )

            db.save_config_enforce_log(ip, device_type, "rollback", "success")
            logger.info(f"Auto-rollback: {ip} reverted to pre-enforce snapshot")
            return True
        except Exception as e:
            db.save_config_enforce_log(ip, device_type, "rollback", "failed",
                                       error=str(e))
            logger.warning(f"Auto-rollback failed for {ip}: {e}")
            return False

    def _phase_batch_size(self, phase: str, total: int) -> int:
        """Return batch size for a phase."""
        if phase == "canary":
            return 1
        elif phase == "pct10":
            return max(1, math.ceil(total * 0.1))
        elif phase == "pct50":
            return max(1, math.ceil(total * 0.5))
        else:
            return total

    async def _enforce_device(self, ip: str, device_type: str,
                              templates: list[dict], phase: str,
                              sem: asyncio.Semaphore) -> tuple[bool, Optional[str], Optional[str], Optional[int]]:
        """Push templates to a single device.

        Returns (success, failure_class, error_msg, pre_snapshot_id):
          - success=True on apply success; the success log row is written here.
          - success=False with failure_class in {"transient", "policy"} on failure.
            The caller is responsible for writing the failure log row, because
            the caller knows whether the device will be retried in canary and
            needs that context in the audit trail.
          - pre_snapshot_id is the device_configs row id of the snapshot taken
            *before* this device's config was modified (or None if we never
            got that far — login/fetch-config failures, or device-not-found).
            Used by the auto-rollback path to find the snapshot to revert to.
        """
        pre_snapshot_id: Optional[int] = None
        radius_templates = [t for t in templates if t.get("category") == "radius"]
        for template in radius_templates:
            logger.warning(
                "Config enforce: skipped radius template '%s' for %s",
                template.get("name"), ip,
            )
        templates = [t for t in templates if t.get("category") != "radius"]
        if radius_templates and not templates:
            return (True, None, None, None)
        async with sem:
            if not config_write_guard.automatic_config_writes_allowed():
                return (False, "policy", config_write_guard.CONFIG_WRITES_PAUSED_REASON, None)
            try:
                # Get device credentials
                generation = self._client_credentials_generation.get(ip, 0)
                device = db.get_access_point(ip)
                if not device:
                    device = db.get_switch(ip)
                if not device:
                    # Permanent state — retrying won't conjure the device.
                    raise PolicyEnforceError("Device not found in database")

                vendor = device.get("vendor", "tachyon")
                driver_cls = get_driver(vendor)
                client = driver_cls(ip, device["username"], device["password"], timeout=15)
                login_result = await client.connect()
                if not self._credentials_current(generation, ip):
                    raise PolicyEnforceError("Credentials changed during enforce")
                if login_result is not True:
                    raise TransientEnforceError(f"Login failed: {login_result}")

                current_config = await client.get_config()
                if not self._credentials_current(generation, ip):
                    raise PolicyEnforceError("Credentials changed during enforce")
                if current_config is None:
                    raise TransientEnforceError("Failed to fetch current config")

                # Save pre-enforce config snapshot (backup) and remember its id
                # so the auto-rollback path can find it without a re-query.
                import hashlib
                pre_json = json.dumps(current_config, sort_keys=True, separators=(",", ":"))
                pre_hash = hashlib.sha256(pre_json.encode()).hexdigest()
                model = device.get("model")
                hardware_id = client.get_hardware_id((model or "").lower())
                pre_snapshot_id = db.save_device_config(ip, pre_json, pre_hash, model, hardware_id)

                # Merge all template fragments into current config
                merged = current_config
                for t in templates:
                    frag = json.loads(t["config_fragment"]) if isinstance(t["config_fragment"], str) else t["config_fragment"]
                    validate_fragment_safety(frag)
                    merged = merge_template_config(merged, frag, device["username"])

                # Dry-run validation
                if not config_write_guard.automatic_config_writes_allowed():
                    return (False, "policy", config_write_guard.CONFIG_WRITES_PAUSED_REASON, pre_snapshot_id)
                dry_result = await client.apply_config(merged, dry_run=True, preserve_user_passwords=True)
                if not self._credentials_current(generation, ip):
                    raise PolicyEnforceError("Credentials changed during enforce")
                if not dry_result.get("success"):
                    error_msg = dry_result.get("error", dry_result.get("raw_response", "Dry run failed"))
                    raise PolicyEnforceError(f"Dry run rejected: {error_msg}")

                # Apply
                if not config_write_guard.automatic_config_writes_allowed():
                    return (False, "policy", config_write_guard.CONFIG_WRITES_PAUSED_REASON, pre_snapshot_id)
                result = await client.apply_config(merged, preserve_user_passwords=True)
                if not self._credentials_current(generation, ip):
                    raise PolicyEnforceError("Credentials changed during enforce")
                if not result.get("success"):
                    error_msg = result.get("error", result.get("raw_response", "Apply failed"))
                    raise PolicyEnforceError(f"Apply failed: {error_msg}")

                template_ids = [t["id"] for t in templates]
                db.save_config_enforce_log(ip, device_type, phase, "success",
                                           template_ids=template_ids)
                logger.info(f"Config enforce: {ip} corrected successfully ({phase})")
                return (True, None, None, pre_snapshot_id)

            except TransientEnforceError as e:
                logger.warning(f"Config enforce: {ip} failed ({phase}, transient): {e}")
                return (False, "transient", str(e), pre_snapshot_id)
            except PolicyEnforceError as e:
                logger.warning(f"Config enforce: {ip} failed ({phase}, policy): {e}")
                return (False, "policy", str(e), pre_snapshot_id)
            except Exception as e:
                # Unknown failure — treat as policy so we don't burn retry
                # budget on something we can't explain.
                logger.warning(f"Config enforce: {ip} failed ({phase}, unknown): {e}")
                return (False, "policy", str(e), pre_snapshot_id)

    def get_topology(self) -> dict:
        """Build topology dict from database."""
        sites = db.get_tower_sites()
        aps = db.get_access_points(enabled_only=False)
        health = db.get_health_summary()

        # Batch-load all CPEs in one query, grouped by AP IP
        all_cpes = db.get_all_cpes()
        cpes_by_ap = {}
        for cpe in all_cpes:
            cpes_by_ap.setdefault(cpe["ap_ip"], []).append(cpe)

        # Build site lookup
        site_lookup = {s["id"]: s for s in sites}

        # Build MAC -> (switch_ip, port) map from bridge entries of known switches
        switches = db.get_switches(enabled_only=False)
        known_switch_ips = {sw["ip"] for sw in switches}
        mac_to_switch_port = {}
        for sw in switches:
            for entry in db.get_switch_downstream_aps(sw["ip"]):
                mac = (entry.get("mac") or "").upper()
                if not mac:
                    continue
                mac_to_switch_port.setdefault(mac, {
                    "switch_ip": sw["ip"],
                    "port": entry.get("port"),
                })

        # Group APs by site
        site_aps = {}
        unassigned_aps = []
        aps_by_switch = {}

        for ap in aps:
            ap_data = {
                "ip": ap["ip"],
                "system_name": ap["system_name"],
                "model": ap["model"],
                "mac": ap["mac"],
                "firmware_version": ap["firmware_version"],
                "bank1_version": ap.get("bank1_version"),
                "bank2_version": ap.get("bank2_version"),
                "active_bank": ap.get("active_bank"),
                "location": ap["location"],
                "last_seen": ap["last_seen"],
                "last_error": ap["last_error"],
                "enabled": bool(ap["enabled"]),
                "last_firmware_update": ap.get("last_firmware_update"),
                "notes": ap.get("notes"),
                # Radio params (link-budget UI)
                "channel": ap.get("channel"),
                "bandwidth_mhz": ap.get("bandwidth_mhz"),
                "frequency_mhz": ap.get("frequency_mhz"),
                "antenna_kit": ap.get("antenna_kit"),
                "cpes": [],
                "cpe_count": 0,
                "health_summary": {"green": 0, "yellow": 0, "red": 0},
                "switch_ip": None,
                "switch_port": None,
            }

            # Get CPEs for this AP from pre-loaded data
            for cpe in cpes_by_ap.get(ap["ip"], []):
                cpe_data = {
                    "ip": cpe["ip"],
                    "mac": cpe["mac"],
                    "system_name": cpe["system_name"],
                    "model": cpe["model"],
                    "firmware_version": cpe["firmware_version"],
                    "bank1_version": cpe.get("bank1_version"),
                    "bank2_version": cpe.get("bank2_version"),
                    "active_bank": cpe.get("active_bank"),
                    "link_distance": cpe["link_distance"],
                    "rx_power": cpe["rx_power"],
                    "combined_signal": cpe["combined_signal"],
                    "last_local_rssi": cpe["last_local_rssi"],
                    "tx_rate": cpe["tx_rate"],
                    "rx_rate": cpe["rx_rate"],
                    "mcs": cpe["mcs"],
                    "link_uptime": cpe["link_uptime"],
                    "signal_health": cpe["signal_health"],
                    "auth_status": cpe["auth_status"],
                    # rx_power first — matches the value the Tachyon device's own
                    # Alignment/Reporting pages show (combinedSignal reads low on
                    # some links). Mirrors CPEInfo.primary_signal.
                    "primary_signal": cpe["rx_power"] or cpe["combined_signal"] or cpe["last_local_rssi"],
                    # Link-budget telemetry (UI tooltip / rain-fade chart)
                    "target_rssi_dbm": cpe.get("target_rssi_dbm"),
                    "snr_db": cpe.get("snr_db"),
                    "sector_tx": cpe.get("sector_tx"),
                    "sector_rx": cpe.get("sector_rx"),
                    "antenna_kit": cpe.get("antenna_kit"),
                    "max_rain_mm_hr": cpe.get("max_rain_mm_hr"),
                }
                ap_data["cpes"].append(cpe_data)

                # Update health summary
                sh = cpe["signal_health"] or "red"
                ap_data["health_summary"][sh] = ap_data["health_summary"].get(sh, 0) + 1

            ap_data["cpe_count"] = len(ap_data["cpes"])

            # Check if this AP is seen on a known switch's port
            ap_mac = (ap.get("mac") or "").upper()
            upstream = mac_to_switch_port.get(ap_mac) if ap_mac else None
            if upstream and upstream["switch_ip"] in known_switch_ips:
                ap_data["switch_ip"] = upstream["switch_ip"]
                ap_data["switch_port"] = upstream["port"]
                aps_by_switch.setdefault(upstream["switch_ip"], []).append(ap_data)
                continue

            if ap["tower_site_id"]:
                site_id = ap["tower_site_id"]
                if site_id not in site_aps:
                    site_aps[site_id] = []
                site_aps[site_id].append(ap_data)
            else:
                unassigned_aps.append(ap_data)

        # Group switches by site
        site_switches = {}
        unassigned_switches = []

        for sw in switches:
            nested = aps_by_switch.get(sw["ip"], [])
            nested.sort(key=_port_sort_key)
            sw_data = {
                "ip": sw["ip"],
                "system_name": sw.get("system_name"),
                "model": sw.get("model"),
                "mac": sw.get("mac"),
                "firmware_version": sw.get("firmware_version"),
                "bank1_version": sw.get("bank1_version"),
                "bank2_version": sw.get("bank2_version"),
                "active_bank": sw.get("active_bank"),
                "location": sw.get("location"),
                "last_seen": sw.get("last_seen"),
                "last_error": sw.get("last_error"),
                "enabled": bool(sw.get("enabled", 1)),
                "last_firmware_update": sw.get("last_firmware_update"),
                "notes": sw.get("notes"),
                "aps": nested,
            }

            if sw.get("tower_site_id"):
                site_id = sw["tower_site_id"]
                if site_id not in site_switches:
                    site_switches[site_id] = []
                site_switches[site_id].append(sw_data)
            else:
                unassigned_switches.append(sw_data)

        # Build sites list
        sites_data = []
        for site in sites:
            site_data = {
                "id": site["id"],
                "name": site["name"],
                "location": site["location"],
                "latitude": site["latitude"],
                "longitude": site["longitude"],
                "aps": site_aps.get(site["id"], []),
                "switches": site_switches.get(site["id"], []),
            }
            sites_data.append(site_data)

        # Add unassigned as a virtual site
        if unassigned_aps or unassigned_switches:
            sites_data.append({
                "id": None,
                "name": "Unassigned",
                "location": None,
                "aps": unassigned_aps,
                "switches": unassigned_switches,
            })

        total_aps = len(aps)
        total_cpes = 0
        for site in sites_data:
            for ap_entry in site.get("aps", []):
                total_cpes += len(ap_entry.get("cpes", []))
            for sw_entry in site.get("switches", []):
                for ap_entry in sw_entry.get("aps", []):
                    total_cpes += len(ap_entry.get("cpes", []))
        total_switches = len(switches)

        # Climate (rain zone) the frontend buckets per-CPE survivability
        # against. Sync read of the location cache — async warm-up runs in
        # the background, falls back to a moderate default when cold.
        from . import services
        try:
            climate = services.get_default_rain_climate_cached()
        except Exception:
            climate = None

        return {
            "sites": sites_data,
            "total_aps": total_aps,
            "total_cpes": total_cpes,
            "total_switches": total_switches,
            "overall_health": health,
            "climate": climate,
            "last_updated": datetime.now().isoformat(),
        }


def get_poller() -> Optional[NetworkPoller]:
    """Get the global poller instance."""
    return _poller


def init_poller(broadcast_func: Callable, poll_interval: int = 60) -> NetworkPoller:
    """Initialize the global poller instance."""
    global _poller
    _poller = NetworkPoller(broadcast_func, poll_interval)
    return _poller


def set_poller(poller_instance) -> None:
    """Set the global poller to a custom instance (used by dev mode)."""
    global _poller
    _poller = poller_instance
