"""A mutable package index with real wheels, for frozen-install regressions."""
import base64
import hashlib
import io
import json
import pathlib
import sys
import tarfile
import zipfile
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

root = pathlib.Path(sys.argv[1])
root.mkdir(exist_ok=True)


python_requirements = {}


def wheel(name, version, requires=(), script=False, data_script=False, command='lock-cli', output=None, requires_python='>=3.10', tag='py3-none-any'):
    module = name.replace('-', '_')
    python_requirements[module] = requires_python
    dist = f'{module}-{version}.dist-info'
    files = {
        f'{dist}/METADATA': f'Metadata-Version: 2.1\nName: {name}\nVersion: {version}\nRequires-Python: {requires_python}\n'
        + ('Provides-Extra: feature\n' if script else '')
        + ''.join(f'Requires-Dist: {req}\n' for req in requires),
        f'{dist}/WHEEL': 'Wheel-Version: 1.0\nGenerator: mise-test\nRoot-Is-Purelib: true\nTag: ' + tag + '\n',
    }
    if script:
        files[f'{module}.py'] = (f"def main():\n    print({output!r})\n" if output else "import importlib.metadata\ndef main():\n    print('dependency=' + importlib.metadata.version('mise-lock-dep'))\n    try:\n        print('extra=' + importlib.metadata.version('mise-lock-extra'))\n    except importlib.metadata.PackageNotFoundError:\n        pass\n")
        files[f'{dist}/entry_points.txt'] = f'[console_scripts]\n{command} = {module}:main\n'
    if data_script:
        files[f'{module}-{version}.data/scripts/{command}'] = f'#!/bin/sh\necho {output}\n'
    record = ''.join(
        f'{path},sha256={base64.urlsafe_b64encode(hashlib.sha256(text.encode()).digest()).decode().rstrip("=")},{len(text.encode())}\n'
        for path, text in files.items()
    )
    files[f'{dist}/RECORD'] = record + f'{dist}/RECORD,,\n'
    archive = io.BytesIO()
    with zipfile.ZipFile(archive, 'w') as z:
        for path, text in files.items():
            info = zipfile.ZipInfo(path)
            if '.data/scripts/' in path:
                info.external_attr = 0o755 << 16
            z.writestr(info, text)
    filename = f'{module}-{version}-{tag}.whl'
    return filename, archive.getvalue()


def sdist(name, version, build_requires=()):
    module = name.replace('-', '_')
    python_requirements[module] = '>=3.10'
    root_name = f'{module}-{version}'
    backend = f'''import pathlib
import zipfile

def build_wheel(wheel_directory, config_settings=None, metadata_directory=None):
    filename = "{module}-{version}-py3-none-any.whl"
    dist = "{module}-{version}.dist-info"
    files = {{
        "{module}.py": "def main():\\n    print('source-built')\\n",
        f"{{dist}}/METADATA": "Metadata-Version: 2.1\\nName: {name}\\nVersion: {version}\\nRequires-Python: >=3.10\\n",
        f"{{dist}}/WHEEL": "Wheel-Version: 1.0\\nGenerator: mise-test\\nRoot-Is-Purelib: true\\nTag: py3-none-any\\n",
        f"{{dist}}/entry_points.txt": "[console_scripts]\\nsource-cli = {module}:main\\n",
    }}
    files[f"{{dist}}/RECORD"] = "".join(f"{{path}},,\\n" for path in files) + f"{{dist}}/RECORD,,\\n"
    target = pathlib.Path(wheel_directory, filename)
    with zipfile.ZipFile(target, "w") as archive:
        for path, text in files.items():
            archive.writestr(path, text)
    return filename
'''
    files = {
        'pyproject.toml': f'[build-system]\nrequires = {json.dumps(list(build_requires))}\nbuild-backend = "backend"\nbackend-path = ["."]\n',
        'backend.py': backend,
        'PKG-INFO': f'Metadata-Version: 2.1\nName: {name}\nVersion: {version}\nRequires-Python: >=3.10\n',
    }
    archive = io.BytesIO()
    with tarfile.open(fileobj=archive, mode='w:gz') as tar:
        for path, text in files.items():
            data = text.encode()
            info = tarfile.TarInfo(f'{root_name}/{path}')
            info.size = len(data)
            tar.addfile(info, io.BytesIO(data))
    return f'{root_name}.tar.gz', archive.getvalue()


wheels = dict([
    wheel('mise-lock-cli', '1.0.0', ['mise-lock-dep>=1,<3', 'mise-lock-marker==1.0.0; python_version < \"3.12\"', 'mise-lock-extra==1.0.0; extra == \"feature\"'], script=True),
    wheel('mise-lock-dep', '1.0.0'),
    wheel('mise-lock-dep', '2.0.0'),
    wheel('mise-lock-marker', '1.0.0'),
    wheel('mise-lock-extra', '1.0.0'),
    wheel('mise-lock-strict', '1.0.0', requires_python='>=3.12'),
    wheel('mise-exposed', '1.0.0', script=True, command='exposed-cli', output='exposed'),
    wheel('mise-prerelease', '1.0.0rc1'),
    wheel('mise-data-cli', '1.0.0', data_script=True, command='data-cli', output='data-script'),
    wheel('mise-exposed', '0.9.0', script=True, command='exposed-cli', output='exposed-0.9'),
    sdist('mise-source-cli', '1.0.0'),
    # A dependency with a wheel, but for a platform no test runs on.
    wheel('mise-native-cli', '1.0.0', ['mise-native-dep==1.0.0'], script=True, command='native-cli', output='native'),
    wheel('mise-native-dep', '1.0.0', tag='cp310-cp310-win32'),
    sdist('mise-native-dep', '1.0.0', build_requires=['mise-lock-dep']),
])
# `/other/` serves its own copies under the same names, to show which index an
# install took them from.
other_wheels = dict([
    wheel('mise-exposed', version, script=True, command='exposed-cli', output='other')
    for version in ('0.9.0', '1.0.0')
])


class Handler(BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def do_HEAD(self):
        self.do_GET()

    def do_GET(self):
        path = self.path.split('?')[0]
        # Everything under `/auth/` needs tester:s3cret.
        if path.startswith('/auth/'):
            expected = 'Basic ' + base64.b64encode(b'tester:s3cret').decode()
            if self.headers.get('Authorization') != expected:
                self.send_response(401)
                self.end_headers()
                return
            path = path[len('/auth'):]
        if path.startswith('/pypi/') and path.endswith('/json'):
            package = path.strip('/').split('/')[1].replace('-', '_')
            requires_python = python_requirements.get(package, '>=3.10')
            prereleases = [
                name.split('-')[1]
                for name in wheels
                if name.startswith(package + '-') and name.endswith('.whl') and 'rc' in name.split('-')[1]
            ]
            releases = {version: [{}] for version in prereleases} or {'1.0.0': [{}]}
            body = json.dumps({'info': {'requires_python': requires_python}, 'releases': releases}).encode()
            content_type = 'application/json'
        elif path.startswith('/other/simple/'):
            package = path.strip('/').split('/')[-1].replace('-', '_')
            body = ''.join(
                f'<a href="/other/files/{name}#sha256={hashlib.sha256(data).hexdigest()}">{name}</a>\n'
                for name, data in other_wheels.items()
                if name.startswith(package + '-')
            ).encode()
            content_type = 'text/html'
        elif path.startswith('/other/files/') and path.split('/')[-1] in other_wheels:
            body = other_wheels[path.split('/')[-1]]
            content_type = 'application/octet-stream'
        elif path.startswith('/simple/') or path.startswith('/private/simple/'):
            package = path.strip('/').split('/')[-1].replace('-', '_')
            # A registry that hosts only its own package and 404s for the rest.
            private = path.startswith('/private/')
            hosted = ['mise_lock_cli'] + (['mise_lock_dep'] if (root / 'private-dep').exists() else []) + (['mise_lock_extra'] if (root / 'private-extra').exists() else [])
            if private and package not in hosted:
                self.send_error(404)
                return
            requires_python = python_requirements.get(package, '>=3.10').replace('<', '&lt;').replace('>', '&gt;')
            body = ''.join(
                f'<a href="/files/{name}#sha256={hashlib.sha256(data).hexdigest()}" data-requires-python="{requires_python}">{name}</a>\n'
                for name, data in wheels.items()
                if name.startswith(package + '-') and ('-2.0.0-' not in name or ((root / 'publish').exists() and not private))
            ).encode()
            content_type = 'text/html'
        elif path.startswith('/files/') and path.split('/')[-1] in wheels:
            body = wheels[path.split('/')[-1]]
            if (root / 'corrupt').exists():
                archive = io.BytesIO()
                with zipfile.ZipFile(io.BytesIO(body)) as original, zipfile.ZipFile(archive, 'w') as changed:
                    for name in original.namelist():
                        data = original.read(name)
                        if name.endswith('/METADATA'):
                            data += b'\nModified artifact\n'
                        changed.writestr(name, data)
                body = archive.getvalue()
            content_type = 'application/octet-stream'
        else:
            self.send_error(404)
            return
        self.send_response(200)
        self.send_header('Content-Type', content_type)
        self.send_header('Content-Length', str(len(body)))
        self.end_headers()
        if self.command != "HEAD":
            self.wfile.write(body)


server = ThreadingHTTPServer(('127.0.0.1', 0), Handler)
(root / 'port').write_text(str(server.server_address[1]))
server.serve_forever()
