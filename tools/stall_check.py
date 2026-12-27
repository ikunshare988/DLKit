#!/usr/bin/env python3
"""A/B 验证卡流/空闲超时换路：同一个卡流服务器分别跑旧版与新版本地增强 exe。

4MB × 4 路，服务器让前 5 个大请求各发出 64KB 后卡住 60s：旧版要等首轮请求全部结束
（约 46s），新版 10s 判定卡流并重连其余 4 条后完成（约 10.3s，快 ~4.5×）。

用法：
    python tools/stall_check.py <旧版 exe> <新版 exe>
"""
import hashlib
import os
import shutil
import subprocess
import sys
import time

HERE = os.path.dirname(os.path.abspath(__file__))
PY = sys.executable
PORT = 8915
SIZE = 4 * 1024 * 1024
CONN = 4
BLOCK = 64 * 1024
URL = "http://127.0.0.1:%d/file.bin?size=%d" % (PORT, SIZE)


def expected_hash(size):
    h = hashlib.sha256()
    pos = 0
    idx = 0
    while pos < size:
        n = min(BLOCK, size - pos)
        h.update((hashlib.sha256(b"block-%d" % idx).digest() * (BLOCK // 32))[:n])
        pos += n
        idx += 1
    return h.hexdigest()


def file_hash(path):
    h = hashlib.sha256()
    with open(path, "rb") as f:
        for chunk in iter(lambda: f.read(1 << 20), b""):
            h.update(chunk)
    return h.hexdigest()


def run_case(tag, exe, timeout):
    srv = subprocess.Popen(
        [PY, os.path.join(HERE, "bench_server_stall.py"), "--port", str(PORT),
         "--stall-count", "5", "--stall-after-kb", "64", "--stall-secs", "60"],
        stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
    )
    time.sleep(0.5)
    d = os.path.join(os.environ.get("TEMP", "."), "stallcheck-" + tag)
    shutil.rmtree(d, ignore_errors=True)
    os.makedirs(d)
    t0 = time.time()
    try:
        p = subprocess.run(
            [exe, "--headless", URL, "-c", str(CONN), "-d", d],
            stdout=subprocess.PIPE, stderr=subprocess.STDOUT, timeout=timeout,
        )
        dt = time.time() - t0
        out = p.stdout.decode("utf-8", "replace")
        rc = p.returncode
    except subprocess.TimeoutExpired as e:
        dt = time.time() - t0
        out = (e.stdout or b"").decode("utf-8", "replace")
        rc = "TIMEOUT"
    finally:
        srv.kill()
        srv.wait()
    files = [x for x in os.listdir(d) if not x.endswith(".state")] if os.path.isdir(d) else []
    ok = False
    got_hash = None
    if files:
        got_hash = file_hash(os.path.join(d, files[0]))
        ok = os.path.getsize(os.path.join(d, files[0])) == SIZE and got_hash == expected_hash(SIZE)
    print("== %s  exe=%s  elapsed=%.2fs  rc=%s  bytes_ok=%s" % (tag, os.path.basename(exe), dt, rc, ok))
    for l in out.splitlines():
        if any(k in l for k in ("均分", "并发", "卡流", "空闲超时", "完成：", "连接失败", "结果")):
            print("   " + l.strip())
    return ok, dt


def main():
    old_exe, new_exe = sys.argv[1], sys.argv[2]
    ok_old, dt_old = run_case("old", old_exe, timeout=90)
    ok_new, dt_new = run_case("new", new_exe, timeout=40)
    print("SUMMARY old=%.2fs ok=%s  new=%.2fs ok=%s  speedup=%.2fx" % (
        dt_old, ok_old, dt_new, ok_new, (dt_old / dt_new) if dt_new > 0 else 0))
    return 0 if (ok_old and ok_new) else 1


if __name__ == "__main__":
    sys.exit(main())
