import contextlib
import io
import json
import os
import sys
import unittest
from types import SimpleNamespace
from unittest import mock

import whisper_sidecar


class WhisperSidecarTest(unittest.TestCase):
    def test_each_request_can_choose_its_own_beam(self) -> None:
        calls = []

        class FakeModel:
            def __init__(self, *_args, **_kwargs) -> None:
                pass

            def transcribe(self, path, language=None, **kwargs):
                calls.append((path, language, kwargs["beam_size"]))
                return [], SimpleNamespace(language="en")

        requests = [
            "/tmp/plain.wav",
            json.dumps({"path": "/tmp/no-beam.wav"}),
            json.dumps({"path": "/tmp/long.wav", "lang": "PT", "beam": 1}),
            json.dumps({"lang": "pt"}),
            "{broken",
        ]
        output = io.StringIO()
        with (
            mock.patch.dict(sys.modules, faster_whisper=SimpleNamespace(WhisperModel=FakeModel)),
            mock.patch.dict(os.environ, {"WHISPER_BEAM_SIZE": "5", "WHISPER_LANGUAGE": ""}),
            mock.patch.object(sys, "argv", ["whisper_sidecar.py"]),
            mock.patch.object(sys, "stdin", io.StringIO("\n".join(requests) + "\n")),
            contextlib.redirect_stdout(output),
        ):
            whisper_sidecar.main()

        self.assertEqual(
            calls,
            [
                ("/tmp/plain.wav", None, 5),
                ("/tmp/no-beam.wav", None, 5),
                ("/tmp/long.wav", "pt", 1),
            ],
        )
        # One ready line and one answer for each request that names a file.
        self.assertEqual(len(output.getvalue().splitlines()), 4)


if __name__ == "__main__":
    unittest.main()
