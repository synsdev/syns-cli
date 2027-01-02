#!/usr/bin/env python3
"""server.py <installer> <assets> [port]: answers on loopback as GitHub does for a release of syns.

<installer> is served as the release's install.sh, everything else from <assets> (assets.sh makes it), whatever the
version asked for. The first path segment says how: `ok`, `cut` (an archive stops half-way), `cut-installer` (so does
syns-installer.sh), `once-<id>` (the first request for each file gets 503). `/api` is what `syns upgrade` asks.
"""
import json, os, sys
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

installer, assets = sys.argv[1:3]
port = int(sys.argv[3]) if len(sys.argv) > 3 else 8000
here = f"http://127.0.0.1:{port}"
seen = set()


class Handler(BaseHTTPRequestHandler):
    def do_GET(self):
        mode, _, rest = self.path[1:].partition("/")
        name = os.path.basename(rest)
        if rest == "releases/latest":
            files = [{"name": n, "browser_download_url": f"{here}/ok/{n}"} for n in os.listdir(assets)]
            return self.answer(json.dumps({"tag_name": "v0.0.0", "prerelease": False, "assets": files}).encode())
        path = installer if name == "install.sh" else os.path.join(assets, name)
        if not os.path.isfile(path):
            return self.send_error(404)
        if mode.startswith("once-") and name != "install.sh" and self.path not in seen:
            seen.add(self.path)
            return self.send_error(503)
        with open(path, "rb") as f:
            body = f.read()
        cut = (mode == "cut" and name.endswith(".tar.gz")) or (mode == "cut-installer" and name == "syns-installer.sh")
        self.answer(body, len(body) // 2 if cut else len(body))

    def answer(self, body, sent=None):
        self.send_response(200)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body[:sent])

    def log_message(self, *args):
        pass


ThreadingHTTPServer(("127.0.0.1", port), Handler).serve_forever()
