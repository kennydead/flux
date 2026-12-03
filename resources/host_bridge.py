"""
Host bridge — runs natively on the host (not in Docker).
Listens on localhost:8092 and opens a terminal in a Vibe code workspace folder.

(2026-12-03, S6: the unused /open-discuss — a planning terminal with the farm's shared Claude home
mounted read-write — is gone. Flux AI ships this file but runs its own bridge, src-tauri lib.rs.)
"""
import json
import os
import platform
import re
import subprocess
from http.server import BaseHTTPRequestHandler, HTTPServer

PORT = 8092
PROJECT_DIR = os.path.dirname(os.path.abspath(__file__))
SYSTEM = platform.system()

try:
    with open("/proc/version") as f:
        IS_WSL = "microsoft" in f.read().lower()
except OSError:
    IS_WSL = False


def _to_native_path(path: str) -> str:
    """Convert a Linux/Git-Bash style path to the native OS path.

    The backend sends host_workdir derived from COMPOSE_PROJECT_DIR. When
    Docker is run from Git Bash or MSYS on Windows, ${PWD} produces
    /c/Users/... style paths. Convert those to C:\\Users\\... for Windows
    or /mnt/c/Users/... for WSL before passing to the OS.
    """
    # /c/Users/... → platform-specific form
    m = re.match(r'^/([a-zA-Z])(/.*)$', path)
    if m:
        drive, rest = m.group(1), m.group(2)
        if SYSTEM == "Windows":
            return f"{drive.upper()}:{rest.replace('/', chr(92))}"
        if IS_WSL:
            return f"/mnt/{drive.lower()}{rest}"
    return path


def _open_folder_in_terminal(path: str) -> None:
    path = _to_native_path(path)

    if SYSTEM == "Darwin":
        subprocess.Popen(["open", "-a", "Terminal", path])

    elif IS_WSL:
        try:
            subprocess.Popen(["wt.exe", "-w", "0", "nt", "--", "bash", "-c", f"cd '{path}'; exec bash"])
        except FileNotFoundError:
            subprocess.Popen(["cmd.exe", "/c", f'start "Project Terminal" bash -c "cd \'{path}\'; exec bash"'])

    elif SYSTEM == "Windows":
        # start's /d switch sets the working dir — nesting a quoted cd inside
        # cmd /k breaks cmd.exe's quote parsing
        subprocess.Popen(f'start "Project Terminal" /d "{path}" cmd', shell=True)


class Handler(BaseHTTPRequestHandler):
    def _cors(self):
        self.send_header("Access-Control-Allow-Origin", "*")
        self.send_header("Access-Control-Allow-Methods", "POST, OPTIONS")
        self.send_header("Access-Control-Allow-Headers", "Content-Type")

    def do_OPTIONS(self):
        self.send_response(204)
        self._cors()
        self.end_headers()

    def do_POST(self):
        length = int(self.headers.get("Content-Length", 0))
        body = {}
        if length:
            try:
                body = json.loads(self.rfile.read(length))
            except Exception:
                pass

        if self.path == "/open-terminal":
            path = body.get("path", "")
            if path:
                _open_folder_in_terminal(path)
            self.send_response(200)
            self._cors()
            self.send_header("Content-Type", "application/json")
            self.end_headers()
            self.wfile.write(b'{"ok":true}')

        else:
            self.send_response(404)
            self._cors()
            self.end_headers()

    def log_message(self, *_):
        pass


if __name__ == "__main__":
    print(f"Host bridge listening on http://localhost:{PORT} ({SYSTEM}{'[WSL]' if IS_WSL else ''})")
    HTTPServer(("127.0.0.1", PORT), Handler).serve_forever()
