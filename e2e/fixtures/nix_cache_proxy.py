"""Stand in for the binary cache behind an HTTPS proxy, without a network.

Usage: nix_cache_proxy.py CERT KEY DIR. Writes the port to DIR/port. Each
request gets the status in DIR/status, or a page that is no narinfo for 200.
A file in DIR/files with the name of the last part of the path is served instead,
and one that zstd compressed says so, as the lists of files in the real cache do.
A file with the whole path goes first. DIR/files/NAME.redirect has the URL that NAME
redirects to.
If DIR/fail-once exists, the next request for a list of files removes it and gets 503.
If DIR/pace exists, it has the seconds to wait before each 4 KiB of an answer. DIR/files/NAME.pace
is the same for that file only.
Every requested path is added to DIR/requests. The port in DIR/silent-port never
answers. Linux doesn't complete a connection to it, as if the network dropped the
packets. macOS does.
"""

import socket
import socketserver
import ssl
import sys
import time
from pathlib import Path

cert, key, folder = sys.argv[1], sys.argv[2], Path(sys.argv[3])
context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
context.load_cert_chain(cert, key)


def head(stream):
    lines = []
    while (line := stream.readline().strip()) != b"":
        lines.append(line)
    return lines


class Proxy(socketserver.BaseRequestHandler):
    def handle(self):
        # Unbuffered, so nothing of the TLS handshake is read here.
        head(self.request.makefile("rb", buffering=0))
        self.request.sendall(b"HTTP/1.1 200 Connected\r\n\r\n")
        with context.wrap_socket(self.request, server_side=True) as tls:
            stream = tls.makefile("rb")
            while lines := head(stream):
                with open(folder / "requests", "a") as requests:
                    requests.write(lines[0].decode() + "\n")
                status = (folder / "status").read_text().strip()
                body = b"<html>Log in to this network</html>"
                for line in lines:
                    if line.lower().startswith(b"content-length:"):
                        stream.read(int(line.split(b":")[1]))
                path = lines[0].split()[1].decode()
                file = folder / "files" / path.lstrip("/")
                if not file.is_file():
                    file = folder / "files" / path.split("/")[-1]
                if file.is_file():
                    status, body = "200", file.read_bytes()
                hop = file.with_name(file.name + ".redirect")
                if hop.is_file():
                    target = hop.read_text().strip()
                    answer = f"HTTP/1.1 302 X\r\nLocation: {target}\r\nContent-Length: 0\r\n\r\n"
                    tls.sendall(answer.encode())
                    continue
                once = folder / "fail-once"
                if b".ls " in lines[0] and once.exists():
                    once.unlink()
                    status, body = "503", b""
                headers = f"HTTP/1.1 {status} X\r\nContent-Length: {len(body)}\r\n"
                if body.startswith(b"\x28\xb5\x2f\xfd"):
                    headers += "Content-Encoding: zstd\r\n"
                answer = f"{headers}\r\n".encode() + body
                pace = file.with_name(file.name + ".pace")
                if not pace.exists():
                    pace = folder / "pace"
                if not pace.exists():
                    tls.sendall(answer)
                    continue
                for start in range(0, len(answer), 4096):
                    time.sleep(float(pace.read_text()))
                    tls.sendall(answer[start : start + 4096])


class Server(socketserver.ThreadingTCPServer):
    daemon_threads = True

    def handle_error(self, request, client_address):
        pass


silent = socket.create_server(("127.0.0.1", 0), backlog=0)
# These fill its queue. Linux ignores further ones. macOS connects them, too.
waiting = [socket.socket() for _ in range(3)]
for connection in waiting:
    connection.setblocking(False)
    connection.connect_ex(silent.getsockname())
(folder / "silent-port").write_text(str(silent.getsockname()[1]))
with Server(("127.0.0.1", 0), Proxy) as server:
    (folder / "port.new").write_text(str(server.server_address[1]))
    (folder / "port.new").rename(folder / "port")
    server.serve_forever()
