"""Stage the optional Windows 10+ virtual display driver in Windows packages."""
import hashlib
from pathlib import Path
import shutil
from tempfile import TemporaryDirectory
import urllib.request
import zipfile

DRIVER = "usbmmidd_v2"
DRIVER_DLL = Path(DRIVER) / "x64/usbmmIdd.dll"
ARCHIVE_URL = "https://github.com/rustdesk-org/rdev/releases/download/usbmmidd_v2/usbmmidd_v2.zip"
ARCHIVE_SHA256 = "629b51e9944762bae73948171c65d09a79595cf4c771a82ebc003fbba5b24f51"
FILES = {
    "License.txt": "44c73fc4110979899dbb5054662de581f7d4350939f19bb2d50574f613314ba2",
    "idd_instructions.txt": "4928ad8aca39eec287d5ceaaf13f0e44a29f519821b495898692a62ece97c4c3",
    "usbmmIdd.inf": "a8750ca15a86742f3012886c9932bb974158cd2d9779cf891c730d976a47726a",
    "usbmmidd.cat": "470149c4cf9970ba59070aa7c9409c9f63a15727de99bab53e7e51f55310779f",
    "x64/usbmmIdd.dll": "dc135d675127113915a7e5aa9fe57c84edad6be41d0890b265ef124ab26ea9e3",
}


def verify(runtime):
    directory = runtime / DRIVER
    actual = {file.relative_to(directory).as_posix() for file in directory.rglob("*")
              if file.is_file() or file.is_symlink()}
    if directory.is_symlink() or actual != set(FILES):
        raise ValueError("Virtual display driver payload is incomplete or contains unexpected files")
    for name, expected in FILES.items():
        path = directory / name
        if path.is_symlink() or hashlib.sha256(path.read_bytes()).hexdigest() != expected:
            raise ValueError(f"Virtual display driver file checksum mismatch: {name}")


def stage(runtime, archive):
    directory = runtime / DRIVER
    if directory.exists() or directory.is_symlink():
        verify(runtime)
        return
    if not archive.exists():
        archive.parent.mkdir(parents=True, exist_ok=True)
        partial = archive.with_suffix(".download")
        with urllib.request.urlopen(ARCHIVE_URL, timeout=60) as response, partial.open("wb") as out:
            shutil.copyfileobj(response, out)
        if hashlib.sha256(partial.read_bytes()).hexdigest() != ARCHIVE_SHA256:
            raise ValueError("Virtual display driver archive checksum mismatch")
        partial.replace(archive)
    if hashlib.sha256(archive.read_bytes()).hexdigest() != ARCHIVE_SHA256:
        raise ValueError("Virtual display driver archive checksum mismatch")
    with TemporaryDirectory(dir=runtime) as temporary, zipfile.ZipFile(archive) as source:
        staging = Path(temporary)
        for name in FILES:
            path = staging / DRIVER / name
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_bytes(source.read(f"{DRIVER}/{name}"))
        verify(staging)
        (staging / DRIVER).rename(directory)
