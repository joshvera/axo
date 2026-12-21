"""Exercise the installer against synthetic IPA metadata and device inventories."""
import json
import os
import plistlib
import subprocess
import tempfile
import unittest
import zipfile
from pathlib import Path
from unittest.mock import patch

import install_mobile


class MobileIdentityTests(unittest.TestCase):
    def check_inventory(self, phone: str, *, watch: str = "", wrong: str = "") -> int:
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            watch = watch or phone + ".watch"
            config = {"version": "0.131", "builds": {"mac": 399, "phone": 106, "axod": 143},
                      "apple": {"team": "TESTTEAM01", "bundle_ids": {"phone": phone, "watch": watch}}}
            (root / "config.json").write_text(json.dumps(config))
            # Isolate installer checks from Apple's signing tools. Use the real IPA extractor.
            policy = root / "tools/apple/distribution_preflight.py"
            policy.parent.mkdir(parents=True)
            policy.write_text("from distribution_preflight import unpack_ipa\ndef inspect(args, config): pass\n")
            ipa = root / "Axo.ipa"
            app = "Payload/AxoMobileDevice.app"
            companion = app + "/Watch/AxoWatchApp.app"
            widget = companion + "/PlugIns/AxoWatchComplicationExtension.appex"
            with zipfile.ZipFile(ipa, "w") as archive:
                for role, path, identifier in [("phone", app, phone), ("watch", companion, watch),
                                               ("widget", widget, watch + ".complications")]:
                    info = {"CFBundleIdentifier": "wrong.id" if role == wrong else identifier,
                            "CFBundleShortVersionString": "0.131", "CFBundleVersion": "106"}
                    if role == "watch":
                        info["WKCompanionAppBundleIdentifier"] = "wrong.id" if wrong == "companion" else phone
                    archive.writestr(path + "/Info.plist", plistlib.dumps(info))

            installed = {"iPhone": phone, "iPad": phone, "appleWatch": watch}

            def devicectl(command: list[str], **kwargs: object) -> subprocess.CompletedProcess:
                if command[:4] == ["xcrun", "devicectl", "list", "devices"]:
                    result = {"devices": [{"identifier": kind, "hardwareProperties": {"deviceType": kind}}
                                          for kind in installed]}
                else:
                    self.assertEqual(command[:5], ["xcrun", "devicectl", "device", "info", "apps"])
                    kind = command[command.index("--device") + 1]
                    identifier = "wrong.id" if wrong == kind else installed[kind]
                    requested = command[command.index("--bundle-id") + 1]
                    result = {"apps": [{"bundleIdentifier": identifier, "version": "0.0", "bundleVersion": "1"}]
                              if requested == identifier else []}
                Path(command[command.index("--json-output") + 1]).write_text(json.dumps({"result": result}))
                return subprocess.CompletedProcess(command, 0)

            previous = os.umask(0o077)
            try:
                with patch.object(install_mobile, "require_published_main"), patch.object(install_mobile, "subprocess") as cli:
                    cli.run.side_effect = devicectl
                    return install_mobile.main(["--repository", directory, "--run-dir", str(root / "run"),
                                                "--artifact", str(ipa), "--source", "a" * 40, "--devices", *installed])
            finally:
                os.umask(previous)

    def test_configured_family_matches_existing_devices(self):
        for phone in ("dev.leostera.axo", "dev.joshvera.axo"):
            with self.subTest(phone=phone):
                self.assertEqual(self.check_inventory(phone), 0)

    def test_watch_uses_its_own_configured_identifier(self):
        self.assertEqual(self.check_inventory("dev.example.axo", watch="dev.example.axo.wrist"), 0)

    def test_rejects_mismatched_artifact_identities(self):
        for role in ("phone", "watch", "widget", "companion"):
            message = "Unexpected Watch companion identity" if role == "companion" else "Unexpected bundle identity"
            with self.subTest(role=role), self.assertRaisesRegex(RuntimeError, message):
                self.check_inventory("dev.joshvera.axo", wrong=role)

    def test_rejects_missing_installed_identity(self):
        for kind in ("iPhone", "iPad", "appleWatch"):
            with self.subTest(kind=kind):
                self.assertEqual(self.check_inventory("dev.joshvera.axo", wrong=kind), 1)
