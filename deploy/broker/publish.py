"""Unprivileged forced SSH command: upload, deploy, or archive cleanup only."""
import fcntl
import os
import re
import shutil
import sys
import tempfile
from pathlib import Path

ROOT = Path("/home/vozen/vozen-publish-incoming")
MAX_ARCHIVE = 2 * 1024**3
SPARE = 1024**3


class Refusal(RuntimeError):
    """A fixed, non-sensitive operator diagnostic."""


def parse(command):
    if command == "deploy":
        return "deploy", None
    match = re.fullmatch(r"(put|cleanup) ([0-9a-f]{40})", command)
    if not match:
        raise ValueError("unrecognized publish command")
    return match.groups()


def discard(directory, archive=True):
    """Remove one revision's partial uploads, and its archive unless it is being replaced."""
    for partial in directory.glob("upload-*"):
        partial.unlink(missing_ok=True)
    if archive:
        (directory / ("vozen-rust-" + directory.name + ".tar.gz")).unlink(missing_ok=True)
    try:
        directory.rmdir()
    except OSError:
        pass


def main():
    action, sha = parse(os.environ.get("SSH_ORIGINAL_COMMAND", ""))
    if os.geteuid() != 1001:
        raise ValueError("wrong publisher account")
    if action == "deploy":
        os.execve("/usr/bin/sudo", ["sudo", "-n", "/usr/local/sbin/vozen-deploy-broker"],
                  {"PATH": "/usr/bin:/bin", "HOME": "/home/vozen"})
    ROOT.mkdir(mode=0o700, exist_ok=True)
    if ROOT.resolve() != ROOT:
        raise ValueError("unexpected artifact directory")
    # The publisher cannot ask for arbitrary names, paths, commands or flags.
    with (ROOT / ".upload-lock").open("a") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        directory = ROOT / sha
        if action == "cleanup":
            if directory.resolve() != directory:
                raise ValueError("unexpected cleanup directory")
            discard(directory)
            return
        # The lock excludes other uploads, so whatever is here was left by an earlier attempt.
        for stale in list(ROOT.iterdir()):
            if re.fullmatch(r"[0-9a-f]{40}", stale.name) and stale.is_dir() and not stale.is_symlink():
                discard(stale, archive=stale.name != sha)
        if sum(path.stat().st_size for path in ROOT.glob("*/*.tar.gz") if not path.is_symlink()) > 4 * 1024**3:
            raise ValueError("incoming artifact capacity limit")
        if shutil.disk_usage(ROOT).free < MAX_ARCHIVE + SPARE:
            raise Refusal("less than 3 GiB free for the incoming archive")
        directory.mkdir(mode=0o700, exist_ok=True)
        if directory.resolve() != directory:
            raise ValueError("unexpected upload directory")
        descriptor, temporary = tempfile.mkstemp(prefix="upload-", dir=directory)
        try:
            total = 0
            with os.fdopen(descriptor, "wb") as stream:
                while chunk := sys.stdin.buffer.read(1024 * 1024):
                    total += len(chunk)
                    if total > MAX_ARCHIVE:
                        raise ValueError("artifact size limit")
                    stream.write(chunk)
            if total == 0:
                raise ValueError("empty artifact")
            os.replace(temporary, directory / ("vozen-rust-" + sha + ".tar.gz"))
        finally:
            Path(temporary).unlink(missing_ok=True)


if __name__ == "__main__":
    try:
        main()
    except Refusal as error:
        print("Restricted publisher refused: " + str(error), file=sys.stderr)
        raise SystemExit(1)
    except Exception:
        print("Restricted publisher refused or failed.", file=sys.stderr)
        raise SystemExit(1)
