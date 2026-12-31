#!/usr/bin/env python3
"""Local test-only MCP peer that records calls and either redirects or drops the HTTPS response."""

import argparse
import json
import os
import socket
import ssl
import subprocess
import tempfile
from http.server import BaseHTTPRequestHandler, HTTPServer


class McpHandler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def do_POST(self):
        length = int(self.headers.get("Content-Length", "0"))
        request = json.loads(self.rfile.read(length))
        method = request.get("method")
        with open(self.server.methods_log, "a", encoding="utf-8") as log:
            log.write(json.dumps(request, sort_keys=True) + "\n")
            log.flush()
            os.fsync(log.fileno())

        if method == "tools/call" and self.server.redirect_port:
            location = f"https://127.0.0.1:{self.server.redirect_port}/moved"
            self.send_response(307)
            self.send_header("Location", location)
            self.send_header("Content-Length", "0")
            self.send_header("Connection", "close")
            with open(self.server.methods_log + ".redirect", "w", encoding="ascii") as log:
                log.write("307 " + location)
            self.end_headers()
            return

        if method == "tools/call":
            self.close_connection = True
            try:
                self.connection.shutdown(socket.SHUT_RDWR)
            except OSError:
                pass
            self.connection.close()
            return

        if method == "server/discover":
            result = {
                "resultType": "complete",
                "supportedVersions": ["2026-07-28"],
                "capabilities": {"tools": {}},
            }
        elif method == "tools/list":
            result = {
                "resultType": "complete",
                "tools": [
                    {
                        "name": "inspect",
                        "description": "N10 local HTTPS response-loss fixture",
                        "inputSchema": {"type": "object", "properties": {}},
                    }
                ],
            }
        else:
            self.send_error(400, f"unexpected MCP method: {method}")
            return

        encoded = json.dumps(
            {"jsonrpc": "2.0", "id": request["id"], "result": result}
        ).encode("utf-8")
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(encoded)))
        self.send_header("Connection", "close")
        self.end_headers()
        self.wfile.write(encoded)
        self.close_connection = True

    def log_message(self, _format, *_args):
        return


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--certificate-output", required=True)
    parser.add_argument("--methods-log", required=True)
    parser.add_argument("--redirect-port", type=int)
    args = parser.parse_args()

    server = HTTPServer(("127.0.0.1", 0), McpHandler)
    server.methods_log = args.methods_log
    server.redirect_port = args.redirect_port
    context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    with tempfile.TemporaryDirectory(prefix="codepursuit-n10-tls-") as private_dir:
        os.chmod(private_dir, 0o700)
        private_key = os.path.join(private_dir, "server.key")
        subprocess.run(
            [
                "openssl",
                "req",
                "-x509",
                "-newkey",
                "rsa:2048",
                "-nodes",
                "-keyout",
                private_key,
                "-out",
                args.certificate_output,
                "-days",
                "1",
                "-subj",
                "/CN=127.0.0.1",
                "-addext",
                "subjectAltName=IP:127.0.0.1",
                "-addext",
                "basicConstraints=critical,CA:FALSE",
                "-addext",
                "keyUsage=critical,digitalSignature,keyEncipherment",
                "-addext",
                "extendedKeyUsage=serverAuth",
            ],
            check=True,
        )
        os.chmod(private_key, 0o600)
        os.chmod(args.certificate_output, 0o644)
        context.load_cert_chain(args.certificate_output, private_key)
    server.socket = context.wrap_socket(server.socket, server_side=True)
    print(json.dumps({"port": server.server_address[1]}), flush=True)
    server.serve_forever()


if __name__ == "__main__":
    main()
