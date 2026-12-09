import os

import pytest

from .deadline import DeadlineExceeded
from .dev_bench import FIRMWARE_GAP, FirmwarePlanUnavailable, from_environment
from .stage import Refused, config_plan, firmware_plan, run


@pytest.fixture
def manager_dev_bench():
    try:
        return from_environment()
    except (KeyError, ValueError, TypeError, Refused):
        pytest.fail("Protected dev hardware inputs are unavailable", pytrace=False)


@pytest.mark.skipif(
    "CI" in os.environ or "GITHUB_ACTIONS" in os.environ
    or os.environ.get("ACCEPTANCE_DEV_HARDWARE") != "1",
    reason="Manager dev hardware requires a named bench run outside CI",
)
@pytest.mark.timeout(7200)
@pytest.mark.parametrize("plan", [
    pytest.param(config_plan, id="config"),
    pytest.param(firmware_plan, id="firmware", marks=pytest.mark.known_bug(
        reason=FIRMWARE_GAP,
        issue="https://github.com/sixtyops/manager/issues/1101",
        raises=FirmwarePlanUnavailable,
    )),
])
def test_manager_dev_hardware(manager_dev_bench, plan):
    try:
        run(manager_dev_bench, connection=manager_dev_bench.connect, plans=(plan,))
    except FirmwarePlanUnavailable:
        raise
    except DeadlineExceeded:
        pytest.fail("Dev hardware check exceeded its deadline. Check the recovery record.", pytrace=False)
    except Refused as error:
        pytest.fail(str(error), pytrace=False)
    except Exception:
        pytest.fail("Dev hardware stage failed. Check the private bench recovery record.", pytrace=False)
