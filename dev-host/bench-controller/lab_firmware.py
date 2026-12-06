"""Exercise and restore approved lab firmware through the candidate API."""

import re
import time

from device_observer import ObservationError, firmware

ORDER = ("cpe", "ap")
STATE_KEY = "lab_firmware"
POLL_INTERVAL = 2
JOB_TIMEOUT = 600
OBSERVATION_TIMEOUT = 60


class LabFirmwareError(RuntimeError):
    pass


def approved_plan(plan, endpoints, staged, baselines):
    try:
        if set(plan) != set(ORDER):
            raise ValueError()
        approved = {}
        for role, (address, _) in zip(("ap", "cpe"), endpoints, strict=True):
            item = plan[role]
            if set(item) != {"target_file", "target_version", "baseline_file", "baseline_version"}:
                raise ValueError()
            baseline = baselines[role]
            if (firmware(item["baseline_version"]) != baseline["firmware"]
                    or firmware(item["target_version"]) == baseline["firmware"]
                    or item["target_file"] == item["baseline_file"]
                    or any(item[key] not in staged for key in ("target_file", "baseline_file"))):
                raise ValueError()
            approved[role] = {
                **item, "ip": address, "target_version": firmware(item["target_version"]),
                "target_digest": staged[item["target_file"]],
                "baseline_digest": staged[item["baseline_file"]],
            }
        if set(approved) != set(ORDER) or len({item["ip"] for item in approved.values()}) != 2:
            raise ValueError()
    except (KeyError, TypeError, ValueError):
        raise LabFirmwareError("invalid approved lab firmware plan") from None
    return approved


def matches(actual, expected):
    return all(actual[key] == expected[key] for key in ("model", "serial", "firmware", "active_bank"))


class LabFirmwareRunner:
    def __init__(self, api, observer, state, save, *, clock=time.monotonic, sleep=time.sleep):
        self.api = api
        self.observer = observer
        self.state = state
        self.save = save
        self.clock = clock
        self.sleep = sleep

    def record(self, **changes):
        evidence = {**self.state.get(STATE_KEY, {}), **changes}
        self.save({**self.state, STATE_KEY: evidence})
        self.state[STATE_KEY] = evidence

    def begin(self, role, plan, baseline, before, phase):
        artifact = "target" if phase == "update" else "baseline"
        image = plan[f"{artifact}_file"]
        self.record(active={
            "role": role, "ip": plan["ip"], "phase": phase, "image": image,
            "bank_mode": "one", "baseline": baseline, "before": before,
            "image_digest": plan[f"{artifact}_digest"],
            "baseline_file": plan["baseline_file"], "baseline_digest": plan["baseline_digest"],
            "target_version": plan["target_version"],
        })
        job = self.api.start(plan["ip"], image)
        if not isinstance(job, str) or not re.fullmatch(r"[0-9a-f]{8}", job):
            raise LabFirmwareError("lab firmware submission is unconfirmed")
        self.record(active={**self.state[STATE_KEY]["active"], "job": job})
        return job

    def settle(self, job, role, ip):
        deadline = self.clock() + JOB_TIMEOUT
        while self.clock() < deadline:
            result = self.api.status(job, role, ip)
            if self.clock() >= deadline:
                break
            if result in ("success", "failure"):
                return result == "success"
            if result != "running":
                raise LabFirmwareError("lab firmware job state is unconfirmed")
            self.sleep(min(POLL_INTERVAL, max(0, deadline - self.clock())))
        raise LabFirmwareError("lab firmware job timed out")

    def observe(self, role, after, expected=None):
        deadline = self.clock() + OBSERVATION_TIMEOUT
        while self.clock() < deadline:
            try:
                actual = self.observer.post_operation(role, after=after)
            except ObservationError:
                pass
            else:
                if self.clock() < deadline and (expected is None or matches(actual, expected)):
                    return actual
                after = actual["observed"]
            remaining = deadline - self.clock()
            if remaining > 0:
                self.sleep(min(POLL_INTERVAL, remaining))
        raise LabFirmwareError("independent lab firmware verification timed out")

    def exercise(self, role, plan, baseline):
        before = self.observe(role, self.clock(), baseline)
        job = self.begin(role, plan, baseline, before, "update")
        update_ok = self.settle(job, role, plan["ip"])
        boundary = self.clock()
        target = {**baseline, "firmware": plan["target_version"], "active_bank": 3 - baseline["active_bank"]}
        if update_ok:
            try:
                current = self.observe(role, boundary, target)
            except LabFirmwareError:
                update_ok = False
        if not update_ok:
            current = self.observe(role, self.clock())

        if matches(current, baseline):
            raise LabFirmwareError("lab firmware transition is unverified")
        job = self.begin(role, plan, baseline, current, "restore")
        if not self.settle(job, role, plan["ip"]):
            raise LabFirmwareError("lab firmware restore job failed")
        restored = self.observe(role, self.clock(), baseline)

        completed = self.state[STATE_KEY].get("completed", {})
        self.record(active=None, completed={**completed, role: {
            "target": current if update_ok else None, "restored": restored,
        }})
        if not update_ok:
            raise LabFirmwareError("lab firmware update failed")

    def run(self, plan, endpoints, staged, *, operator_approved_hardware=False):
        if operator_approved_hardware is not True:
            raise LabFirmwareError("operator approval is required for lab firmware writes")
        if STATE_KEY in self.state:
            raise LabFirmwareError("lab firmware run already started")
        baselines = self.state.get("device_observer", {}).get("baseline", {})
        approved = approved_plan(plan, endpoints, staged, baselines)
        for role in ORDER:
            self.exercise(role, approved[role], baselines[role])
