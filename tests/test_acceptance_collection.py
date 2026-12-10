from acceptance.conftest import _is_rust_test_selected
from acceptance.rust_contracts import REQUIRED_TESTS


def test_rust_target_keeps_required_contracts_without_load_opt_in():
    assert _is_rust_test_selected(REQUIRED_TESTS[0], include_load=False)
    assert not _is_rust_test_selected("acceptance/load/test_load.py::test_load[gate-2000]", include_load=False)


def test_rust_load_opt_in_keeps_load_cases_without_changing_contracts():
    assert _is_rust_test_selected("acceptance/load/test_load.py::test_load[gate-2000]", include_load=True)
    assert _is_rust_test_selected("acceptance/load/test_stop.py::test_no_new_write_permits_after_stop[release]", include_load=True)
    assert not _is_rust_test_selected("acceptance/test_unlisted.py::test_other", include_load=True)
