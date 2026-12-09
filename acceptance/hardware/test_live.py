import os

import pytest

from .deadline import DeadlineExceeded
from .dev_bench import from_environment
from .stage import Refused, run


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
def test_manager_dev_hardware(manager_dev_bench):
    try:
        run(manager_dev_bench, connection=manager_dev_bench.connect)
    except DeadlineExceeded:
        pytest.fail("Dev hardware check exceeded its deadline. Check the recovery record.", pytrace=False)
    except Refused as error:
        pytest.fail(str(error), pytrace=False)
    except Exception:
        pytest.fail("Dev hardware stage failed. Check the private bench recovery record.", pytrace=False)
