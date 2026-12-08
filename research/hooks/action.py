"""Controlled actions inside the harness's temporary working directory."""

import argparse
from pathlib import Path
import time


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("provider", choices=("claude", "codex"))
    parser.add_argument("step", choices=("pair", "failure", "wait"))
    args = parser.parse_args()
    work = Path(args.provider)
    if args.step == "pair":
        for name in ("first", "second"):
            (work / f"{name}.txt").write_bytes(b"agent\n")
    elif args.step == "failure":
        (work / "failed.txt").write_bytes(b"partial\n")
        return 7
    else:
        (work / "during.txt").write_bytes(b"waiting\n")
        deadline = time.monotonic() + 10
        while (work / "external.txt").read_bytes() != b"outside\n":
            if time.monotonic() >= deadline:
                raise TimeoutError(f"{args.provider}: external writer did not respond")
            time.sleep(0.05)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
