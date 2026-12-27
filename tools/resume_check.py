"""Run from source root: python tools/resume_check.py <DLKit.exe>."""
from pathlib import Path
import sys
import tempfile

from etag_check import (SIZE, UNIT, expected_hash, file_hash, make_partial_file,
                        meta_for, run_headless, start_server, write_state_v2)


def check(exe, case):
    srv, base = start_server(2)
    try:
        with tempfile.TemporaryDirectory(prefix="dlkit-resume-") as folder:
            url = f"{base}/file.bin?size={SIZE}"
            old_url = url + "&old=1" if case == "changed_url" else url
            path = Path(folder) / "file.bin"
            state = Path(str(path) + ".dlkit.state")
            version = 1 if case in ("changed_url", "no_validator") else 2
            if case != "missing":
                make_partial_file(path, version, [0, 1])
                if case == "short":
                    with path.open("r+b") as f:
                        f.truncate(UNIT)
            meta = meta_for(old_url, old_url, version)
            if case == "no_validator":
                meta.update(validator=None, etag=None, last_modified=None)
            write_state_v2(state, SIZE, UNIT, [0, 1], meta)
            before = (file_hash(path), state.read_bytes()) if case == "changed_url" else None
            _, rc, out = run_headless(exe, url, 8, folder)
            target = path.with_name("file (1).bin") if before else path
            ok = rc == 0 and target.is_file() and file_hash(target) == expected_hash(2)
            if before:
                ok = ok and before == (file_hash(path), state.read_bytes())
            if case == "normal":
                ok = ok and "已完成 2/8 块" in out
            print(case, "PASS" if ok else "FAIL", flush=True)
            if not ok:
                print(out[-1000:])
            return ok
    finally:
        srv.shutdown()
        srv.server_close()


if __name__ == "__main__":
    cases = ("changed_url", "missing", "short", "no_validator", "normal")
    results = [check(str(Path(sys.argv[1]).resolve()), case) for case in cases]
    sys.exit(0 if all(results) else 1)
