"""A proxy that accepts a CONNECT and breaks the connection at once.

    python3 breaking_proxy.py DIR

It writes its port to DIR/port and a line per CONNECT to DIR/requests. It ends
the stream before it resets the connection: a client that then writes gets a
broken pipe, not a connection reset.
"""

import socket
import struct
import sys
from pathlib import Path

root = Path(sys.argv[1])
server = socket.create_server(("127.0.0.1", 0))
(root / "port.tmp").write_text(str(server.getsockname()[1]))
(root / "port.tmp").rename(root / "port")

while True:
    client, _ = server.accept()
    with client:
        request = b""
        while b"\r\n\r\n" not in request:
            chunk = client.recv(4096)
            if not chunk:
                break
            request += chunk
        with (root / "requests").open("a") as log:
            log.write(request.split(b"\r\n")[0].decode() + "\n")
        # Closing with a linger time of zero sends the reset.
        client.setsockopt(socket.SOL_SOCKET, socket.SO_LINGER, struct.pack("ii", 1, 0))
        client.sendall(b"HTTP/1.1 200 OK\r\n\r\n")
        client.shutdown(socket.SHUT_WR)
