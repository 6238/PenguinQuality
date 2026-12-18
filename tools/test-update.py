"""Windows smoke test. Pass folders with release binaries A and B, in increasing order."""
import hashlib
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

APP = "penguin-quality.exe"
SIM = "pq-matchsim.exe"
SUMS = "SHA256SUMS.txt"


def version(folder):
    return subprocess.check_output([folder / APP, "--version"], text=True).split()[-1]


def digest(data):
    return hashlib.sha256(data).hexdigest()


class Mock(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def do_GET(self):
        data = self.server.assets.get(self.path)
        if data is None:
            self.send_error(404)
            return
        self.send_response(200)
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)


def exercise(root, old, new, broken):
    home = root / "PenguinQuality"
    install = home / "bin"
    install.mkdir(parents=True)
    (home / "settings.json").write_text(json.dumps(dict(
        robot_host="127.0.0.1", photon_hosts=["127.0.0.1"], cloud_off=True,
        ds_directory=str(root / "ds"))))
    assets = {}
    for name in (APP, SIM):
        shutil.copyfile(old / name, install / name)
        assets["/" + name] = (new / name).read_bytes()
    if broken:
        assets["/" + APP] = b"invalid Windows executable"
    assets["/" + SUMS] = "".join(
        f"{digest(data)}  {path[1:]}\n" for path, data in assets.items()).encode()
    target = version(new)
    with ThreadingHTTPServer(("127.0.0.1", 0), Mock) as server:
        url = f"http://127.0.0.1:{server.server_port}"
        assets["/releases/latest"] = json.dumps(dict(tag_name="v" + target, assets=[
            dict(name=path[1:], browser_download_url=url + path) for path in assets])).encode()
        server.assets = assets
        threading.Thread(target=server.serve_forever, daemon=True).start()
        env = dict(os.environ, LOCALAPPDATA=str(root), PENGUIN_QUALITY_HOME=str(home),
                   PENGUIN_QUALITY_UPDATE_URL=url + "/releases", PENGUIN_QUALITY_NO_UPDATE="0",
                   PENGUIN_QUALITY_SANDBOX="0")
        env.pop("PENGUIN_QUALITY_UPDATE_TRIAL", None)
        updates = home / "updates"
        try:
            process = subprocess.Popen([install / APP], env=env, cwd=install)
            assert process.wait(timeout=420) == 0
            state = json.loads((updates / "state.json").read_text())
            assert state["staged"] is None and (target in state["bad"]) == broken
            assert version(install) == version(old if broken else new)
            for name in (APP, SIM):
                assert (updates / "previous" / name).read_bytes() == (old / name).read_bytes()
                assert (install / name).read_bytes() == ((old if broken else new) / name).read_bytes()
            time.sleep(3)
            assert subprocess.call(["powershell.exe", "-NoProfile", "-Command",
                "if (!(Get-Process penguin-quality -ErrorAction Ignore | Where-Object "
                "{ $_.Path -eq $env:TEST_EXE })) { exit 1 }"],
                env=dict(env, TEST_EXE=str(install / APP))) == 0
        finally:
            server.shutdown()
            subprocess.run(["powershell.exe", "-NoProfile", "-Command",
                "Get-Process penguin-quality -ErrorAction Ignore | Where-Object "
                "{ $_.Path -eq $env:TEST_EXE } | Stop-Process -Force -PassThru | Wait-Process"],
                env=dict(env, TEST_EXE=str(install / APP)))


if __name__ == "__main__":
    from concurrent.futures import ThreadPoolExecutor
    old, new = (Path(arg).resolve() for arg in sys.argv[1:])
    if version(old) == version(new):
        raise ValueError("Provide two distinct builds")
    with tempfile.TemporaryDirectory() as temp, ThreadPoolExecutor(2) as pool:
        cases = [(name, pool.submit(exercise, Path(temp) / name, old, new, broken))
                 for name, broken in [("upgrade", False), ("rollback", True)]]
        for name, case in cases:
            case.result()
            print(name, "PASS")
