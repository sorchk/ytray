import base64
import hashlib
import importlib.util
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import unittest
from unittest import mock
import xml.etree.ElementTree as ET

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / 'script'))
from version import build_number


def module(filename):
    spec = importlib.util.spec_from_file_location(filename.replace('-', '_'), ROOT / 'script' / filename)
    result = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(result)
    return result


class Updates(unittest.TestCase):
    def test_monotonic_build_numbers(self):
        self.assertGreater(build_number('0.2.0'), build_number('0.1.999'))
        self.assertGreater(build_number('1.0.0'), build_number('0.999.999'))
        for value in ['0.2.0-dev', '01.2.3', '1.1000.0', '1.2.3\n', '../evil']:
            with self.assertRaises(ValueError): build_number(value)

    def test_four_platform_feeds_and_tamper_rejection(self):
        with tempfile.TemporaryDirectory() as temp:
            directory = Path(temp)
            key = directory / 'private.pem'
            subprocess.run(['openssl', 'genpkey', '-algorithm', 'ED25519', '-out', str(key)], check=True)
            public = base64.b64encode(subprocess.check_output(['openssl', 'pkey', '-in', str(key), '-pubout', '-outform', 'DER'])[12:]).decode()
            payloads = ['darwin-arm64.dmg', 'darwin-amd64.dmg', 'windows-amd64-setup.exe', 'windows-386-setup.exe',
                        'linux-amd64.AppImage', 'linux-amd64.deb']
            for suffix in payloads: (directory / ('YTray-0.2.0-' + suffix)).write_bytes(('fixture ' + suffix).encode())
            commit = subprocess.check_output(['git', '-C', str(ROOT), 'rev-parse', 'HEAD'], text=True).strip()
            module('prepare-release-assets.py').prepare(directory, '0.2.0', commit, 'Signed update <details>', '0.2.4')
            signer = module('sign-appcasts.py')
            signer.generate(directory, key.read_text(), public)
            manifest = json.loads((directory / 'manifest.json').read_text())
            self.assertEqual(manifest['build_number'], 2000)
            self.assertEqual(len(manifest['assets']), 6)
            for system, arch, suffix in [('macos', 'arm64', payloads[0]), ('macos', 'amd64', payloads[1]), ('windows', 'amd64', payloads[2]), ('windows', '386', payloads[3])]:
                feed = ET.parse(directory / f'appcast-{system}-{arch}.xml')
                enclosure = feed.find('.//enclosure')
                ns = '{' + signer.NS + '}'
                self.assertEqual(enclosure.attrib['url'], f'https://aliyun-oss.yaklang.com/ytray/0.2.0/YTray-0.2.0-{suffix}')
                self.assertEqual(len(base64.b64decode(enclosure.attrib[ns + 'edSignature'])), 64)
                if system == 'windows':
                    self.assertIsNone(feed.find(f'.//{ns}minimumSystemVersion'))
                    self.assertEqual(enclosure.attrib[ns + 'os'], 'windows-x86' if arch == '386' else 'windows-x64')
                    self.assertEqual(enclosure.attrib[ns + 'installerArguments'], '/SILENT /SP- /NORESTART /NOFORCECLOSEAPPLICATIONS /YTRAYAUTOUPDATE=1')
                else:
                    self.assertEqual(feed.findtext(f'.//{ns}minimumSystemVersion'), '14.0')
            with self.assertRaises(ValueError): signer.generate(directory, key.read_text(), base64.b64encode(bytes(32)).decode())
            (directory / ('YTray-0.2.0-' + payloads[0])).write_bytes(b'tampered')
            with self.assertRaises(ValueError): signer.generate(directory, key.read_text(), public)

    def release_fixture(self, directory):
        """Create a throwaway Ed25519 key pair and the six fake release payloads."""
        key = directory / 'private.pem'
        subprocess.run(['openssl', 'genpkey', '-algorithm', 'ED25519', '-out', str(key)], check=True)
        public = base64.b64encode(subprocess.check_output(['openssl', 'pkey', '-in', str(key), '-pubout', '-outform', 'DER'])[12:]).decode()
        payloads = ['darwin-arm64.dmg', 'darwin-amd64.dmg', 'windows-amd64-setup.exe', 'windows-386-setup.exe',
                    'linux-amd64.AppImage', 'linux-amd64.deb']
        for suffix in payloads: (directory / ('YTray-0.2.0-' + suffix)).write_bytes(('fixture ' + suffix).encode())
        commit = subprocess.check_output(['git', '-C', str(ROOT), 'rev-parse', 'HEAD'], text=True).strip()
        module('prepare-release-assets.py').prepare(directory, '0.2.0', commit, 'Signed update <details>', '0.2.4')
        return key, public

    def test_linux_assets_are_signed_in_manifest(self):
        with tempfile.TemporaryDirectory() as temp:
            directory = Path(temp)
            key, public = self.release_fixture(directory)
            signer = module('sign-appcasts.py')
            signer.generate(directory, key.read_text(), public)
            manifest = json.loads((directory / 'manifest.json').read_text())
            linux = [asset for asset in manifest['assets'] if asset['platform'] == 'linux']
            self.assertEqual(sorted(asset['kind'] for asset in linux), ['appimage', 'deb'])
            pub = directory / 'public.pem'
            subprocess.run(['openssl', 'pkey', '-in', str(key), '-pubout', '-out', str(pub)], check=True)
            for asset in linux:
                signature_b64 = asset['signature']
                self.assertIsInstance(signature_b64, str)
                raw = base64.b64decode(signature_b64, validate=True)
                self.assertEqual(len(raw), 64)
                sigfile = directory / 'signature.bin'
                sigfile.write_bytes(raw)
                subprocess.run(['openssl', 'pkeyutl', '-verify', '-pubin', '-inkey', str(pub), '-rawin',
                                '-in', str(directory / asset['filename']), '-sigfile', str(sigfile)],
                               check=True, stdout=subprocess.DEVNULL)
            # The manifest is written back in exactly the format prepare-release-assets.py uses.
            self.assertEqual((directory / 'manifest.json').read_text(),
                             json.dumps(manifest, indent=2, ensure_ascii=False) + '\n')
            # The appcast set stays exactly the four mac/windows feeds.
            self.assertEqual(sorted(path.name for path in directory.glob('appcast-*.xml')),
                             ['appcast-macos-amd64.xml', 'appcast-macos-arm64.xml',
                              'appcast-windows-386.xml', 'appcast-windows-amd64.xml'])

    def test_linux_signing_rejects_a_tampered_payload(self):
        with tempfile.TemporaryDirectory() as temp:
            directory = Path(temp)
            key, public = self.release_fixture(directory)
            signer = module('sign-appcasts.py')
            (directory / 'YTray-0.2.0-linux-amd64.AppImage').write_bytes(b'tampered')
            with self.assertRaises(ValueError) as raised:
                signer.generate(directory, key.read_text(), public)
            self.assertEqual(str(raised.exception), 'Release payload mismatch before signing')

    def test_linux_signing_rejects_a_mismatched_public_key(self):
        with tempfile.TemporaryDirectory() as temp:
            directory = Path(temp)
            key, public = self.release_fixture(directory)
            signer = module('sign-appcasts.py')
            with self.assertRaises(ValueError) as raised:
                signer.generate(directory, key.read_text(), base64.b64encode(bytes(32)).decode())
            self.assertEqual(str(raised.exception),
                             'CI update signing key does not match the embedded public key')

    def openssl_verify_shim(self, directory, pattern):
        """Build a PATH shim that makes `openssl pkeyutl -verify` fail for one payload only.

        The shim forwards every other openssl call to the real binary, so the
        mac/windows signing flow keeps working and only the verification of the
        selected payload (matched by `pattern`) is forced to exit non-zero.
        """
        real_openssl = shutil.which('openssl')
        self.assertIsNotNone(real_openssl, 'openssl is required by the release signing tests')
        shim_dir = directory / 'openssl-shim'
        shim_dir.mkdir()
        shim = shim_dir / 'openssl'
        shim.write_text(
            '#!/bin/sh\n'
            'verify=0\n'
            'match=0\n'
            'for arg in "$@"; do\n'
            '  case "$arg" in\n'
            '    -verify) verify=1 ;;\n'
            f'    *{pattern}*) match=1 ;;\n'
            '  esac\n'
            'done\n'
            'if [ "$verify" = 1 ] && [ "$match" = 1 ]; then\n'
            '  echo "openssl shim: forced verification failure" >&2\n'
            '  exit 1\n'
            'fi\n'
            f'exec "{real_openssl}" "$@"\n')
        shim.chmod(0o755)
        return shim_dir

    def test_linux_signing_aborts_when_the_signature_self_check_fails(self):
        """The immediate `openssl pkeyutl -verify` self check must fail loudly.

        Without it a broken signature would be written into manifest.json and
        shipped, so this test pins that a failing self check aborts the run and
        leaves manifest.json byte for byte untouched.
        """
        with tempfile.TemporaryDirectory() as temp:
            directory = Path(temp)
            key, public = self.release_fixture(directory)
            signer = module('sign-appcasts.py')
            before = (directory / 'manifest.json').read_bytes()
            shim_dir = self.openssl_verify_shim(directory, 'linux-amd64')
            path = f'{shim_dir}{os.pathsep}{os.environ["PATH"]}'
            with mock.patch.dict(os.environ, {'PATH': path}):
                with self.assertRaises(subprocess.CalledProcessError):
                    signer.generate(directory, key.read_text(), public)
            # No unverifiable signature may reach the manifest.
            self.assertEqual((directory / 'manifest.json').read_bytes(), before)
            for asset in json.loads(before.decode())['assets']:
                self.assertNotIn('signature', asset)

    def test_linux_signing_rejects_an_asset_outside_the_release_directory(self):
        """A linux asset pointing outside the release directory must be refused.

        The manifest entry is otherwise consistent (same sha256, same size), so
        only the path traversal guard can refuse it. The production message is
        shared with the tamper cases and stays unchanged.
        """
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            directory = root / 'release'
            directory.mkdir()
            key, public = self.release_fixture(directory)
            signer = module('sign-appcasts.py')
            manifest = json.loads((directory / 'manifest.json').read_text())
            asset = next(a for a in manifest['assets']
                         if a['platform'] == 'linux' and a['kind'] == 'appimage')
            outside = root / 'escape.bin'
            outside.write_bytes(b'payload outside of the release directory')
            asset['filename'] = '../escape.bin'
            asset['sha256'] = hashlib.sha256(outside.read_bytes()).hexdigest()
            asset['size'] = outside.stat().st_size
            (directory / 'manifest.json').write_text(json.dumps(manifest, indent=2, ensure_ascii=False) + '\n')
            before = (directory / 'manifest.json').read_bytes()
            with self.assertRaises(ValueError) as raised:
                signer.generate(directory, key.read_text(), public)
            self.assertIn('payload', str(raised.exception).lower())
            # The manifest is not rewritten with a signature of a foreign file.
            self.assertEqual((directory / 'manifest.json').read_bytes(), before)

    def test_prepare_includes_linux_assets(self):
        with tempfile.TemporaryDirectory() as temp:
            directory = Path(temp)
            payloads = ['darwin-arm64.dmg', 'darwin-amd64.dmg', 'windows-amd64-setup.exe', 'windows-386-setup.exe',
                        'linux-amd64.AppImage', 'linux-amd64.deb']
            for suffix in payloads: (directory / ('YTray-0.2.0-' + suffix)).write_bytes(('fixture ' + suffix).encode())
            commit = subprocess.check_output(['git', '-C', str(ROOT), 'rev-parse', 'HEAD'], text=True).strip()
            module('prepare-release-assets.py').prepare(directory, '0.2.0', commit, 'Signed update <details>', '0.2.4')
            manifest = json.loads((directory / 'manifest.json').read_text())
            self.assertEqual(len(manifest['assets']), 6)
            linux = {asset['kind']: asset for asset in manifest['assets'] if asset['platform'] == 'linux'}
            self.assertEqual(sorted(linux), ['appimage', 'deb'])
            self.assertEqual(linux['appimage']['filename'], 'YTray-0.2.0-linux-amd64.AppImage')
            self.assertEqual(linux['deb']['filename'], 'YTray-0.2.0-linux-amd64.deb')
            for kind, suffix in [('appimage', 'linux-amd64.AppImage'), ('deb', 'linux-amd64.deb')]:
                payload = directory / ('YTray-0.2.0-' + suffix)
                asset = linux[kind]
                self.assertEqual(asset['architecture'], 'amd64')
                self.assertEqual(asset['sha256'], hashlib.sha256(payload.read_bytes()).hexdigest())
                self.assertEqual(asset['size'], payload.stat().st_size)
                self.assertTrue(asset['url'].startswith('https://aliyun-oss.yaklang.com/ytray/0.2.0/'))
                self.assertEqual(asset['url'], f'https://aliyun-oss.yaklang.com/ytray/0.2.0/{asset["filename"]}')
                self.assertEqual(sorted(asset), ['architecture', 'filename', 'kind', 'platform', 'sha256', 'size', 'url'])
                sidecar = directory / (asset['filename'] + '.sha256.txt')
                self.assertTrue(sidecar.is_file())
                self.assertEqual(sidecar.read_text(), f'{asset["sha256"]}  {asset["filename"]}\n')
            self.assertIn(f'{linux["deb"]["sha256"]}  {linux["deb"]["filename"]}\n', (directory / 'SHA256SUMS').read_text())

    def test_prepare_requires_linux_payloads(self):
        with tempfile.TemporaryDirectory() as temp:
            directory = Path(temp)
            for suffix in ['darwin-arm64.dmg', 'darwin-amd64.dmg', 'windows-amd64-setup.exe', 'windows-386-setup.exe']:
                (directory / ('YTray-0.2.0-' + suffix)).write_bytes(('fixture ' + suffix).encode())
            commit = subprocess.check_output(['git', '-C', str(ROOT), 'rev-parse', 'HEAD'], text=True).strip()
            with self.assertRaises(ValueError) as raised:
                module('prepare-release-assets.py').prepare(directory, '0.2.0', commit, 'Signed update <details>', '0.2.4')
            self.assertEqual(str(raised.exception), 'Missing payload: YTray-0.2.0-linux-amd64.AppImage')

    def test_prepare_rejects_unsafe_version(self):
        with tempfile.TemporaryDirectory() as temp:
            directory = Path(temp)
            commit = subprocess.check_output(['git', '-C', str(ROOT), 'rev-parse', 'HEAD'], text=True).strip()
            for version in ['../../etc/passwd', '0.2.0/../../etc/passwd', '0.2.0;rm -rf /', 'v0.2.0']:
                with self.assertRaises(ValueError) as raised:
                    module('prepare-release-assets.py').prepare(directory, version, commit, 'Signed update <details>', '0.2.4')
                self.assertIn('version', str(raised.exception).lower())
            self.assertEqual(list(directory.iterdir()), [])


if __name__ == '__main__': unittest.main()
