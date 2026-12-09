import pytest

from acceptance.auth import complete_setup, login

from .queue_claim import (
    ConfigQueueUnavailable, admit, assert_claim_count, assert_job_state, claim, create_site,
    saved_schedule, utc_ms,
)


@pytest.mark.known_bug(
    reason="Python has no public configuration queue for scheduled lease claims.",
    issue="https://github.com/sixtyops/manager/issues/1077",
    raises=ConfigQueueUnavailable,
)
def test_site_lease_honors_dst_and_cutoff(target, admin_password):
    with target.start() as manager, manager.client() as client:
        complete_setup(client, admin_password)
        login(client, "admin", admin_password)
        first_site = create_site(client, "Spring forward")
        cutoff_site = create_site(client, "Cutoff")
        first = admit(client, first_site, "dst-first")
        at_cutoff = admit(client, cutoff_site, "dst-cutoff")
        schedule = saved_schedule(client)

    window_start = "2027-03-14T08:00:00Z"
    cutoff = "2027-03-14T08:45:00Z"
    assert claim(target, schedule, first_site, first, "2027-03-14T07:59:59Z", cutoff) == {
        "state": "deferred", "next_start_utc_ms": utc_ms(window_start),
    }
    assert claim(target, schedule, first_site, first, window_start, cutoff) == {
        "state": "claimed", "job_id": first, "generation": 1,
        "cutoff_utc_ms": utc_ms(cutoff),
    }
    assert claim(target, schedule, cutoff_site, at_cutoff, cutoff, "2027-03-14T08:46:00Z") == {
        "state": "deferred", "next_start_utc_ms": utc_ms("2027-03-21T07:00:00Z"),
    }

    with target.start() as manager, manager.client() as client:
        login(client, "admin", admin_password)
        assert_job_state(client, first, "claimed")
        assert_job_state(client, at_cutoff, "queued")
        assert_claim_count(client, 1)
