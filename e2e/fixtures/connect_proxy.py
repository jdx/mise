"""An HTTP proxy that forwards CONNECT requests.

Usage: connect_proxy.py DIR. Writes the port to DIR/port. Each request adds its host
and the user of its credentials to DIR/requests. A host in DIR/refused gets a 403.
"""

import base64
import select
import socket
import socketserver
import sys
from pathlib import Path

folder = Path(sys.argv[1])


class Proxy(socketserver.BaseRequestHandler):
    def handle(self):
        # Unbuffered, so nothing of the TLS handshake is read here.
        stream = self.request.makefile("rb", buffering=0)
        target = stream.readline().split()[1].decode()
        user = "-"
        while (line := stream.readline().strip()) != b"":
            name, _, value = line.decode().partition(": ")
            if name.lower() == "proxy-authorization":
                user = base64.b64decode(value.split()[1]).decode().split(":")[0]
        host, port = target.rsplit(":", 1)
        with open(folder / "requests", "a") as requests:
            requests.write(f"{host} {user}\n")
        if host in (folder / "refused").read_text().split():
            self.request.sendall(b"HTTP/1.1 403 Forbidden\r\n\r\n")
            return
        with socket.create_connection((host, int(port)), 30) as server:
            self.request.sendall(b"HTTP/1.1 200 Connected\r\n\r\n")
            other = {self.request: server, server: self.request}
            while True:
                for ready in select.select(list(other), [], [])[0]:
                    data = ready.recv(65536)
                    if not data:
                        return
                    other[ready].sendall(data)


class Server(socketserver.ThreadingTCPServer):
    daemon_threads = True

    def handle_error(self, request, client_address):
        pass


with Server(("127.0.0.1", 0), Proxy) as server:
    (folder / "port.new").write_text(str(server.server_address[1]))
    (folder / "port.new").rename(folder / "port")
    server.serve_forever()
