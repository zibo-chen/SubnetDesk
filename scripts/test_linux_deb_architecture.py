import importlib.util
import os
from pathlib import Path
import tempfile
import unittest
from unittest import mock


SPEC = importlib.util.spec_from_file_location(
    "build", Path(__file__).resolve().parents[1] / "build.py"
)
build = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(build)


class DebianArchitectureTests(unittest.TestCase):
    def test_default_architecture_comes_from_dpkg(self):
        with mock.patch.dict(os.environ, clear=True), mock.patch.object(
            build.subprocess, "check_output", return_value=b"arm64\n"
        ) as dpkg:
            self.assertEqual(build.get_deb_arch(), "arm64")
        dpkg.assert_called_once_with(["dpkg", "--print-architecture"])

    def test_package_architecture_must_match_each_binary(self):
        with tempfile.TemporaryDirectory() as directory:
            stage = Path(directory)
            binaries = [
                stage / "usr/share/subnetdesk/subnetdesk",
                stage / "usr/share/subnetdesk/lib/librustdesk.so",
                stage / "usr/lib/subnetdesk/libdrmtap.so.0.5.4",
            ]
            elf64 = b"\x7fELF\x02\x01" + bytes(12)
            for binary in binaries:
                binary.parent.mkdir(parents=True, exist_ok=True)
                binary.write_bytes(elf64 + (62).to_bytes(2, "little"))
            build.assert_staged_deb_architecture(stage, "amd64")
            for binary in binaries:
                with self.subTest(binary=binary.name):
                    binary.write_bytes(elf64 + (183).to_bytes(2, "little"))
                    with self.assertRaisesRegex(ValueError, "Debian architecture amd64"):
                        build.assert_staged_deb_architecture(stage, "amd64")
                    binary.write_bytes(elf64 + (62).to_bytes(2, "little"))


if __name__ == "__main__":
    unittest.main()
