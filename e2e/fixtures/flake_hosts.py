"""Stand in for the hosts of flake inputs behind an HTTPS proxy, without a network.

Usage: flake_hosts.py CERT KEY DIR. Writes the port to DIR/port. A request for
https://HOST/PATH gets the file DIR/www/HOST/PATH, without its query, or a redirect to
the URL in DIR/www/HOST/PATH.redirect, or 404. Git's smart HTTP protocol serves the
repository there. DIR/requests gets a line for each request, and DIR/headers all headers.
A connection that is not for a proxy adds the line "direct" to DIR/requests.
"""

import os
import socketserver
import ssl
import subprocess
import sys
from pathlib import Path
from urllib.parse import unquote

cert, key, folder = sys.argv[1], sys.argv[2], Path(sys.argv[3]).resolve()
context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
context.load_cert_chain(cert, key)


def head(stream):
    lines = []
    while (line := stream.readline().strip()) != b"":
        lines.append(line.decode())
    return lines


def log(name, line):
    with open(folder / name, "a") as file:
        file.write(line + "\n")


def upload_pack(repo, body):
    command = ["git", "-c", "uploadpack.allowAnySHA1InWant=true", "upload-pack", "--stateless-rpc"]
    if body is None:
        command.append("--advertise-refs")
    env = {**os.environ, "GIT_PROTOCOL": "version=2", "GIT_CONFIG_GLOBAL": "/dev/null"}
    return subprocess.run([*command, str(repo)], input=body or b"", env=env, stdout=-1).stdout


def answer(host, target, body):
    path = unquote(target.partition("?")[0])
    file = folder / "www" / host / path.lstrip("/")
    moved = file.with_name(file.name + ".redirect")
    if moved.is_file():
        return "302 Found", moved.read_text().strip(), b""
    if path.endswith("/info/refs"):
        refs = b"001e# service=git-upload-pack\n0000" + upload_pack(file.parent.parent, None)
        return "200 OK", None, refs
    if path.endswith("/git-upload-pack"):
        return "200 OK", None, upload_pack(file.parent, body)
    if file.is_file():
        return "200 OK", None, file.read_bytes()
    return "404 Not Found", None, b""


class Proxy(socketserver.BaseRequestHandler):
    def handle(self):
        if self.request.recv(1, 2) != b"C":  # MSG_PEEK
            log("requests", "direct")
            return
        # Unbuffered, so nothing of the TLS handshake is read here.
        host = head(self.request.makefile("rb", buffering=0))[0].split()[1].split(":")[0]
        self.request.sendall(b"HTTP/1.1 200 Connected\r\n\r\n")
        with context.wrap_socket(self.request, server_side=True) as tls:
            stream = tls.makefile("rb")
            while lines := head(stream):
                method, target, _ = lines[0].split()
                log("requests", f"{method} https://{host}{target}")
                log("headers", "\n".join(lines[1:]))
                fields = dict(line.lower().split(": ", 1) for line in lines[1:])
                body = stream.read(int(fields.get("content-length", 0)))
                status, location, reply = answer(host, target, body)
                extra = f"Location: {location}\r\n" if location else ""
                extra += f"Content-Length: {len(reply)}\r\n"
                tls.sendall(f"HTTP/1.1 {status}\r\n{extra}\r\n".encode() + reply)


class Server(socketserver.ThreadingTCPServer):
    daemon_threads = True

    def handle_error(self, request, client_address):
        pass


with Server(("127.0.0.1", 0), Proxy) as server:
    (folder / "port.new").write_text(str(server.server_address[1]))
    (folder / "port.new").rename(folder / "port")
    server.serve_forever()
