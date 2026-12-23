"""Small CPU tests for the offline split decoder and its pipe frames."""
import io
import unittest
from types import SimpleNamespace

import torch

import split_trial as trial


class SplitTests(unittest.TestCase):
    @torch.inference_mode()
    def test_cached_logits_match_full_prefix_across_prompt_changes(self):
        torch.manual_seed(19)
        front, back = trial.Front().eval(), trial.Back().eval()
        for row in (trial.DATA[0], trial.DATA[-1], trial.DATA[0]):
            ids = row[None, :-1]
            full = back(front(ids, 0), 0)
            pos = 0
            for end in range(trial.PROMPT, ids.size(1) + 1):
                new = back(front(ids[:, pos:end], pos), pos)
                torch.testing.assert_close(new, full[:, pos:end], atol=2e-6, rtol=1e-5)
                self.assertEqual((front.position, back.position), (end, end))
                pos = end

    def test_pipe_round_trip_and_size(self):
        x = torch.linspace(-1, 1, steps=trial.WIDTH * 3).view(1, 3, -1)
        for size in (2, 4):
            proc = SimpleNamespace(stdin=io.BytesIO(), stdout=io.BytesIO(trial.TOKEN.pack(7)))
            token, traffic = trial.exchange(proc, x, 0, size, 0)
            self.assertEqual((token, traffic), (7, 16 + x.numel() * size))
            proc.stdin.seek(0)
            actual, start = trial.read_frame(proc.stdin, expected=9)
            self.assertEqual(start, 0)
            torch.testing.assert_close(actual, x, rtol=0, atol=0.00025 if size == 2 else 0)
            self.assertIsNone(trial.read_frame(proc.stdin, 3))

    def test_invalid_position_shape_or_dtype_rejected_before_payload(self):
        for header in [(0, 0, 2), (0, trial.LIMIT + 1, 2), (4, 1, 4),
                       (3, 2, 4), (0, 1, 8), (3, trial.LIMIT, 4)]:
            with self.subTest(header=header), self.assertRaises(ValueError):
                trial.read_frame(io.BytesIO(trial.HEADER.pack(*header)), expected=3)

    def test_incomplete_or_nonfinite_frame(self):
        header = trial.HEADER.pack(0, 1, 4)
        for data in (header[:2], header + b"partial"):
            with self.assertRaises(EOFError):
                trial.read_frame(io.BytesIO(data), 0)
        with self.assertRaises(ValueError):
            trial.read_frame(io.BytesIO(header + b"\xff" * (trial.WIDTH * 4)), 0)

    def test_lost_or_invalid_token_rejected(self):
        x = torch.zeros(1, 1, trial.WIDTH)
        for raw, error in ((b"", EOFError), (trial.TOKEN.pack(len(trial.WORDS)), ValueError)):
            proc = SimpleNamespace(stdin=io.BytesIO(), stdout=io.BytesIO(raw))
            with self.assertRaises(error):
                trial.exchange(proc, x, 0, 4, 0)

    def test_whole_model_request_uses_only_ids_and_requires_full_answer(self):
        row = trial.DATA[7].tolist()
        prompt, answer = row[:trial.PROMPT], row[trial.PROMPT:]
        raw = trial.ANSWER_IDS.pack(*answer)
        proc = SimpleNamespace(stdin=io.BytesIO(), stdout=io.BytesIO(raw))
        self.assertEqual(trial.whole_request(prompt, proc, 0), (answer, 56, []))
        self.assertEqual(proc.stdin.getvalue(), trial.QUESTION_IDS.pack(*prompt))
        proc.stdout = io.BytesIO(raw[:-1])
        with self.assertRaises(EOFError):
            trial.whole_request(prompt, proc, 0)

    def test_warmup_also_checks_answers(self):
        with self.assertRaisesRegex(ValueError, "answer differs"):
            trial.benchmark(lambda prompt: ([], 0, []), repeats=0, exchanges=1)


if __name__ == "__main__":
    unittest.main()
