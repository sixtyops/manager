"""Small loopback vendor-device fakes for black-box acceptance tests."""

from .server import serve_fake_devices
from .tachyon import FakeTachyon

__all__ = ["FakeTachyon", "serve_fake_devices"]
