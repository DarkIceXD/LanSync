"""Time local end-to-end rounds with a release LANSYNC_BIN and disposable profiles."""
import argparse
import json
import statistics
import time

from test_sync import SyncTests


def measure(count, size, samples, edit, stats):
    case = SyncTests()
    case.setUp()
    try:
        case.configure()
        data = bytes(size)
        for folder in (case.host, case.guest):
            for i in range(count):
                (folder / f"{i:05d}.bin").write_bytes(data)
        with case.server() as port:
            case.sync(port)  # enroll
            case.sync(port)  # warm up
            times = []
            phases = []
            for i in range(samples):
                if edit:
                    data = bytes([i % 255 + 1]) * size
                    (case.guest / "00000.bin").write_bytes(data)
                start = time.perf_counter()
                result = case.cli("guest", "run", "--once", "--connect", f"127.0.0.1:{port}",
                                  *(["--stats"] if stats else []))
                times.append(1000 * (time.perf_counter() - start))
                if stats:
                    phases.append(next(json.loads(line[6:]) for line in result.stderr.splitlines()
                                       if line.startswith("stats ")))
                if edit:
                    case.assertEqual((case.host / "00000.bin").read_bytes(), data)
        detail = {k: statistics.median(row[k] for row in phases) for k in phases[0]} if stats else {}
        return statistics.median(times), detail
    finally:
        case.doCleanups()


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--samples", type=int, default=7)
    parser.add_argument("--stats", action="store_true", help="Include guest phase medians")
    args = parser.parse_args()
    if args.samples < 1:
        parser.error("--samples must be positive")
    for count, size, edit in [(0, 0, False), (1, 1024, False), (1, 4 << 20, False),
                              (4096, 1024, False), (4096, 1024, True), (1, 128 << 20, False)]:
        median, detail = measure(count, size, args.samples, edit, args.stats)
        print(f"{count} × {size} bytes, {'one edit' if edit else 'unchanged'}: {median:.1f} ms",
              flush=True)
        if detail:
            print("  ", detail, flush=True)
