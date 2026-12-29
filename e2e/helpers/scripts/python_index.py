"""A Python package index for `start_http_server --handler`.

Its arguments are a JSON file and a log. The file maps each index to its
packages, and those to the versions they have:

    {"public": {"demo": {"1.0": {"requires": ["other>=1"], "time": "2020-01-01"}}}}

Each index answers at `/<index>/simple/`, with wheels it makes up. One named
`private` needs the login `user:secret`. Each project page that is asked for goes
to the log as `<index> <package>`, with `denied` when the login is missing.
"""

import base64
import hashlib
import http.server
import io
import json
import sys
import zipfile

INDEXES, LOG = sys.argv[1:3]


def wheel(name, version, release):
    module = name.replace("-", "_")
    info = f"{module}-{version}.dist-info"
    lines = ["Metadata-Version: 2.1", f"Name: {name}", f"Version: {version}"]
    lines += [f"Requires-Python: {release['python']}"] if "python" in release else []
    lines += [f"Requires-Dist: {requirement}" for requirement in release.get("requires", [])]
    files = {
        f"{module}/__init__.py": "",
        f"{info}/METADATA": "\n".join(lines) + "\n",
        f"{info}/WHEEL": "Wheel-Version: 1.0\nGenerator: test\nRoot-Is-Purelib: true\nTag: py3-none-any\n",
    }
    record = f"{info}/RECORD"
    files[record] = "".join(f"{path},,\n" for path in [*files, record])
    data = io.BytesIO()
    with zipfile.ZipFile(data, "w") as archive:
        for path, text in files.items():
            archive.writestr(zipfile.ZipInfo(path), text)
    return f"{module}-{version}-py3-none-any.whl", data.getvalue(), files[f"{info}/METADATA"].encode()


class Handler(http.server.BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def send(self, status, data=b"", kind="application/octet-stream"):
        self.send_response(status)
        if status == 401:
            self.send_header("WWW-Authenticate", 'Basic realm="index"')
        self.send_header("Content-Type", kind)
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        if self.command != "HEAD":
            self.wfile.write(data)

    def do_HEAD(self):
        self.do_GET()

    def do_GET(self):
        with open(INDEXES) as file:
            indexes = json.load(file)
        index, _, path = self.path.strip("/").partition("/")
        kind, _, rest = path.partition("/")
        login = "Basic " + base64.b64encode(b"user:secret").decode()
        allowed = index != "private" or self.headers.get("Authorization") == login
        if kind == "simple":
            with open(LOG, "a") as log:
                log.write(f"{index} {rest}{'' if allowed else ' denied'}\n")
        if not allowed:
            return self.send(401)
        name, _, file = rest.partition("/")
        releases = indexes.get(index, {}).get(name)
        if releases is None:
            return self.send(404)
        wheels = {v: wheel(name, v, release) for v, release in releases.items()}
        if kind == "files":
            for filename, data, metadata in wheels.values():
                if file in (filename, f"{filename}.metadata"):
                    return self.send(200, data if file == filename else metadata)
            return self.send(404)
        files = [
            {
                "filename": filename,
                "url": f"/{index}/files/{name}/{filename}",
                "hashes": {"sha256": hashlib.sha256(data).hexdigest()},
                "core-metadata": {"sha256": hashlib.sha256(metadata).hexdigest()},
                "size": len(data),
                "upload-time": releases[version].get("time", "2020-01-01") + "T00:00:00Z",
                **({"requires-python": releases[version]["python"]} if "python" in releases[version] else {}),
            }
            for version, (filename, data, metadata) in wheels.items()
        ]
        page = {"meta": {"api-version": "1.1"}, "name": name, "versions": list(wheels), "files": files}
        self.send(200, json.dumps(page).encode(), "application/vnd.pypi.simple.v1+json")
