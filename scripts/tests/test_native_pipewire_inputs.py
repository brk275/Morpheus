"""Pinned native client downloads using only synthetic command responses."""

from pathlib import Path
import sys
import unittest
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import build_linux_native as native


class NativeInputs(unittest.TestCase):
    def test_source_pins_and_bounds(self):
        with mock.patch.object(native, "download_package_input", return_value=b"fixture") as download:
            native.fetch_inputs(mock.Mock(), Path("/private"), {})
        inputs = {call.kwargs["stage"]: call.kwargs for call in download.call_args_list}
        self.assertEqual(len(download.call_args_list), 4)
        for key, (name, digest, limit) in native.client.R.ARCHIVES.items():
            item = inputs["download-pipewire-" + key]
            self.assertEqual(item["url"], native.client.R.BASE_URL + name)
            self.assertEqual((item["expected_sha256"], item["maximum"]), (digest, limit))
        patch = inputs["download-pipewire-patch"]
        self.assertEqual(patch["url"], f"https://github.com/PipeWire/pipewire/commit/{native.client.R.COMMIT}.patch")
        self.assertEqual(patch["expected_sha256"], native.client.R.UPSTREAM_PATCH_SHA256)
        self.assertEqual((patch["expected_size"], patch["maximum"]), (2181, 32768))

    def test_refusal_is_terminal_and_only_reports_fixed_codes(self):
        runner = mock.Mock()
        runner.run.return_value = b"private payload\nMORPHEUS_INPUT_STATUS:403:22\n"
        with self.assertRaises(native.NativeInputFailure) as failure:
            native.fetch_inputs(runner, Path("/private"), {})
        runner.run.assert_called_once()
        self.assertEqual(native._DOWNLOAD_CODES[failure.exception.code], ("dsc", "http_forbidden"))
        self.assertNotIn("private", str(failure.exception))
        self.assertEqual(native.NativeInputFailure("patch", "private").code, 1)
        self.assertTrue(all(1 < code < 126 for code in native._DOWNLOAD_CODES))
