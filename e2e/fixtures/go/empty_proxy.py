"""Serves the module proxy in a directory: empty_proxy.py DIR LOG PORT_FILE.

For a module it does not have, it lists no versions rather than failing, which is
what Go makes of a repository without a major version when it asks that
repository itself. LOG gets the path of each module whose versions are listed.
"""

import functools
import http.server
import os
import sys

directory, log, port_file = sys.argv[1:]
LIST = "/@v/list"


class Handler(http.server.SimpleHTTPRequestHandler):
    def do_GET(self):
        if self.path.endswith(LIST):
            with open(log, "a") as file:
                file.write(self.path[1 : -len(LIST)] + "\n")
            if not os.path.exists(self.translate_path(self.path)):
                self.send_response(200)
                self.send_header("Content-Length", "0")
                self.end_headers()
                return
        super().do_GET()

    def log_message(self, *args):
        pass


handler = functools.partial(Handler, directory=directory)
server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), handler)
with open(port_file + ".new", "w") as file:
    file.write(str(server.server_port))
os.rename(port_file + ".new", port_file)
server.serve_forever()
