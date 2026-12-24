import contextlib
import io
import json
import os
import sys
import unittest
from types import SimpleNamespace
from unittest import mock

import whisper_sidecar

try:
    import numpy
except ImportError:
    numpy = None


class WhisperSidecarTest(unittest.TestCase):
    def test_each_request_can_choose_its_own_beam(self) -> None:
        calls = []

        class FakeModel:
            def __init__(self, *_args, **_kwargs) -> None:
                pass

            def transcribe(self, path, language=None, **kwargs):
                calls.append((path, language, kwargs["beam_size"]))
                return [SimpleNamespace(text="ok")], SimpleNamespace(language="en")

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

    def answers(self, transcribe, requests: str) -> list[dict]:
        """Runs the sidecar with a model that answers with `transcribe(model, **kwargs)`."""

        class FakeModel:
            def __init__(self, *_args, **_kwargs) -> None:
                pass

            def encode(self, features):
                return features.shape

        FakeModel.transcribe = lambda model, _path, **kwargs: transcribe(model, **kwargs)
        output = io.StringIO()
        with (
            mock.patch.dict(sys.modules, faster_whisper=SimpleNamespace(WhisperModel=FakeModel)),
            mock.patch.object(sys, "argv", ["whisper_sidecar.py"]),
            mock.patch.object(sys, "stdin", io.StringIO(requests)),
            contextlib.redirect_stdout(output),
        ):
            whisper_sidecar.main()
        return [json.loads(line) for line in output.getvalue().splitlines()[1:]]

    @staticmethod
    def said(text, **measures):
        return SimpleNamespace(
            text=text,
            **{"no_speech_prob": 0.1, "avg_logprob": -0.3, "compression_ratio": 1.2, **measures},
        )

    def test_repeated_and_doubtful_sentences_are_dropped(self) -> None:
        def transcribe(_model, **_kwargs):
            return [
                self.said(" good evening"),
                self.said("so so so so so so", compression_ratio=9.0),
                self.said("noise", no_speech_prob=0.9),
                self.said("guess", avg_logprob=-1.5),
            ], SimpleNamespace(language="en", language_probability=0.99)

        self.assertEqual(
            self.answers(transcribe, "/tmp/a.wav\n"),
            [{"text": "good evening", "lang": "en", "sure": False}],
        )

    @unittest.skipUnless(numpy, "numpy comes with faster-whisper")
    def test_a_doubtful_answer_is_repeated_with_the_full_analysis(self) -> None:
        clip = numpy.zeros((80, 3000), dtype=numpy.float32)
        clip[:, :200] = 1.0
        steps = []

        def model_that_doubts(short, language="pt", probability=0.99, speech=2.0, full=0.6):
            """Answers `short` until it is told a language or gets the full analysis."""

            def transcribe(model, language_told=None, **_kwargs):
                frames = model.encode(clip)[1]
                steps.append((frames, language_told))
                if frames == 3000 or (language_told and short):
                    return [self.said("Sim.", avg_logprob=-0.4)], SimpleNamespace(
                        language=language_told or "pt",
                        language_probability=full,
                        duration_after_vad=speech,
                    )
                return short, SimpleNamespace(
                    language=language,
                    language_probability=probability,
                    duration_after_vad=speech,
                )

            return lambda model, language=None, **kwargs: transcribe(model, language, **kwargs)

        clear = [self.said("Claro.")]
        doubtful = [self.said("Clara", avg_logprob=-0.9)]
        lost = model_that_doubts([self.said("See.", avg_logprob=-0.6)], "en", 0.3)
        for name, transcribe, request, expected, analysed in [
            ("sure", model_that_doubts(clear), {}, ("Claro.", "pt", True), [(1000, None)]),
            (
                "sure of another language than usual",
                model_that_doubts(clear, "en"),
                {"usual": "pt"},
                ("Claro.", "en", True),
                [(1000, None)],
            ),
            (
                "nothing understood",
                model_that_doubts([]),
                {},
                ("Sim.", "pt", False),
                [(1000, None), (3000, None)],
            ),
            (
                "unsure of the words",
                model_that_doubts(doubtful),
                {},
                ("Sim.", "pt", False),
                [(1000, None), (3000, None)],
            ),
            (
                "unsure of the language",
                lost,
                {},
                ("Sim.", "pt", False),
                [(1000, None), (3000, None)],
            ),
            (
                "unsure of the language until the full analysis",
                model_that_doubts([self.said("See.")], "en", 0.3, full=0.95),
                {},
                ("Sim.", "pt", True),
                [(1000, None), (3000, None)],
            ),
            (
                "unsure, but this person was speaking Portuguese",
                lost,
                {"usual": "PT"},
                ("Sim.", "pt", False),
                [(1000, None), (1000, "pt")],
            ),
            (
                "unsure, but the words make more sense in the other language",
                model_that_doubts([self.said("Yes.", avg_logprob=-0.3)], "en", 0.5),
                {"usual": "pt"},
                ("Yes.", "en", False),
                [(1000, None), (1000, "pt")],
            ),
            (
                "good words next to noise that is dropped",
                model_that_doubts(
                    [self.said("Hello."), self.said("so so so", compression_ratio=9.0)], "en", 0.6
                ),
                {"usual": "pt"},
                ("Sim.", "pt", False),
                [(1000, None), (1000, "pt"), (3000, None)],
            ),
            ("language told", lost, {"lang": "pt"}, ("Sim.", "pt", False), [(1000, "pt")]),
            (
                "too long to repeat",
                model_that_doubts(doubtful, speech=40.0),
                {},
                ("Clara", "pt", False),
                [(1000, None)],
            ),
            (
                "no speech at all",
                model_that_doubts([], "en", 0.0, speech=0.0),
                {"usual": "pt"},
                ("", "en", False),
                [(1000, None)],
            ),
        ]:
            with self.subTest(name):
                steps.clear()
                request = json.dumps({"path": "/tmp/a.wav", **request})
                # Twice: the full analysis of one request must not stay on for the next one.
                answers = self.answers(transcribe, f"{request}\n{request}\n")
                self.assertEqual(
                    [(answer["text"], answer["lang"], answer["sure"]) for answer in answers],
                    [expected] * 2,
                )
                self.assertEqual(steps, analysed * 2)

    @unittest.skipUnless(numpy, "numpy comes with faster-whisper")
    def test_only_the_sound_that_exists_is_analysed_and_only_once(self) -> None:
        analysed = []

        class FakeModel:
            def encode(self, features):
                analysed.append(features.shape)
                return len(analysed)

        model = FakeModel()
        encoding = whisper_sidecar.ShortEncoding(model)
        clip = numpy.zeros((80, 3000), dtype=numpy.float32)
        clip[:, :1201] = 1.0
        # To transcribe, faster-whisper leaves out the last frame that it used for the language.
        without_the_last = clip.copy()
        without_the_last[:, 1200] = 0.0
        self.assertEqual([model.encode(clip), model.encode(without_the_last)], [1, 1])
        other = clip.copy()
        other[0, 0] = 2.0
        self.assertEqual(model.encode(other), 2)
        shorter = other.copy()
        shorter[:, 300:] = 0.0
        self.assertEqual(model.encode(shorter), 3)
        # Sound until the end leaves nothing to cut.
        self.assertEqual(model.encode(numpy.ones((80, 3000), dtype=numpy.float32)), 4)
        silence = numpy.zeros((80, 3000), dtype=numpy.float32)
        self.assertEqual([model.encode(silence), model.encode(silence)], [5, 5])
        # A batch is not a clip: it goes through untouched.
        self.assertEqual(model.encode(clip[None]), 6)
        self.assertTrue(encoding.was_cut)
        encoding.full = True
        self.assertEqual([model.encode(silence), model.encode(silence)], [7, 7])
        # With sound until the end, repeating with the full analysis would change nothing.
        encoding.start()
        self.assertEqual(model.encode(numpy.ones((80, 3000), dtype=numpy.float32)), 8)
        self.assertFalse(encoding.was_cut)
        self.assertEqual(
            analysed,
            [
                (80, 1502),
                (80, 1502),
                (80, 1000),
                (80, 3000),
                (80, 1000),
                (1, 80, 3000),
                (80, 3000),
                (80, 3000),
            ],
        )


if __name__ == "__main__":
    unittest.main()
