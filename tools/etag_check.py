#!/usr/bin/env python3
"""验证 TTFB 相关改动（进程内起本地测试服务器）：

1. redirect-cache：`--bench /redir --repeat 2` 同一进程跑两轮，第二轮命中内存中的
   最终跳转地址缓存，服务器只应看到 1 次 /redir 请求；两轮文件内容都正确。
2. resume-match：构造 v2 状态文件（位图 + ETag/Last-Modified + final_url），
   远端文件未变化（同 ETag）→ 请求带 If-Range，断点续传成功，内容正确。
3. resume-mismatch：远端文件已换（ETag/内容都变）→ If-Range 返回 200，
   日志出现「远端文件已变化」，自动丢弃旧位图并从 0 重下，内容为新版本（不混旧数据）。
4. cached-expired：状态文件里缓存的最终地址返回 410 → 日志出现「缓存的最终地址返回
   HTTP 410」，自动回原始地址重探并带 If-Range 续传成功。
5. state-v2-writer：慢速下载中途停掉，检查新写出的状态文件是 DLKBIT02 且带元数据
   （etag / last_modified / validator / final_url）。

用法：
    python tools/etag_check.py <增强版 exe>
"""
import hashlib
import json
import os
import shutil
import struct
import subprocess
import sys
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from urllib.parse import parse_qs, urlparse

BLOCK = 64 * 1024
SIZE = 8 * 1024 * 1024
UNIT = 1024 * 1024
_bcache = {}
_block = threading.Lock()


def block_data(ver, idx):
    key = (ver, idx)
    with _block:
        b = _bcache.get(key)
        if b is None:
            b = hashlib.sha256(b"ver-%d-block-%d" % (ver, idx)).digest() * (BLOCK // 32)
            _bcache[key] = b
        return b


def content_bytes(ver, start, length):
    out = bytearray()
    pos = start
    end = start + length
    while pos < end:
        bi = pos // BLOCK
        bo = pos % BLOCK
        n = min(BLOCK - bo, end - pos)
        out += block_data(ver, bi)[bo:bo + n]
        pos += n
    return bytes(out)


def expected_hash(ver, size=SIZE):
    h = hashlib.sha256()
    pos = 0
    idx = 0
    while pos < size:
        n = min(BLOCK, size - pos)
        h.update(block_data(ver, idx)[:n])
        pos += n
        idx += 1
    return h.hexdigest()


def file_hash(path):
    h = hashlib.sha256()
    with open(path, "rb") as f:
        for chunk in iter(lambda: f.read(1 << 20), b""):
            h.update(chunk)
    return h.hexdigest()


def etag_of(ver):
    return '"v%d"' % ver


def lm_of(ver):
    return "Mon, 01 Jan 2024 00:00:0%d GMT" % ver


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, fmt, *args):
        pass

    def do_GET(self):
        st = self.server.st
        u = urlparse(self.path)
        path = u.path
        q = parse_qs(u.query)
        st["requests"].append({
            "path": path,
            "range": self.headers.get("Range"),
            "if_range": self.headers.get("If-Range"),
        })
        if path == "/expired":
            self.send_response(410)
            self.send_header("Content-Length", "0")
            self.end_headers()
            return
        if path == "/redir":
            st["redir_hits"] += 1
            self.send_response(302)
            self.send_header("Location", "/cdn/file.bin?" + u.query)
            self.send_header("Content-Length", "0")
            self.end_headers()
            return
        if path in ("/cdn/file.bin", "/file.bin", "/fresh/file.bin"):
            ver = self.server.ver
            etag = etag_of(ver)
            size = int(q.get("size", [str(SIZE)])[0])
            slow_ms = float(q.get("slow", ["0"])[0])
            rng = self.headers.get("Range")
            if_range = self.headers.get("If-Range")
            honor_range = not (if_range and if_range != etag)
            if honor_range and rng and rng.startswith("bytes="):
                a, b = rng[6:].split("-", 1)
                start = int(a) if a else 0
                end = min(int(b) if b else size - 1, size - 1)
                self.send_response(206)
                self.send_header("Content-Range", "bytes %d-%d/%d" % (start, end, size))
            else:
                start, end = 0, size - 1
                self.send_response(200)
            self.send_header("Content-Type", "application/octet-stream")
            self.send_header("Content-Length", str(end - start + 1))
            self.send_header("Accept-Ranges", "bytes")
            self.send_header("ETag", etag)
            self.send_header("Last-Modified", lm_of(ver))
            self.end_headers()
            # 首段（1MB 探测请求）始终全速，保证很快有完成单元写进位图；
            # 其余分块走慢速闸门（全局仅 2 个块同时在传），让 8MB 下载持续 8~10s
            slow_this = slow_ms > 0 and not (start == 0 and end - start + 1 <= 1024 * 1024)
            remaining = end - start + 1
            pos = start
            while remaining > 0:
                bi = pos // BLOCK
                bo = pos % BLOCK
                n = min(BLOCK - bo, remaining)
                if slow_this:
                    self.server.slow_sem.acquire()
                try:
                    try:
                        self.wfile.write(block_data(ver, bi)[bo:bo + n])
                        self.wfile.flush()
                    except (BrokenPipeError, ConnectionResetError, OSError):
                        return
                    if slow_this:
                        time.sleep(slow_ms / 1000.0)
                finally:
                    if slow_this:
                        self.server.slow_sem.release()
                pos += n
                remaining -= n
            return
        self.send_response(404)
        self.send_header("Content-Length", "0")
        self.end_headers()


class Server(ThreadingHTTPServer):
    daemon_threads = True
    request_queue_size = 256

    def handle_error(self, request, client_address):
        # 客户端主动断开（下载完成后 Engine 关闭多余连接）会触发 ConnectionReset，
        # 属于预期情况，不打印堆栈
        pass


def start_server(ver):
    srv = Server(("127.0.0.1", 0), Handler)
    srv.ver = ver
    srv.st = {"requests": [], "redir_hits": 0}
    srv.slow_sem = threading.Semaphore(2)
    t = threading.Thread(target=srv.serve_forever, daemon=True)
    t.start()
    base = "http://127.0.0.1:%d" % srv.server_address[1]
    return srv, base


def write_state_v2(path, size, unit, done_units, meta):
    units = (size + unit - 1) // unit
    words = (units + 63) // 64
    bits = [0] * words
    for u in done_units:
        bits[u >> 6] |= 1 << (u & 63)
    raw = b"DLKBIT02" + struct.pack("<QQQ", size, unit, words)
    raw += b"".join(struct.pack("<Q", w) for w in bits)
    mb = json.dumps(meta).encode("utf-8")
    raw += struct.pack("<I", len(mb)) + mb
    with open(path, "wb") as f:
        f.write(raw)


def make_partial_file(path, ver, done_units):
    with open(path, "wb") as f:
        f.write(content_bytes(ver, 0, len(done_units) * UNIT))
        f.truncate(SIZE)


def find_data_files(d):
    return [os.path.join(d, x) for x in os.listdir(d) if not x.endswith(".state")]


def run_headless(exe, url, c, d, timeout=40):
    env = dict(os.environ)
    env["PYTHONIOENCODING"] = "utf-8"
    t0 = time.time()
    try:
        p = subprocess.run(
            [exe, "--headless", url, "-c", str(c), "-d", d],
            stdout=subprocess.PIPE, stderr=subprocess.STDOUT, timeout=timeout, env=env,
        )
        return time.time() - t0, p.returncode, p.stdout.decode("utf-8", "replace")
    except subprocess.TimeoutExpired as e:
        return time.time() - t0, "TIMEOUT", (e.stdout or b"").decode("utf-8", "replace")


def meta_for(url, final_url, ver):
    return {
        "url": url,
        "final_url": final_url,
        "etag": etag_of(ver),
        "last_modified": lm_of(ver),
        "validator": etag_of(ver),
    }


def case_redirect_cache(exe, tmp):
    srv, base = start_server(1)
    d = os.path.join(tmp, "redirect-cache")
    os.makedirs(d)
    url = base + "/redir?size=%d" % SIZE
    env = dict(os.environ)
    env["PYTHONIOENCODING"] = "utf-8"
    p = subprocess.run(
        [exe, "--bench", url, "-c", "8", "--repeat", "2", "-d", d],
        stdout=subprocess.PIPE, stderr=subprocess.STDOUT, timeout=60, env=env,
    )
    srv.shutdown()
    out = p.stdout.decode("utf-8", "replace")
    lines = [json.loads(x) for x in out.splitlines() if x.strip().startswith("{")]
    ok_hashes = True
    for run in range(2):
        files = find_data_files(os.path.join(d, "c8-r%d" % run))
        if not files or file_hash(files[0]) != expected_hash(1):
            ok_hashes = False
    ok = (len(lines) == 2 and all(x.get("status") == "Done" for x in lines)
          and srv.st["redir_hits"] == 1 and ok_hashes)
    print("== redirect-cache   runs=%d redir_hits=%d hashes_ok=%s pass=%s" % (
        len(lines), srv.st["redir_hits"], ok_hashes, ok))
    return ok


def case_resume_match(exe, tmp):
    srv, base = start_server(1)
    d = os.path.join(tmp, "resume-match")
    os.makedirs(d)
    url = base + "/file.bin?size=%d" % SIZE
    fp = os.path.join(d, "file.bin")
    make_partial_file(fp, 1, [0, 1])
    write_state_v2(fp + ".dlkit.state", SIZE, UNIT, [0, 1], meta_for(url, url, 1))
    dt, rc, out = run_headless(exe, url, 8, d)
    srv.shutdown()
    files = find_data_files(d)
    hok = bool(files) and file_hash(files[0]) == expected_hash(1)
    if_range_seen = any(r["if_range"] == '"v1"' for r in srv.st["requests"])
    log_ok = ("已带 If-Range 校验" in out) and ("发现续传记录：已完成 2/8 块" in out)
    ok = rc == 0 and hok and if_range_seen and log_ok
    print("== resume-match     elapsed=%.2fs rc=%s hash_ok=%s if_range=%s log_ok=%s pass=%s" % (
        dt, rc, hok, if_range_seen, log_ok, ok))
    if not ok:
        print(out[-1200:])
    return ok


def case_resume_mismatch(exe, tmp):
    srv, base = start_server(2)
    d = os.path.join(tmp, "resume-mismatch")
    os.makedirs(d)
    url = base + "/file.bin?size=%d" % SIZE
    fp = os.path.join(d, "file.bin")
    # 旧文件前 2MB 是 v1 内容，旧状态记录的是 v1 的 ETag；服务器现在已是 v2
    make_partial_file(fp, 1, [0, 1])
    write_state_v2(fp + ".dlkit.state", SIZE, UNIT, [0, 1], meta_for(url, url, 1))
    dt, rc, out = run_headless(exe, url, 8, d)
    srv.shutdown()
    files = find_data_files(d)
    hok = bool(files) and file_hash(files[0]) == expected_hash(2)
    changed_log = "远端文件已变化" in out
    reqs = srv.st["requests"]
    first_if = bool(reqs) and reqs[0]["if_range"] == '"v1"'
    later_no_if = any(r["if_range"] is None for r in reqs[1:])
    ok = rc == 0 and hok and changed_log and first_if and later_no_if
    print("== resume-mismatch  elapsed=%.2fs rc=%s hash_v2_ok=%s changed_log=%s if_range_first=%s retry_no_if=%s pass=%s" % (
        dt, rc, hok, changed_log, first_if, later_no_if, ok))
    if not ok:
        print(out[-1200:])
    return ok


def case_cached_expired(exe, tmp):
    srv, base = start_server(1)
    d = os.path.join(tmp, "cached-expired")
    os.makedirs(d)
    url = base + "/redir?size=%d" % SIZE
    fp = os.path.join(d, "redir")
    make_partial_file(fp, 1, [0, 1])
    write_state_v2(fp + ".dlkit.state", SIZE, UNIT, [0, 1],
                   meta_for(url, base + "/expired", 1))
    dt, rc, out = run_headless(exe, url, 8, d)
    srv.shutdown()
    files = find_data_files(d)
    hok = bool(files) and file_hash(files[0]) == expected_hash(1)
    expired_log = "缓存的最终地址返回 HTTP 410" in out
    reqs = srv.st["requests"]
    tried_expired = bool(reqs) and reqs[0]["path"] == "/expired"
    ok = rc == 0 and hok and expired_log and tried_expired
    print("== cached-expired   elapsed=%.2fs rc=%s hash_ok=%s expired_log=%s try_expired_first=%s pass=%s" % (
        dt, rc, hok, expired_log, tried_expired, ok))
    if not ok:
        print(out[-1200:])
    return ok


def case_state_writer(exe, tmp):
    srv, base = start_server(1)
    d = os.path.join(tmp, "state-writer")
    os.makedirs(d)
    url = base + "/file.bin?size=%d&slow=150" % SIZE
    env = dict(os.environ)
    env["PYTHONIOENCODING"] = "utf-8"
    p = subprocess.Popen(
        [exe, "--headless", url, "-c", "8", "-d", d],
        stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, env=env,
    )
    time.sleep(6.2)
    p.kill()
    p.wait()
    srv.shutdown()
    sp = os.path.join(d, "file.bin.dlkit.state")
    ok = False
    detail = "no-state"
    if os.path.exists(sp):
        raw = open(sp, "rb").read()
        if len(raw) >= 36 and raw[:8] == b"DLKBIT02":
            n = struct.unpack_from("<Q", raw, 24)[0]
            off = 32 + n * 8
            mlen = struct.unpack_from("<I", raw, off)[0]
            meta = json.loads(raw[off + 4:off + 4 + mlen].decode("utf-8"))
            words = [struct.unpack_from("<Q", raw, 32 + i * 8)[0] for i in range(n)]
            ok = (meta.get("etag") == '"v1"' and meta.get("validator") == '"v1"'
                  and meta.get("last_modified") == lm_of(1)
                  and meta.get("final_url", "").find("/file.bin") >= 0
                  and any(w != 0 for w in words))
            detail = "meta=%s words_nonzero=%s" % (meta, any(w != 0 for w in words))
        else:
            detail = "magic=%r len=%d" % (raw[:8], len(raw))
    print("== state-v2-writer  %s pass=%s" % (detail, ok))
    return ok


def main():
    exe = os.path.abspath(sys.argv[1])
    tmp = os.path.join(os.environ.get("TEMP", "."), "etagcheck")
    shutil.rmtree(tmp, ignore_errors=True)
    os.makedirs(tmp)
    results = [
        case_redirect_cache(exe, tmp),
        case_resume_match(exe, tmp),
        case_resume_mismatch(exe, tmp),
        case_cached_expired(exe, tmp),
        case_state_writer(exe, tmp),
    ]
    print("SUMMARY", "ALL_OK" if all(results) else "HAS_FAIL", results)
    return 0 if all(results) else 1


if __name__ == "__main__":
    sys.exit(main())
