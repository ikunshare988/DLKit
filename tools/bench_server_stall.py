#!/usr/bin/env python3
"""卡流/空闲超时测试服务器：前 `--serve-first` 个超过 1 块的大请求正常返回（可配合
`--rate-mbps`/`--latency-ms` 让引擎先完成建连与扩容），之后最多 `--stall-count` 个
大请求在发出 `--stall-after-kb` KB 后挂起 `--stall-secs` 秒（不发数据也不关连接，
模拟服务端/中间链路静默丢包）。

内容按绝对偏移生成（每 64KB = sha256(块号) 重复），用于验证空闲超时后
「已写字节保留、从断点换路续下、最终文件字节完全正确」。

用法：
    python tools/bench_server_stall.py --port 8915 --stall-count 5 --stall-after-kb 64 --stall-secs 60
    python tools/bench_server_stall.py --port 8916 --serve-first 33 --stall-count 130 \\
        --rate-mbps 0.32 --latency-ms 20 --stall-after-kb 64 --stall-secs 60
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
_stall_lock = threading.Lock()
_stalled = 0
_seen = 0


def block_bytes(idx):
    with _lock:
        b = _cache.get(idx)
        if b is None:
            b = hashlib.sha256(b"block-%d" % idx).digest() * (BLOCK // 32)
            _cache[idx] = b
        return b


def maybe_stall(nbytes):
    """返回 True 表示本次请求需要卡流（只对超过 1 个块的请求计数）。"""
    global _stalled, _seen
    if nbytes <= BLOCK:
        return False
    with _stall_lock:
        _seen += 1
        if _seen <= ARGS.serve_first:
            return False
        if _stalled >= ARGS.stall_count:
            return False
        _stalled += 1
        return True


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, fmt, *args):
        pass

    def do_GET(self):
        if ARGS.latency_ms > 0:
            time.sleep(ARGS.latency_ms / 1000.0)
        q = parse_qs(urlparse(self.path).query)
        size = int(q.get("size", [0])[0])
        start, end = 0, size - 1
        rng = self.headers.get("Range")
        if rng and rng.startswith("bytes="):
            a, b = rng[6:].split("-", 1)
            start = int(a) if a else 0
            end = min(int(b) if b else size - 1, size - 1)
            self.send_response(206)
            self.send_header("Content-Range", "bytes %d-%d/%d" % (start, end, size))
        else:
            self.send_response(200)
        self.send_header("Content-Type", "application/octet-stream")
        self.send_header("Content-Length", str(end - start + 1))
        self.send_header("Accept-Ranges", "bytes")
        self.end_headers()

        remaining = end - start + 1
        pos = start
        stall = maybe_stall(remaining)
        limit = remaining
        if stall:
            limit = min(remaining, ARGS.stall_after_kb * 1024)
        sent = 0
        while sent < limit:
            bi = pos // BLOCK
            bo = pos % BLOCK
            n = min(BLOCK - bo, limit - sent)
            try:
                self.wfile.write(block_bytes(bi)[bo:bo + n])
                self.wfile.flush()
            except (BrokenPipeError, ConnectionResetError, OSError):
                return
            if ARGS.rate_mbps > 0:
                time.sleep(n / (ARGS.rate_mbps * 1048576.0))
            pos += n
            sent += n
        if stall:
            # 卡住：不再发送任何字节，也不关闭连接（模拟服务端/中间链路静默丢包）
            time.sleep(ARGS.stall_secs)


def main():
    global ARGS
    p = argparse.ArgumentParser()
    p.add_argument("--port", type=int, default=8915)
    p.add_argument("--stall-count", type=int, default=5)
    p.add_argument("--serve-first", type=int, default=0,
                   help="前 N 个超过 1 块的请求正常返回（用于先让引擎扩容/建连），之后再开始卡流")
    p.add_argument("--stall-after-kb", type=int, default=64)
    p.add_argument("--stall-secs", type=float, default=60)
    p.add_argument("--rate-mbps", type=float, default=0.0, help="单连接限速（0=不限）")
    p.add_argument("--latency-ms", type=int, default=0, help="响应头前的固定延迟")
    ARGS = p.parse_args()
    print("stall server on %d count=%d after=%dKB secs=%.0f" % (
        ARGS.port, ARGS.stall_count, ARGS.stall_after_kb, ARGS.stall_secs), flush=True)
    ThreadingHTTPServer(("127.0.0.1", ARGS.port), Handler).serve_forever()


if __name__ == "__main__":
    main()
