"""Bound reads from the release evidence ZIP."""

import zipfile

import pytest

from scripts import verify_release_bench as verifier


class Entry:
    filename = "bench-acceptance.json"
    file_size = 12
    compress_size = 12
    external_attr = 0o100600 << 16

    def is_dir(self):
        return False


class Member:
    def __init__(self, data):
        self.data = data
        self.read_size = None

    def __enter__(self):
        return self

    def __exit__(self, *_args):
        return False

    def read(self, size):
        self.read_size = size
        return self.data[:size]


class Archive:
    entries = [Entry()]
    member = Member(b"record")
    opened = False

    def __init__(self, _stream):
        type(self).opened = False

    def __enter__(self):
        return self

    def __exit__(self, *_args):
        return False

    def infolist(self):
        return self.entries

    def open(self, _entry):
        type(self).opened = True
        return self.member


@pytest.mark.parametrize("entries", [[], [Entry(), Entry()]])
def test_zip_member_count_fails_before_open(monkeypatch, entries):
    monkeypatch.setattr(verifier.zipfile, "ZipFile", Archive)
    Archive.entries = entries
    with pytest.raises(ValueError, match="unsafe or substituted"):
        verifier.read_acceptance_zip(b"archive")
    assert not Archive.opened


@pytest.mark.parametrize("size_field", ["file_size", "compress_size"])
def test_zip_size_fails_before_open(monkeypatch, size_field):
    monkeypatch.setattr(verifier.zipfile, "ZipFile", Archive)
    entry = Entry()
    setattr(entry, size_field, verifier.LIMIT + 1)
    Archive.entries = [entry]
    with pytest.raises(ValueError, match="unsafe or substituted"):
        verifier.read_acceptance_zip(b"archive")
    assert not Archive.opened


def test_zip_member_is_read_at_most_limit_plus_one(monkeypatch):
    monkeypatch.setattr(verifier.zipfile, "ZipFile", Archive)
    Archive.entries = [Entry()]
    Archive.member = Member(b"x" * (verifier.LIMIT + 1))
    with pytest.raises(ValueError, match="exceeds size limit"):
        verifier.read_acceptance_zip(b"archive")
    assert Archive.member.read_size == verifier.LIMIT + 1


def test_zip_link_entry_fails_before_open(monkeypatch):
    monkeypatch.setattr(verifier.zipfile, "ZipFile", Archive)
    entry = Entry()
    entry.external_attr = 0o120777 << 16
    Archive.entries = [entry]
    with pytest.raises(ValueError, match="unsafe or substituted"):
        verifier.read_acceptance_zip(b"archive")
    assert not Archive.opened
