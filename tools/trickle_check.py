#!/usr/bin/env python3
"""验证低速/滴流兜底：

1. range 模式（支持分片）：服务器每 0.5s 只发 1 字节；用
   DLKIT_MIN_RATE_WINDOW=2 / DLKIT_MIN_RATE_BYTES=8192 让兜底在 2s 窗口后生效，
   期望日志出现「滴流」、任务较快失败（不会永远挂着）。
2. norange 模式（单连接下载）：同样滴流；期望单连接分支报「下载速率过低」并退出。
3. normal 模式（正常全速）：同样窗口配置下 8MB 下载应完整成功（内容 sha256 一致），
   确认兜底不会误伤正常下载。

用法：
    python tools/trickle_check.py <增强版 exe>
"""
import hashlib
import os
import shutil
import subprocess
import sys
import time

HERE = os.path.dirname(os.path.abspath(__file__))
PY = sys.executable
PORT = 8917
SIZE = 8 * 1024 * 1024
BLOCK = 64 * 1024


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


def run_case(exe, tag, mode, conn, timeout, env_extra, expect_ok):
    url = "http://127.0.0.1:%d/file.bin?size=%d" % (PORT, SIZE)
    srv = subprocess.Popen(
        [PY, os.path.join(HERE, "bench_server_trickle.py"), "--port", str(PORT),
         "--mode", mode, "--tick-ms", "500", "--bytes-per-tick", "1"],
        stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
    )
    time.sleep(0.5)
    d = os.path.join(os.environ.get("TEMP", "."), "tricklecheck-" + tag)
    shutil.rmtree(d, ignore_errors=True)
    os.makedirs(d)
    env = dict(os.environ)
    env.update(env_extra)
    env["PYTHONIOENCODING"] = "utf-8"
    t0 = time.time()
    try:
        p = subprocess.run(
            [exe, "--headless", url, "-c", str(conn), "-d", d],
            stdout=subprocess.PIPE, stderr=subprocess.STDOUT, timeout=timeout, env=env,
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
    bytes_ok = False
    if files:
        fp = os.path.join(d, files[0])
        bytes_ok = os.path.getsize(fp) == SIZE and file_hash(fp) == expected_hash(SIZE)
    if expect_ok:
        passed = rc == 0 and bytes_ok
    else:
        passed = (rc not in (0, "TIMEOUT")) and dt < timeout - 2
    print("== %-18s mode=%-7s c=%d elapsed=%.2fs rc=%s bytes_ok=%s pass=%s" % (
        tag, mode, conn, dt, rc, bytes_ok, passed))
    for l in out.splitlines():
        if any(k in l for k in ("滴流", "速率过低", "多次重试", "完成：", "结果", "失败", "中止")):
            print("   " + l.strip())
    return passed


def main():
    exe = sys.argv[1]
    fast_env = {"DLKIT_MIN_RATE_WINDOW": "2", "DLKIT_MIN_RATE_BYTES": "8192"}
    results = []
    results.append(run_case(exe, "range-trickle", "range", 8, timeout=45,
                            env_extra=fast_env, expect_ok=False))
    results.append(run_case(exe, "norange-trickle", "norange", 8, timeout=25,
                            env_extra=fast_env, expect_ok=False))
    results.append(run_case(exe, "normal-ok", "normal", 8, timeout=30,
                            env_extra=fast_env, expect_ok=True))
    print("SUMMARY", "ALL_OK" if all(results) else "HAS_FAIL", results)
    return 0 if all(results) else 1


if __name__ == "__main__":
    sys.exit(main())
