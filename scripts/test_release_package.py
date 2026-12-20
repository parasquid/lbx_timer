import hashlib
from pathlib import Path
import platform
import shutil
import subprocess
import sys
import tarfile
import tempfile
import unittest


ROOT = Path(__file__).resolve().parent.parent
PACKAGER = ROOT / "scripts" / "package-release.sh"
EXPECTED_FILES = {"lbx-timer", "README.md", "LICENSE"}


def binary_description(binary):
    result = subprocess.run(
        ["file", "-b", str(binary)], text=True, capture_output=True, check=True
    )
    return result.stdout.strip()


def assert_binary_platform(binary, target):
    description = binary_description(binary)
    if target == "linux-x86_64":
        if "ELF" not in description or not any(
            arch in description for arch in ("x86-64", "x86_64")
        ):
            raise AssertionError(f"wrong Linux binary architecture: {description}")
    elif target == "macos-arm64":
        if "Mach-O" not in description or "arm64" not in description:
            raise AssertionError(f"wrong macOS arm64 binary architecture: {description}")
    elif target == "macos-x86_64":
        if "Mach-O" not in description or "x86_64" not in description:
            raise AssertionError(f"wrong macOS x86_64 binary architecture: {description}")
    else:
        raise AssertionError(f"unsupported release target: {target}")


def verify_archive(archive_path, target, tag):
    archive_path = Path(archive_path)
    version = tag.removeprefix("v")
    expected_name = f"lbx-timer-{tag}-{target}.tar.gz"
    if archive_path.name != expected_name:
        raise AssertionError(f"unexpected release archive name: {archive_path.name}")
    with tarfile.open(archive_path, "r:gz") as archive:
        names = set(archive.getnames())
        if names != EXPECTED_FILES:
            raise AssertionError(f"unexpected archive contents: {sorted(names)}")
        for member in archive.getmembers():
            if member.name.startswith("/") or ".." in Path(member.name).parts:
                raise AssertionError(f"unsafe archive member: {member.name}")
        with tempfile.TemporaryDirectory(prefix="lbx-release-verify-") as temp:
            member = archive.extractfile("lbx-timer")
            if member is None:
                raise AssertionError("release archive has no executable")
            binary = Path(temp) / "lbx-timer"
            binary.write_bytes(member.read())
            assert_binary_platform(binary, target)

    checksum_path = archive_path.parent / "SHA256SUMS"
    lines = checksum_path.read_text(encoding="utf-8").splitlines()
    if len(lines) != 1:
        raise AssertionError("per-platform SHA256SUMS must contain one archive")
    digest, filename = lines[0].split(maxsplit=1)
    if filename.lstrip("*") != archive_path.name:
        raise AssertionError("SHA256SUMS names a different archive")
    actual = hashlib.sha256(archive_path.read_bytes()).hexdigest()
    if digest != actual:
        raise AssertionError("release archive checksum does not match")


def native_target():
    machine = platform.machine().lower()
    if sys.platform == "linux" and machine in ("x86_64", "amd64"):
        return "linux-x86_64"
    if sys.platform == "darwin" and machine in ("arm64", "aarch64"):
        return "macos-arm64"
    if sys.platform == "darwin" and machine in ("x86_64", "amd64"):
        return "macos-x86_64"
    raise unittest.SkipTest(f"release packaging test does not cover {sys.platform}/{machine}")


class ReleasePackageTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory(prefix="lbx-release-package-")
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        (self.root / "scripts").mkdir()
        (self.root / "Cargo.toml").write_text(
            '[package]\nname = "lbx-timer"\nversion = "0.1.0"\nedition = "2021"\n',
            encoding="utf-8",
        )
        (self.root / "README.md").write_text("Release package test\n", encoding="utf-8")
        (self.root / "LICENSE").write_text("MIT test license\n", encoding="utf-8")
        binary_dir = self.root / "target" / "release"
        binary_dir.mkdir(parents=True)
        if shutil.which("cc") is None:
            self.skipTest("a C compiler is required to build a small native fixture")
        source = self.root / "fixture.c"
        source.write_text("int main(void) { return 0; }\n", encoding="utf-8")
        self.binary = binary_dir / "lbx-timer"
        subprocess.run(["cc", "-Os", "-o", str(self.binary), str(source)], check=True)

    def run_packager(self, *args):
        return subprocess.run(
            ["bash", str(PACKAGER), *args, str(self.root)],
            cwd=ROOT,
            text=True,
            capture_output=True,
            check=False,
        )

    def test_packager_checks_exact_cargo_tag(self):
        exact = subprocess.run(
            ["bash", str(PACKAGER), "--check-version", "v0.1.0", str(self.root)],
            cwd=ROOT,
            text=True,
            capture_output=True,
            check=False,
        )
        wrong = subprocess.run(
            ["bash", str(PACKAGER), "--check-version", "v0.1.1", str(self.root)],
            cwd=ROOT,
            text=True,
            capture_output=True,
            check=False,
        )
        self.assertEqual(exact.returncode, 0, exact.stderr)
        self.assertNotEqual(wrong.returncode, 0)

    def test_package_contains_binary_readme_license_and_checksum(self):
        target = native_target()
        output = self.root / "dist"
        result = self.run_packager("v0.1.0", target, str(output))
        self.assertEqual(result.returncode, 0, result.stderr)
        archive = output / f"lbx-timer-v0.1.0-{target}.tar.gz"
        self.assertTrue(archive.is_file())
        verify_archive(archive, target, "v0.1.0")

    def test_wrong_native_target_is_rejected_before_writing(self):
        target = native_target()
        wrong_target = "macos-arm64" if target != "macos-arm64" else "linux-x86_64"
        output = self.root / "wrong-target"
        result = self.run_packager("v0.1.0", wrong_target, str(output))
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("does not match this runner", result.stderr)
        self.assertFalse(output.exists())


def main():
    if len(sys.argv) == 5 and sys.argv[1] == "--verify-archive":
        verify_archive(sys.argv[2], sys.argv[3], sys.argv[4])
        print(f"verified {Path(sys.argv[2]).name}")
        return 0
    unittest.main(argv=[sys.argv[0]])
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
