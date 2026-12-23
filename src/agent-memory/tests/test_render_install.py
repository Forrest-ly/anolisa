#!/usr/bin/env python3
"""Pin packaging/render-install.py to explicit UTF-8 reads and writes.

install.mk (install-core-files, install-systemd-user) and rpm.mk call the
renderer during `make install` and the RPM `%install` phase, both of which can
run under an ASCII (C/POSIX) locale.  The shipped sources contain non-ASCII
characters, so relying on the locale encoding aborts packaging with
UnicodeDecodeError on read and UnicodeEncodeError on write.
"""

from __future__ import annotations

import json
import os
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
RENDERER = ROOT / "packaging/render-install.py"
MCP_SOURCE = ROOT / "config/mcp-server.json"
SYSTEMD_SOURCE = ROOT / "packaging/systemd/anolisa-memory@.service.in"

# PYTHONUTF8=0 plus a C locale makes the child interpreter fall back to the
# ASCII locale encoding; PYTHONCOERCECLOCALE=0 stops PEP 538 coercion to
# C.UTF-8 from masking the regression.
ASCII_ENV = {
    "LC_ALL": "C",
    "LANG": "C",
    "PYTHONUTF8": "0",
    "PYTHONCOERCECLOCALE": "0",
}
UTF8_ENV = {
    "LC_ALL": "C.UTF-8",
    "LANG": "C.UTF-8",
    "PYTHONUTF8": "1",
}


class RenderInstallEncoding(unittest.TestCase):
    def setUp(self) -> None:
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.work = Path(self.tmp.name)

    def render(
        self,
        kind: str,
        source: Path,
        destination: Path,
        env: dict[str, str],
        bindir: str = "/usr/bin",
    ) -> subprocess.CompletedProcess[str]:
        child_env = dict(os.environ)
        child_env.pop("PYTHONIOENCODING", None)
        child_env.update(env)
        return subprocess.run(
            [
                sys.executable,
                str(RENDERER),
                kind,
                str(source),
                str(destination),
                bindir,
            ],
            capture_output=True,
            encoding="utf-8",
            errors="replace",
            env=child_env,
        )

    def assert_renders_identically(self, kind: str, source: Path) -> bytes:
        ascii_out = self.work / f"ascii-{kind}"
        utf8_out = self.work / f"utf8-{kind}"
        ascii_run = self.render(kind, source, ascii_out, ASCII_ENV)
        self.assertEqual(ascii_run.returncode, 0, ascii_run.stderr)
        utf8_run = self.render(kind, source, utf8_out, UTF8_ENV)
        self.assertEqual(utf8_run.returncode, 0, utf8_run.stderr)
        self.assertEqual(
            ascii_out.read_bytes(),
            utf8_out.read_bytes(),
            f"{kind} output differs between ASCII and UTF-8 locales",
        )
        rendered = ascii_out.read_bytes()
        self.assertIn("\u2014".encode(), rendered)
        return rendered

    def test_ascii_locale_renders_shipped_mcp_descriptor(self) -> None:
        rendered = self.assert_renders_identically("mcp", MCP_SOURCE)
        descriptor = json.loads(rendered.decode("utf-8"))
        self.assertEqual(descriptor["command"], "/usr/bin/agent-memory")
        self.assertEqual(
            descriptor["description"],
            json.loads(MCP_SOURCE.read_bytes().decode("utf-8"))["description"],
        )

    def test_ascii_locale_renders_shipped_systemd_unit(self) -> None:
        rendered = self.assert_renders_identically("systemd", SYSTEMD_SOURCE)
        unit = rendered.decode("utf-8")
        self.assertNotIn("{bindir}", unit)
        self.assertIn("ExecStart=/usr/bin/agent-memory serve", unit)

    def test_ascii_locale_writes_non_ascii_mcp_descriptor(self) -> None:
        source = self.work / "mcp-server.json"
        payload = {
            "name": "agent-memory",
            "description": "filesystem memory \u2014 \u8bb0\u5fc6\u670d\u52a1",
            "command": "/staged/agent-memory",
        }
        source.write_bytes(
            json.dumps(payload, ensure_ascii=False, indent=2).encode("utf-8")
        )
        destination = self.work / "agent-memory.json"
        result = self.render("mcp", source, destination, ASCII_ENV, "/opt/bin")
        self.assertEqual(result.returncode, 0, result.stderr)
        rendered = json.loads(destination.read_bytes().decode("utf-8"))
        self.assertEqual(rendered["description"], payload["description"])
        self.assertEqual(rendered["command"], "/opt/bin/agent-memory")

    def test_ascii_locale_writes_non_ascii_systemd_unit(self) -> None:
        source = self.work / "unit.service.in"
        source.write_bytes(
            "[Unit]\n# session log \u2014 \u4f1a\u8bdd\u65e5\u5fd7\n"
            "[Service]\nExecStart={bindir}/agent-memory serve\n".encode("utf-8")
        )
        destination = self.work / "unit.service"
        result = self.render("systemd", source, destination, ASCII_ENV, "/opt/bin")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(
            destination.read_bytes(),
            source.read_bytes().replace(b"{bindir}", b"/opt/bin"),
        )


if __name__ == "__main__":
    unittest.main()
