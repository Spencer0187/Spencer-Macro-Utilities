# Run as root through the command copied from SMU; no downloads are required.
from pathlib import Path
import os
import re
import shutil
import subprocess
import tempfile
import time

EXCLUSIONS = ("-534d:4301", "-534d:4302")


def updated_config(text):
    lines = text.splitlines(keepends=True)
    # Only touch a real [ids] section, not mappings or comments.
    headers = [i for i, line in enumerate(lines) if re.match(r"^\s*\[", line)]
    for start, end in zip(headers, headers[1:] + [len(lines)]):
        if lines[start].strip() != "[ids]":
            continue
        ids = [line.split("#", 1)[0].strip().lower() for line in lines[start + 1:end]]
        if not any(value == "*" or any(
            value and target[1:].startswith(value.removeprefix("k:").removeprefix("m:"))
            for target in EXCLUSIONS
        ) for value in ids):
            continue
        # Put exact exclusions first: keyd matches prefixes in entry order.
        kept = [line for line in lines[start + 1:end]
                if line.split("#", 1)[0].strip().lower() not in EXCLUSIONS]
        newline = "\r\n" if lines[start].endswith("\r\n") else "\n"
        lines[start + 1:end] = [value + newline for value in EXCLUSIONS] + kept
        return "".join(lines)
    return text


def atomic_copy(source, destination, data=None):
    fd, temporary = tempfile.mkstemp(prefix=".smu-keyd-", dir=destination.parent)
    os.close(fd)
    try:
        shutil.copy2(source, temporary)
        info = source.stat()
        os.chown(temporary, info.st_uid, info.st_gid)
        if data is not None:
            Path(temporary).write_bytes(data)
        os.replace(temporary, destination)
    finally:
        Path(temporary).unlink(missing_ok=True)


def setup(directory=Path("/etc/keyd"), run=subprocess.run):
    configs = sorted(directory.glob("*.conf"))
    if not configs:
        raise RuntimeError("No keyd configuration files found in /etc/keyd.")
    changes = []
    stamp = str(time.time_ns())
    for path in configs:
        original = path.read_bytes()
        updated = updated_config(original.decode("utf-8")).encode("utf-8")
        if updated != original:
            if path.is_symlink():
                raise RuntimeError(f"Managed/symlinked configuration: {path}; edit its source instead.")
            changes.append((path, updated, path.with_name(path.name + ".smu-" + stamp + ".bak")))
    # Validate existing configuration too; don't overwrite a broken setup.
    run(["keyd", "check", *map(str, configs)], check=True)
    backups = []
    try:
        for path, updated, backup in changes:
            atomic_copy(path, backup)
            backups.append((path, backup))
            atomic_copy(path, path, updated)
        run(["keyd", "check", *map(str, configs)], check=True)
        run(["keyd", "reload"], check=True)
    except BaseException:
        for path, backup in reversed(backups):
            atomic_copy(backup, path)
        if backups:
            run(["keyd", "reload"], check=False)
        raise
    for path, backup in backups:
        print(f"Updated {path} (backup: {backup})")
    print("keyd reloaded. Return to SMU and click Retry detection.")


if __name__ == "__main__":
    setup()
