#!/usr/bin/env python3
"""asyncio 版本地基准服务器：单线程事件循环，能轻松撑住 128+ 并发连接，
避免 ThreadingHTTPServer 在 128 路限速连接下先于客户端成为瓶颈。

用法：
    python tools/bench_server_fast.py --port 8921 --rate-mbps 0.32 --latency-ms 20

GET /file.bin?size=N   [Range: bytes=a-b]  固定内容（按 64KB 块重复）
"""
import argparse
import asyncio
import hashlib
import time
from urllib.parse import parse_qs, urlparse

BLOCK = 64 * 1024
CHUNK = 32 * 1024
PAYLOAD = hashlib.sha256(b"dlkit-bench").digest() * (BLOCK // 32)
ARGS = None


async def handle(reader, writer):
    try:
        while True:
            head = await reader.readuntil(b"\r\n\r\n")
            if not head:
                return
            lines = head.decode("latin-1").split("\r\n")
            method, target, _ = lines[0].split(" ", 2)
            headers = {}
            for ln in lines[1:]:
                if ":" in ln:
                    k, v = ln.split(":", 1)
                    headers[k.strip().lower()] = v.strip()
            u = urlparse(target)
            q = parse_qs(u.query)
            size = int(q.get("size", ["0"])[0]) if "size" in q else ARGS.size_mb * 1024 * 1024
            if size <= 0:
                size = ARGS.size_mb * 1024 * 1024
            if ARGS.latency_ms > 0:
                await asyncio.sleep(ARGS.latency_ms / 1000.0)
            start, end = 0, size - 1
            rng = headers.get("range")
            if rng and rng.startswith("bytes="):
                try:
                    a, b = rng[6:].split("-", 1)
                    start = int(a) if a else 0
                    end = int(b) if b else size - 1
                    end = min(end, size - 1)
                except ValueError:
                    pass
            length = end - start + 1
            if rng and method == "GET":
                status = "206 Partial Content"
                extra = "Content-Range: bytes %d-%d/%d\r\n" % (start, end, size)
            else:
                status = "200 OK"
                extra = ""
            resp = (
                "HTTP/1.1 %s\r\n"
                "Content-Type: application/octet-stream\r\n"
                "Content-Length: %d\r\n"
                "Accept-Ranges: bytes\r\n"
                "ETag: \"fast-%d\"\r\n"
                "%s\r\n" % (status, length, size, extra)
            ).encode("latin-1")
            writer.write(resp)
            if method == "HEAD":
                await writer.drain()
                continue
            remaining = length
            sent = 0
            begin = time.monotonic()
            n0 = (start % BLOCK)
            while remaining > 0:
                room = BLOCK - n0
                n = min(CHUNK, remaining, room)
                writer.write(PAYLOAD[n0:n0 + n])
                n0 = (n0 + n) % BLOCK
                remaining -= n
                sent += n
                try:
                    await writer.drain()
                except (ConnectionResetError, BrokenPipeError):
                    return
                if ARGS.rate_mbps > 0:
                    due = begin + sent / (ARGS.rate_mbps * 1024 * 1024)
                    delay = due - time.monotonic()
                    if delay > 0.001:
                        await asyncio.sleep(delay)
    except (asyncio.IncompleteReadError, ConnectionResetError, BrokenPipeError, asyncio.CancelledError):
        pass
    finally:
        try:
            writer.close()
        except Exception:
            pass


async def main():
    srv = await asyncio.start_server(handle, "127.0.0.1", ARGS.port, backlog=2048)
    print("fast bench on %d rate=%s latency=%d" % (ARGS.port, ARGS.rate_mbps, ARGS.latency_ms), flush=True)
    async with srv:
        await srv.serve_forever()


if __name__ == "__main__":
    p = argparse.ArgumentParser()
    p.add_argument("--port", type=int, default=8920)
    p.add_argument("--size-mb", type=int, default=100)
    p.add_argument("--rate-mbps", type=float, default=0)
    p.add_argument("--latency-ms", type=int, default=0)
    ARGS = p.parse_args()
    try:
        asyncio.run(main())
    except KeyboardInterrupt:
        pass
