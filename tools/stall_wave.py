#!/usr/bin/env python3
"""高并发卡流波次测试：先正常服务 33 个请求让 64MB×32 在 0.3s 左右扩容到 128 路
（单连接 0.32MB/s + 20ms 延迟），再让接下来一整波 130 条在途连接同时空闲超时，
验证不会误触发全局失败（固定 >60 次的旧阈值会在首次重试就判死）、重连后文件完整。

用法：
    python tools/stall_wave.py <新版 exe>
"""
import hashlib
import os
import shutil
import subprocess
import sys
import time

HERE = os.path.dirname(os.path.abspath(__file__))
PY = sys.executable
PORT = 8916
SIZE = 64 * 1024 * 1024
CONN = 32
SERVE_FIRST = 33
STALL_COUNT = 130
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


def main():
    exe = sys.argv[1]
    srv = subprocess.Popen(
        [PY, os.path.join(HERE, "bench_server_stall.py"), "--port", str(PORT),
         "--serve-first", str(SERVE_FIRST), "--stall-count", str(STALL_COUNT),
         "--stall-after-kb", "64", "--stall-secs", "60",
         "--rate-mbps", "0.32", "--latency-ms", "20"],
        stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
    )
    time.sleep(0.5)
    d = os.path.join(os.environ.get("TEMP", "."), "stallwave")
    shutil.rmtree(d, ignore_errors=True)
    os.makedirs(d)
    t0 = time.time()
    try:
        p = subprocess.run(
            [exe, "--headless", URL, "-c", str(CONN), "-d", d],
            stdout=subprocess.PIPE, stderr=subprocess.STDOUT, timeout=90,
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
    if files:
        fp = os.path.join(d, files[0])
        ok = os.path.getsize(fp) == SIZE and file_hash(fp) == expected_hash(SIZE)
    print("== wave exe=%s elapsed=%.2fs rc=%s bytes_ok=%s serve_first=%d stall_count=%d" % (
        os.path.basename(exe), dt, rc, ok, SERVE_FIRST, STALL_COUNT))
    lines = [l.strip() for l in out.splitlines()
             if any(k in l for k in ("卡流", "空闲超时", "完成：", "失败", "结果", "均分", "目标并发"))]
    for l in lines[:10]:
        print("   " + l)
    if len(lines) > 14:
        print("   ...")
    for l in lines[-4:]:
        print("   " + l)
    return 0 if ok else 1


if __name__ == "__main__":
    sys.exit(main())
