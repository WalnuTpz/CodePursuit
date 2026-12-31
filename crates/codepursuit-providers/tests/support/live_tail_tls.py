#!/usr/bin/env python3
"""Local HTTPS SSE peer for live-tail, Responses tier, and Messages speed tests."""

import json
import os
import socket
import ssl
import subprocess
import sys
import tempfile
from pathlib import Path


def main():
    mode = sys.argv[1] if len(sys.argv) > 1 else "live-tail"
    context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    with tempfile.TemporaryDirectory(prefix="codepursuit-b20-tls-") as private_dir:
        os.chmod(private_dir, 0o700)
        key = Path(private_dir) / "server.key"
        cert = Path(private_dir) / "server.pem"
        subprocess.run(
            [
                "openssl", "req", "-x509", "-newkey", "rsa:2048", "-nodes",
                "-keyout", str(key), "-out", str(cert), "-days", "1",
                "-subj", "/CN=127.0.0.1",
                "-addext", "subjectAltName=IP:127.0.0.1",
                "-addext", "basicConstraints=critical,CA:FALSE",
                "-addext", "keyUsage=critical,digitalSignature,keyEncipherment",
                "-addext", "extendedKeyUsage=serverAuth",
            ],
            check=True,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        os.chmod(key, 0o600)
        certificate = cert.read_text(encoding="ascii")
        context.load_cert_chain(cert, key)

    with socket.socket() as listener:
        listener.bind(("127.0.0.1", 0))
        listener.listen(1)
        listener.settimeout(8)
        print(json.dumps({"port": listener.getsockname()[1], "certificate": certificate}), flush=True)
        connection, _ = listener.accept()
        connection.settimeout(5)
        with context.wrap_socket(connection, server_side=True) as stream:
            request = b""
            while b"\r\n\r\n" not in request:
                data = stream.recv(4096)
                if not data:
                    raise EOFError("client closed before request headers")
                request += data
                if len(request) > 16384:
                    raise ValueError("request headers exceed fixture bound")
            headers, body = request.split(b"\r\n\r\n", 1)
            content_length = next(
                int(line.split(b":", 1)[1])
                for line in headers.split(b"\r\n")
                if line.lower().startswith(b"content-length:")
            )
            while len(body) < content_length:
                data = stream.recv(content_length - len(body))
                if not data:
                    raise EOFError("client closed before request body")
                body += data
            if mode == "messages-speed":
                received = json.loads(body[:content_length])
                fields = {
                    name.strip().lower(): value.strip()
                    for name, value in (line.split(b":", 1) for line in headers.split(b"\r\n")[1:])
                }
                request_ok = (
                    headers.startswith(b"POST /v1/messages HTTP/1.1\r\n")
                    and received.get("model") == "fixture-model"
                    and received.get("stream") is True
                    and received.get("speed") == "fast"
                    and "service_tier" not in received
                    and fields.get(b"content-type") == b"application/json"
                    and fields.get(b"accept") == b"text/event-stream"
                    and fields.get(b"x-api-key") == b"placeholder-provider-secret-canary"
                    and fields.get(b"anthropic-version") == b"fixture-v1"
                    and fields.get(b"anthropic-beta") == b"thinking-binding-controls-2026-08-01"
                )
                events = [
                    {"type": "message_start", "message": {
                        "id": "speed-message", "type": "message", "role": "assistant",
                        "content": [], "model": "fixture-model", "stop_reason": None,
                        "stop_sequence": None,
                        "usage": {"input_tokens": 20, "output_tokens": 0, "speed": "standard"},
                    }},
                    {"type": "message_delta", "delta": {"stop_reason": "end_turn"},
                     "usage": {"output_tokens": 3}},
                    {"type": "message_stop"},
                ]
                sse = "".join(
                    f"event: {event['type']}\ndata: {json.dumps(event)}\n\n" for event in events
                ).encode("utf-8")
                stream.sendall(
                    b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n"
                    + f"Content-Length: {len(sse)}\r\nConnection: close\r\n\r\n".encode("ascii")
                    + sse
                )
            elif mode == "responses-service-tier":
                received = json.loads(body[:content_length])
                request_ok = (
                    headers.startswith(b"POST /v1/responses HTTP/1.1\r\n")
                    and received.get("service_tier") == "priority"
                )
                print(json.dumps({"request_ok": request_ok}), flush=True)
                message = {"id": "tier-message", "type": "message", "role": "assistant", "status": "completed", "content": [{"type": "output_text", "text": "hello"}]}
                events = [
                    {"type": "response.created", "response": {"id": "tier-response", "object": "response", "status": "in_progress", "service_tier": "priority"}},
                    {"type": "response.output_item.added", "output_index": 0, "item": {"id": "tier-message", "type": "message", "role": "assistant", "status": "in_progress", "content": []}},
                    {"type": "response.content_part.added", "item_id": "tier-message", "output_index": 0, "content_index": 0, "part": {"type": "output_text", "text": "", "annotations": []}},
                    {"type": "response.output_text.delta", "item_id": "tier-message", "output_index": 0, "content_index": 0, "delta": "hello"},
                    {"type": "response.output_text.done", "item_id": "tier-message", "output_index": 0, "content_index": 0, "text": "hello"},
                    {"type": "response.content_part.done", "item_id": "tier-message", "output_index": 0, "content_index": 0, "part": {"type": "output_text", "text": "hello", "annotations": []}},
                    {"type": "response.output_item.done", "output_index": 0, "item": message},
                    {"type": "response.completed", "response": {"id": "tier-response", "object": "response", "status": "completed", "output": [message], "service_tier": "default"}},
                ]
                for sequence, event in enumerate(events):
                    event["sequence_number"] = sequence
                sse = "".join(
                    f"event: {event['type']}\ndata: {json.dumps(event)}\n\n" for event in events
                ).encode("utf-8")
                stream.sendall(
                    b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n"
                    + f"Content-Length: {len(sse)}\r\nConnection: close\r\n\r\n".encode("ascii")
                    + sse
                )
                return
            else:
                if not headers.startswith(b"POST /v1/chat/completions HTTP/1.1\r\n"):
                    raise ValueError("unexpected request path")
                sse = (
                    b'data: {"id":"tail-response","model":"fixture-model",'
                    b'"choices":[{"index":0,"delta":{"content":"small-tail"},'
                    b'"finish_reason":null}]}\n\n'
                )
                stream.sendall(
                    b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n"
                    b"Transfer-Encoding: chunked\r\n\r\n"
                    + f"{len(sse):x}\r\n".encode("ascii") + sse + b"\r\n"
                )
                print(json.dumps({"flushed": True}), flush=True)
                sys.stdin.readline()
        if mode == "messages-speed":
            listener.settimeout(0.5)
            try:
                second, _ = listener.accept()
            except TimeoutError:
                requests = 1
            else:
                second.close()
                requests = 2
            print(json.dumps({"request_ok": request_ok, "requests": requests}), flush=True)


if __name__ == "__main__":
    main()
