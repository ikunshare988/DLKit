#!/usr/bin/env python3
"""双源镜像卡流切换测试：

主源（端口 8931）正常服务第 1 个请求（1MB 首段，用来完成探测并填好比对字节），
之后所有大请求只发 64KB 就挂起 30s；镜像源（端口 8932）全速正常。
在临时目录放置 exe + config/mirrors.json，把主源前缀映射到镜像源前缀：
- 镜像校验通过后应加入为并行源；
- 主源在途连接空闲超时（10s）后冷却，剩余分块由镜像源接手；
- 最终文件字节完全正确（内容按绝对偏移生成，sha256 可核对）。

用法：
    python tools/stall_mirror_check.py <新版增强 exe>
"""
import hashlib
import json
import os
import shutil
import subprocess
import sys
import time

HERE = os.path.dirname(os.path.abspath(__file__))
PY = sys.executable
PORT_PRIMARY = 8931
PORT_MIRROR = 8932
SIZE = 16 * 1024 * 1024
CONN = 8
BLOCK = 64 * 1024
URL = "http://127.0.0.1:%d/file.bin?size=%d" % (PORT_PRIMARY, SIZE)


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
    exe_in = os.path.abspath(sys.argv[1])
    work = os.path.join(os.environ.get("TEMP", "."), "dlkit-mirror-check")
    shutil.rmtree(work, ignore_errors=True)
    os.makedirs(os.path.join(work, "config"))
    exe = os.path.join(work, "dlkit.exe")
    shutil.copy2(exe_in, exe)
    cfg = {
        "enabled": True,
        "rules": [{
            "from": "http://127.0.0.1:%d/" % PORT_PRIMARY,
            "to": "http://127.0.0.1:%d/" % PORT_MIRROR,
        }],
    }
    with open(os.path.join(work, "config", "mirrors.json"), "w", encoding="utf-8") as f:
        json.dump(cfg, f)
    srv_p = subprocess.Popen(
        [PY, os.path.join(HERE, "bench_server_stall.py"), "--port", str(PORT_PRIMARY),
         "--serve-first", "1", "--stall-count", "999", "--stall-after-kb", "64",
         "--stall-secs", "30"],
        stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
    )
    srv_m = subprocess.Popen(
        [PY, os.path.join(HERE, "bench_server_stall.py"), "--port", str(PORT_MIRROR),
         "--serve-first", "999999", "--stall-count", "0"],
        stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
    )
    time.sleep(0.6)
    out_dir = os.path.join(work, "downloads")
    env = dict(os.environ)
    env["PYTHONIOENCODING"] = "utf-8"
    env.pop("DLKIT_NO_MIRROR", None)
    t0 = time.time()
    try:
        p = subprocess.run(
            [exe, "--headless", URL, "-c", str(CONN), "-d", out_dir],
            stdout=subprocess.PIPE, stderr=subprocess.STDOUT, timeout=60, env=env,
        )
        dt = time.time() - t0
        out = p.stdout.decode("utf-8", "replace")
        rc = p.returncode
    except subprocess.TimeoutExpired as e:
        dt = time.time() - t0
        out = (e.stdout or b"").decode("utf-8", "replace")
        rc = "TIMEOUT"
    finally:
        srv_p.kill()
        srv_p.wait()
        srv_m.kill()
        srv_m.wait()
    files = [x for x in os.listdir(out_dir) if not x.endswith(".state")] if os.path.isdir(out_dir) else []
    bytes_ok = False
    if files:
        fp = os.path.join(out_dir, files[0])
        bytes_ok = os.path.getsize(fp) == SIZE and file_hash(fp) == expected_hash(SIZE)
    mirror_joined = "镜像已加入" in out
    switched = ("卡流" in out) or ("空闲超时" in out) or ("滴流" in out) or ("不使用" in out)
    ok = rc == 0 and bytes_ok and mirror_joined and switched and dt < 45
    print("== mirror-stall exe=%s elapsed=%.2fs rc=%s bytes_ok=%s mirror_joined=%s switched=%s pass=%s" % (
        os.path.basename(exe_in), dt, rc, bytes_ok, mirror_joined, switched, ok))
    for l in out.splitlines():
        if any(k in l for k in ("镜像已加入", "卡流", "空闲超时", "滴流", "镜像过慢", "不使用",
                                "完成：", "结果", "失败", "连接失败")):
            print("   " + l.strip())
    return 0 if ok else 1


if __name__ == "__main__":
    sys.exit(main())
