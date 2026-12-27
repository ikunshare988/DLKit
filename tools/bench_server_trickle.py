#!/usr/bin/env python3
"""低速滴流测试服务器：响应头正常返回，但正文每 --tick-ms 毫秒只发 --bytes-per-tick 字节。

用来验证低速兜底（DLKIT_MIN_RATE_WINDOW / DLKIT_MIN_RATE_BYTES）：
- mode=range：支持 Range（206），模拟分块连接被滴流拖住；
- mode=norange：忽略 Range 返回 200，模拟单连接下载被滴流拖住；
- mode=normal：正常支持 Range 并全速返回（验证正常下载不会误触发兜底）。

内容按绝对偏移生成（每 64KB = sha256(块号) 重复），与 bench_server_stall 一致，可核对 sha256。

用法：
    python tools/bench_server_trickle.py --port 8917 --mode range --tick-ms 500 --bytes-per-tick 1
"""
import argparse
import hashlib
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from urllib.parse import parse_qs, urlparse

BLOCK = 64 * 1024
ARGS = None
_cache = {}
_lock = threading.Lock()


def block_bytes(idx):
    with _lock:
        b = _cache.get(idx)
        if b is None:
            b = hashlib.sha256(b"block-%d" % idx).digest() * (BLOCK // 32)
            _cache[idx] = b
        return b


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, fmt, *args):
        pass

    def do_GET(self):
        q = parse_qs(urlparse(self.path).query)
        size = int(q.get("size", [0])[0])
        start, end = 0, size - 1
        rng = self.headers.get("Range")
        if ARGS.mode != "norange" and rng and rng.startswith("bytes="):
            a, b = rng[6:].split("-", 1)
            start = int(a) if a else 0
            end = min(int(b) if b else size - 1, size - 1)
            self.send_response(206)
            self.send_header("Content-Range", "bytes %d-%d/%d" % (start, end, size))
        else:
            self.send_response(200)
        self.send_header("Content-Type", "application/octet-stream")
        self.send_header("Content-Length", str(end - start + 1))
        self.send_header("Accept-Ranges", "bytes" if ARGS.mode != "norange" else "none")
        self.send_header("ETag", '"trickle-v1"')
        self.end_headers()

        remaining = end - start + 1
        pos = start
        sent = 0
        trickle = ARGS.tick_ms > 0 and ARGS.mode != "normal"
        while sent < remaining:
            bi = pos // BLOCK
            bo = pos % BLOCK
            if trickle:
                n = min(ARGS.bytes_per_tick, BLOCK - bo, remaining - sent)
            else:
                n = min(BLOCK - bo, remaining - sent)
            try:
                self.wfile.write(block_bytes(bi)[bo:bo + n])
                self.wfile.flush()
            except (BrokenPipeError, ConnectionResetError, OSError):
                return
            pos += n
            sent += n
            if trickle and sent < remaining:
                time.sleep(ARGS.tick_ms / 1000.0)


class TrickleServer(ThreadingHTTPServer):
    daemon_threads = True
    # 默认 backlog 只有 5：并发扩容后上百条连接同时重连时会被本机拒连，这里放大
    request_queue_size = 256


def main():
    global ARGS
    p = argparse.ArgumentParser()
    p.add_argument("--port", type=int, default=8917)
    p.add_argument("--mode", choices=["range", "norange", "normal"], default="range")
    p.add_argument("--tick-ms", type=float, default=500.0, help="两次发送之间的间隔（毫秒）")
    p.add_argument("--bytes-per-tick", type=int, default=1, help="每次发送的字节数（<=64KB）")
    ARGS = p.parse_args()
    print("trickle server on %d mode=%s tick=%.0fms bytes=%d" % (
        ARGS.port, ARGS.mode, ARGS.tick_ms, ARGS.bytes_per_tick), flush=True)
    TrickleServer(("127.0.0.1", ARGS.port), Handler).serve_forever()


if __name__ == "__main__":
    main()
