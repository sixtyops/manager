import os

import pytest

from .deadline import DeadlineExceeded
from .stage import Refused, run


@pytest.mark.skipif(
    "CI" in os.environ or "GITHUB_ACTIONS" in os.environ
    or os.environ.get("ACCEPTANCE_DEV_HARDWARE") != "1",
    reason="Manager dev hardware requires a named bench run outside CI",
)
@pytest.mark.timeout(7200)
def test_manager_dev_hardware(request):
    try:
        run(request.getfixturevalue("manager_dev_bench"))
    except pytest.FixtureLookupError:
        pytest.fail("The trusted dev bench must supply the manager_dev_bench fixture", pytrace=False)
    except DeadlineExceeded:
        pytest.fail("Dev hardware check exceeded its deadline. Check the recovery record.", pytrace=False)
    except Refused as error:
        pytest.fail(str(error), pytrace=False)
    except Exception:
        pytest.fail("Dev hardware stage failed. Check the private bench recovery record.", pytrace=False)
