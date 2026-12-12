import subprocess
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
SCRIPT = ROOT / 'script' / 'package-linux.sh'


def run_script(*args):
    return subprocess.run(
        ['bash', str(SCRIPT), *args],
        capture_output=True,
        text=True,
    )


class PackageLinux(unittest.TestCase):
    def bundle_with(self, directory, name, content=b'bundle'):
        directory.mkdir(parents=True, exist_ok=True)
        path = directory / name
        path.write_bytes(content)
        return path

    def test_renames_the_bundle_into_the_release_names(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            bundle = root / 'bundle'
            self.bundle_with(bundle, 'YTray_9.9.9_amd64.AppImage', b'appimage body')
            self.bundle_with(bundle, 'YTray_9.9.9_amd64.deb', b'deb body')
            out = root / 'dist'
            result = run_script(
                '--bundle-dir', str(bundle),
                '--version', '9.9.9',
                '--arch', 'amd64',
                '--out-dir', str(out),
            )
            self.assertEqual(result.returncode, 0, result.stderr)
            appimage = out / 'YTray-9.9.9-linux-amd64.AppImage'
            deb = out / 'YTray-9.9.9-linux-amd64.deb'
            self.assertTrue(appimage.is_file(), sorted(p.name for p in out.iterdir()))
            self.assertTrue(deb.is_file(), sorted(p.name for p in out.iterdir()))
            self.assertEqual(appimage.read_bytes(), b'appimage body')
            self.assertEqual(deb.read_bytes(), b'deb body')
            self.assertTrue(appimage.stat().st_mode & 0o111, 'the app image must be executable')
            self.assertEqual(sorted(p.name for p in out.iterdir()),
                             ['YTray-9.9.9-linux-amd64.AppImage', 'YTray-9.9.9-linux-amd64.deb'])

    def test_a_missing_app_image_fails(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            bundle = root / 'bundle'
            self.bundle_with(bundle, 'YTray_9.9.9_amd64.deb', b'deb body')
            result = run_script(
                '--bundle-dir', str(bundle),
                '--version', '9.9.9',
                '--arch', 'amd64',
                '--out-dir', str(root / 'dist'),
            )
            self.assertNotEqual(result.returncode, 0)
            self.assertTrue(result.stderr.strip(), 'the failure must say what is wrong')
            self.assertFalse((root / 'dist' / 'YTray-9.9.9-linux-amd64.AppImage').exists())

    def test_an_empty_bundle_file_fails(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            bundle = root / 'bundle'
            self.bundle_with(bundle, 'YTray_9.9.9_amd64.AppImage', b'')
            self.bundle_with(bundle, 'YTray_9.9.9_amd64.deb', b'deb body')
            out = root / 'dist'
            result = run_script(
                '--bundle-dir', str(bundle),
                '--version', '9.9.9',
                '--arch', 'amd64',
                '--out-dir', str(out),
            )
            self.assertNotEqual(result.returncode, 0)
            self.assertTrue(result.stderr.strip(), 'the failure must say what is wrong')
            self.assertIn('empty', result.stderr)
            self.assertFalse((out / 'YTray-9.9.9-linux-amd64.AppImage').exists())

    def test_an_invalid_version_fails(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            bundle = root / 'bundle'
            self.bundle_with(bundle, 'YTray_9.9.9_amd64.AppImage')
            self.bundle_with(bundle, 'YTray_9.9.9_amd64.deb')
            result = run_script(
                '--bundle-dir', str(bundle),
                '--version', 'not-a-version',
                '--arch', 'amd64',
                '--out-dir', str(root / 'dist'),
            )
            self.assertNotEqual(result.returncode, 0)
            self.assertFalse((root / 'dist').exists())

    def test_the_matching_version_is_picked_out_of_several(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            bundle = root / 'bundle'
            self.bundle_with(bundle, 'YTray_1.2.3_amd64.AppImage', b'old appimage')
            self.bundle_with(bundle, 'YTray_9.9.9_amd64.AppImage', b'new appimage')
            self.bundle_with(bundle, 'YTray_1.2.3_amd64.deb', b'old deb')
            self.bundle_with(bundle, 'YTray_9.9.9_amd64.deb', b'new deb')
            out = root / 'dist'
            result = run_script(
                '--bundle-dir', str(bundle),
                '--version', '9.9.9',
                '--arch', 'amd64',
                '--out-dir', str(out),
            )
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertEqual((out / 'YTray-9.9.9-linux-amd64.AppImage').read_bytes(), b'new appimage')
            self.assertEqual((out / 'YTray-9.9.9-linux-amd64.deb').read_bytes(), b'new deb')

    def test_a_version_that_is_not_in_the_bundle_fails(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            bundle = root / 'bundle'
            self.bundle_with(bundle, 'YTray_1.2.3_amd64.AppImage')
            self.bundle_with(bundle, 'YTray_1.2.3_amd64.deb')
            result = run_script(
                '--bundle-dir', str(bundle),
                '--version', '9.9.9',
                '--arch', 'amd64',
                '--out-dir', str(root / 'dist'),
            )
            self.assertNotEqual(result.returncode, 0)
            self.assertFalse((root / 'dist' / 'YTray-9.9.9-linux-amd64.AppImage').exists())

    def test_a_version_that_would_leave_the_output_directory_fails(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            bundle = root / 'bundle'
            self.bundle_with(bundle, 'YTray_9.9.9_amd64.AppImage')
            self.bundle_with(bundle, 'YTray_9.9.9_amd64.deb')
            out = root / 'dist'
            for version in ['../evil', '9.9.9/../evil', '../../etc/passwd']:
                result = run_script(
                    '--bundle-dir', str(bundle),
                    '--version', version,
                    '--arch', 'amd64',
                    '--out-dir', str(out),
                )
                self.assertNotEqual(result.returncode, 0, version)
            self.assertFalse(out.exists(), 'nothing may be written for a rejected version')
            self.assertFalse((root / 'evil').exists())

    def test_the_help_is_available(self):
        result = run_script('--help')
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn('--bundle-dir', result.stdout)
        self.assertIn('--out-dir', result.stdout)


if __name__ == '__main__':
    unittest.main()
