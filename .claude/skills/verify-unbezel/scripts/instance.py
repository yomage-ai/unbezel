#!/usr/bin/env python3
"""Run a throwaway Unbezel desktop instance next to the user's own and collect evidence from it.

    instance.py start                 launch, or relaunch on the state a previous stop kept
        --grant <permission>          open a permission first, as the user would in the settings
        --approve <caller>            allow a CLI or MCP caller to act, likewise
    instance.py doctor                is this instance ours, alive and isolated?
    instance.py ctl <subcommand> ...  unbezel-cli ctl against it, saved as evidence
    instance.py shot <label>          capture its window, and nothing else on the screen
    instance.py stop [--keep-state]   end it; evidence always stays

State lives in target/verify/<name>/, evidence in target/verify/evidence/<name>/.
"""

import argparse
import datetime
import json
import os
import shutil
import struct
import subprocess
import sys
import time
import zlib
from pathlib import Path

REPO = Path(__file__).resolve().parents[4]
WINDOWS = os.name == "nt"
READY_TIMEOUT_S = 60

# Quiet on the LAN, away from the user's clipboard, and no windows besides the main one.
SAFE_CONFIG = {
    "auto_listen": False,
    "auto_sync_clipboard": False,
    "auto_check_updates": False,
    "allow_remote_update": False,
    "require_trusted_pairing": True,
    "minimize_to_tray": False,
    "otp_hud_sound": False,
    "table_drawer_mode": "off",
    "win_elevated_input": False,
}


# Must match PermissionPolicy. SSH is left out: it would reach the user's own hosts.
PERMISSIONS = ["screenshot", "input", "clipboard", "file_read", "file_write", "command_exec"]


class Instance:
    def __init__(self, name: str, profile: str):
        if not name.replace("-", "").isalnum():
            sys.exit("error: --name takes letters, digits and dashes")
        root = REPO / "target" / "verify"
        self.name = name
        self.home = root / name
        self.evidence = root / "evidence" / name
        self.pid_file = self.home / "verify.pid"
        suffix = ".exe" if WINDOWS else ""
        self.app = REPO / "target" / profile / f"unbezel-app{suffix}"
        self.cli = REPO / "target" / profile / f"unbezel-cli{suffix}"
        self.env = {**os.environ, "UNBEZEL_HOME": str(self.home)}

    def pid(self) -> int | None:
        """The process we started, or None once it is gone or its number was reused."""
        try:
            pid = int(self.pid_file.read_text())
        except (FileNotFoundError, ValueError):
            return None
        image = process_image(pid)
        return pid if image and same_file(image, self.app) else None

    def ctl(self, args: list[str]) -> subprocess.CompletedProcess:
        return subprocess.run(
            [str(self.cli), "ctl", *args],
            env=self.env,
            capture_output=True,
            text=True,
            encoding="utf-8",
            errors="replace",
            timeout=60,
        )

    def problems(self) -> list[str]:
        pid = self.pid()
        if pid is None:
            return ["not running (see app.log in the evidence folder)"]
        try:
            control = json.loads((self.home / "control.json").read_text(encoding="utf-8"))
        except (FileNotFoundError, json.JSONDecodeError):
            return ["no control.json yet"]
        if control["pid"] != pid:
            return [f"control.json belongs to pid {control['pid']}, not to ours ({pid})"]
        result = self.ctl(["status"])
        if result.returncode != 0:
            return [f"status failed: {result.stderr.strip()}"]
        status = json.loads(result.stdout)
        found = []
        if status["local_device"]["id"] != self.name:
            found.append(f"answers as {status['local_device']['id']}")
        for key in ("control_file", "inbox_dir"):
            if self.home not in Path(status[key]).parents:
                found.append(f"{key} is outside the isolated folder: {status[key]}")
        return found

    def start(self, grants: list[str], callers: list[str]) -> None:
        if self.pid() is not None:
            sys.exit("error: already running; use doctor, or stop it first")
        for binary in (self.app, self.cli):
            if not binary.is_file():
                sys.exit(f"error: {binary} is missing; run: cargo build -p unbezel-app -p unbezel-cli")
        self.home.mkdir(parents=True, exist_ok=True)
        self.evidence.mkdir(parents=True, exist_ok=True)
        config = self.home / "app-config.json"
        if config.exists():
            settings = json.loads(config.read_text(encoding="utf-8"))
        else:
            settings = {"device_id": self.name, **SAFE_CONFIG}
        # Only the user can open these, by hand in the window, so they are set before it runs.
        settings.setdefault("permission_policy", {}).update(dict.fromkeys(grants, True))
        settings["approved_callers"] = sorted({*settings.get("approved_callers", []), *callers})
        config.write_text(json.dumps(settings), encoding="utf-8")
        with (self.evidence / "app.log").open("ab") as log:
            app = subprocess.Popen(
                [str(self.app)], env=self.env, cwd=self.home, stdin=subprocess.DEVNULL,
                stdout=log, stderr=log,
            )
        self.pid_file.write_text(str(app.pid))
        deadline = time.monotonic() + READY_TIMEOUT_S
        while problems := self.problems():
            if app.poll() is not None:
                sys.exit(f"error: the app exited with {app.returncode}; see {self.evidence / 'app.log'}")
            if time.monotonic() > deadline:
                sys.exit(f"error: not ready after {READY_TIMEOUT_S}s: {'; '.join(problems)}")
            time.sleep(0.3)
        print(f"ready: {self.name} (pid {app.pid})\nevidence: {self.evidence}")

    def stop(self, keep_state: bool) -> None:
        pid = self.pid()
        if pid is not None:
            terminate(pid)
            deadline = time.monotonic() + 10
            while self.pid() is not None:
                if time.monotonic() > deadline:
                    sys.exit(f"error: pid {pid} is still running")
                time.sleep(0.1)
        if keep_state:
            self.pid_file.unlink(missing_ok=True)
        else:
            remove_tree(self.home)
        print(f"stopped; evidence kept in {self.evidence}")

    def record(self, label: str, suffix: str) -> Path:
        self.evidence.mkdir(parents=True, exist_ok=True)
        stamp = datetime.datetime.now().strftime("%H%M%S-%f")[:-3]
        return self.evidence / f"{stamp}-{label}{suffix}"


def same_file(a: str, b: Path) -> bool:
    return os.path.normcase(os.path.realpath(a)) == os.path.normcase(os.path.realpath(b))


def process_image(pid: int) -> str | None:
    if not WINDOWS:
        out = subprocess.run(["ps", "-o", "comm=", "-p", str(pid)], capture_output=True, text=True)
        return out.stdout.strip() or None
    import ctypes
    from ctypes import wintypes

    kernel32 = ctypes.WinDLL("kernel32", use_last_error=True)
    kernel32.OpenProcess.restype = wintypes.HANDLE
    query_limited_information = 0x1000
    handle = kernel32.OpenProcess(query_limited_information, False, pid)
    if not handle:
        return None
    handle = wintypes.HANDLE(handle)
    try:
        code = wintypes.DWORD()
        still_active = 259
        if not kernel32.GetExitCodeProcess(handle, ctypes.byref(code)) or code.value != still_active:
            return None
        size = wintypes.DWORD(32768)
        path = ctypes.create_unicode_buffer(size.value)
        ok = kernel32.QueryFullProcessImageNameW(handle, 0, path, ctypes.byref(size))
        return path.value if ok else None
    finally:
        kernel32.CloseHandle(handle)


def remove_tree(path: Path) -> None:
    """Windows keeps a dead process's files busy for a moment after it is gone."""
    deadline = time.monotonic() + 10
    while path.exists():
        try:
            shutil.rmtree(path)
        except OSError:
            if time.monotonic() > deadline:
                raise
            time.sleep(0.2)


def terminate(pid: int) -> None:
    import signal

    os.kill(pid, signal.SIGTERM)


def capture_window(pid: int, out: Path) -> tuple[int, int]:
    """Asks the window to draw itself, so whatever covers it on the desktop is never captured."""
    if not WINDOWS:
        sys.exit("error: shot works on Windows only; capture the window by hand on this platform")
    import ctypes
    from ctypes import wintypes

    user32, gdi32 = ctypes.WinDLL("user32"), ctypes.WinDLL("gdi32")
    for fn in (user32.GetDC, gdi32.CreateCompatibleDC, gdi32.CreateCompatibleBitmap, gdi32.SelectObject):
        fn.restype = ctypes.c_void_p
    user32.SetProcessDpiAwarenessContext(ctypes.c_void_p(-4))

    windows = []

    @ctypes.WINFUNCTYPE(wintypes.BOOL, wintypes.HWND, wintypes.LPARAM)
    def visit(hwnd, _):
        owner, rect = wintypes.DWORD(), wintypes.RECT()
        user32.GetWindowThreadProcessId(wintypes.HWND(hwnd), ctypes.byref(owner))
        if owner.value == pid and user32.IsWindowVisible(wintypes.HWND(hwnd)):
            user32.GetWindowRect(wintypes.HWND(hwnd), ctypes.byref(rect))
            windows.append((rect.right - rect.left, rect.bottom - rect.top, hwnd))
        return True

    user32.EnumWindows(visit, 0)
    width, height, hwnd = max(windows, key=lambda w: w[0] * w[1], default=(0, 0, None))
    if width * height == 0:
        sys.exit("error: the instance has no visible window")

    screen = ctypes.c_void_p(user32.GetDC(None))
    memory = ctypes.c_void_p(gdi32.CreateCompatibleDC(screen))
    bitmap = ctypes.c_void_p(gdi32.CreateCompatibleBitmap(screen, width, height))
    gdi32.SelectObject(memory, bitmap)
    render_full_content = 2
    drawn = user32.PrintWindow(wintypes.HWND(hwnd), memory, render_full_content)
    header = ctypes.create_string_buffer(struct.pack("<IiiHHIIiiII", 40, width, -height, 1, 32, 0, 0, 0, 0, 0, 0))
    pixels = ctypes.create_string_buffer(width * height * 4)
    rows = gdi32.GetDIBits(memory, bitmap, 0, height, pixels, header, 0)
    gdi32.DeleteDC(memory)
    gdi32.DeleteObject(bitmap)
    user32.ReleaseDC(None, screen)
    if not drawn or rows != height:
        sys.exit("error: the window could not be captured")

    rgb = bytearray(width * height * 3)
    rgb[0::3], rgb[1::3], rgb[2::3] = pixels.raw[2::4], pixels.raw[1::4], pixels.raw[0::4]
    if len(set(rgb[:: max(1, len(rgb) // 5000)])) < 4:
        sys.exit("error: the capture is blank; is the window minimised?")
    stride = width * 3
    raw = b"".join(b"\0" + rgb[y * stride : (y + 1) * stride] for y in range(height))

    def chunk(kind: bytes, data: bytes) -> bytes:
        return struct.pack(">I", len(data)) + kind + data + struct.pack(">I", zlib.crc32(kind + data))

    ihdr = struct.pack(">IIBBBBB", width, height, 8, 2, 0, 0, 0)
    out.write_bytes(
        b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", ihdr) + chunk(b"IDAT", zlib.compress(raw)) + chunk(b"IEND", b"")
    )
    return width, height


def main() -> None:
    for stream in (sys.stdout, sys.stderr):
        stream.reconfigure(encoding="utf-8")
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--name", default="verify", help="also the instance's device name")
    parser.add_argument("--profile", default="debug", choices=["debug", "release"])
    commands = parser.add_subparsers(dest="command", required=True)
    start = commands.add_parser("start")
    start.add_argument("--grant", action="append", default=[], choices=PERMISSIONS)
    start.add_argument("--approve", action="append", default=[], metavar="CALLER")
    commands.add_parser("doctor")
    commands.add_parser("ctl").add_argument("args", nargs=argparse.REMAINDER)
    commands.add_parser("shot").add_argument("label")
    commands.add_parser("stop").add_argument("--keep-state", action="store_true")
    args = parser.parse_args()
    instance = Instance(args.name, args.profile)

    if args.command == "start":
        instance.start(args.grant, args.approve)
    elif args.command == "stop":
        instance.stop(args.keep_state)
    elif problems := instance.problems():
        sys.exit("unhealthy: " + "; ".join(problems))
    elif args.command == "doctor":
        print(f"healthy: {instance.name} (pid {instance.pid()}), state in {instance.home}")
    elif args.command == "shot":
        out = instance.record(args.label, ".png")
        width, height = capture_window(instance.pid(), out)
        print(f"{out} ({width}x{height})")
    else:
        result = instance.ctl(args.args)
        out = instance.record("-".join(["ctl", *args.args[:1]]), ".txt")
        out.write_text(
            f"$ unbezel-cli ctl {subprocess.list2cmdline(args.args)}\nexit {result.returncode}\n"
            f"--- stdout\n{result.stdout}--- stderr\n{result.stderr}",
            encoding="utf-8",
        )
        sys.stdout.write(result.stdout)
        sys.stderr.write(result.stderr)
        sys.exit(result.returncode)


if __name__ == "__main__":
    main()
