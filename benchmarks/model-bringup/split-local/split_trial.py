#!/usr/bin/env python3
"""Offline single-decoder experiment. No network, model downloads or user prompts."""
import json
import math
import statistics
import struct
import subprocess
import sys
import tempfile
import time
from contextlib import contextmanager
from functools import partial
from pathlib import Path

import numpy as np
import torch
from torch import nn
from torch.nn import functional as F

WIDTH, HEADS, LIMIT, SEED = 64, 4, 32, 42
# Each sequence has four prompt tokens and ten answer tokens, including EOS.
ROWS = [f"<s> Anima {i} → Anima đã hoàn thành {i} trên 12 lượt . </s>".split()
        for i in range(13)]
WORDS = sorted({word for row in ROWS for word in row})
DATA = torch.tensor([[WORDS.index(word) for word in row] for row in ROWS])
PROMPT = 4
HEADER = struct.Struct("<III")  # cached positions, new positions, bytes per scalar
TOKEN = struct.Struct("<I")
# The whole-model control has fixed-length prompts and responses, no streaming.
ANSWER = DATA.shape[1] - PROMPT
QUESTION_IDS = struct.Struct(f"<{PROMPT}I")
ANSWER_IDS = struct.Struct(f"<{ANSWER}I")
DTYPES = {4: np.dtype("<f4"), 2: np.dtype("<f2")}


class Block(nn.Module):
    def __init__(self):
        super().__init__()
        self.norm = nn.LayerNorm(WIDTH)
        self.qkv = nn.Linear(WIDTH, 3 * WIDTH)
        self.proj = nn.Linear(WIDTH, WIDTH)
        self.ff = nn.Sequential(nn.LayerNorm(WIDTH), nn.Linear(WIDTH, WIDTH * 2),
                                nn.GELU(), nn.Linear(WIDTH * 2, WIDTH))

    def forward(self, x, past):
        batch, length, _ = x.shape
        q, k, v = self.qkv(self.norm(x)).reshape(
            batch, length, 3, HEADS, WIDTH // HEADS).permute(2, 0, 3, 1, 4)
        if past is not None:
            if length != 1:
                raise ValueError("cached decoding takes exactly one new position")
            k = torch.cat((past[0], k), dim=2)
            v = torch.cat((past[1], v), dim=2)
        # One new query can attend to every past key and its own key.
        y = F.scaled_dot_product_attention(q, k, v, is_causal=past is None)
        x = x + self.proj(y.transpose(1, 2).reshape(batch, length, WIDTH))
        return x + self.ff(x), (k, v)


class Stage(nn.Module):
    def __init__(self):
        super().__init__()
        self.layers = nn.ModuleList([Block(), Block()])
        self.reset()

    def reset(self):
        self.kv = [None] * len(self.layers)
        self.position = 0

    def blocks(self, x, position):
        if position == 0:
            self.reset()
        if position != self.position or x.size(1) + position > LIMIT:
            raise ValueError("out of sequence")
        for i, layer in enumerate(self.layers):
            x, self.kv[i] = layer(x, self.kv[i])
        self.position += x.size(1)
        return x


class Front(Stage):
    def __init__(self):
        super().__init__()
        self.embedding = nn.Embedding(len(WORDS), WIDTH)
        self.positions = nn.Embedding(LIMIT, WIDTH)

    def forward(self, ids, position):
        pos = torch.arange(position, position + ids.size(1))
        return self.blocks(self.embedding(ids) + self.positions(pos), position)


class Back(Stage):
    def __init__(self):
        super().__init__()
        self.head = nn.Sequential(nn.LayerNorm(WIDTH), nn.Linear(WIDTH, len(WORDS)))

    def forward(self, x, position):
        return self.head(self.blocks(x, position))


def train():
    torch.manual_seed(SEED)
    front, back = Front(), Back()
    params = list(front.parameters()) + list(back.parameters())
    optimizer = torch.optim.AdamW(params, lr=0.003)
    for _ in range(100):
        logits = back(front(DATA[:, :-1], 0), 0)[:, PROMPT - 1:]
        loss = F.cross_entropy(logits.flatten(0, 1), DATA[:, PROMPT:].flatten())
        optimizer.zero_grad()
        loss.backward()
        optimizer.step()
    for stage in (front, back):
        stage.reset()
        stage.zero_grad(set_to_none=True)
        stage.eval()
    return front, back, sum(p.numel() for p in params)


def read_exact(stream, size):
    data = stream.read(size)  # buffered blocking pipe
    if len(data) != size:
        raise EOFError("incomplete frame")
    return data


def read_frame(stream, expected):
    raw = stream.read(HEADER.size)
    if not raw:
        return None
    if len(raw) != HEADER.size:
        raise EOFError("incomplete header")
    start, count, size = HEADER.unpack(raw)
    if (size not in DTYPES or count < 1 or start + count > LIMIT
            or (start and (start != expected or count != 1))):
        raise ValueError("invalid activation frame")
    data = read_exact(stream, count * WIDTH * size)
    x = np.frombuffer(data, dtype=DTYPES[size]).astype(np.float32)
    if not np.isfinite(x).all():
        raise ValueError("non-finite activations")
    return torch.from_numpy(x.reshape(1, count, WIDTH)), start


def local_token(back, x, pos):
    return back(x, pos)[0, -1].argmax().item(), 0


def generate(prompt, front, predict, cached):
    prefix = list(prompt)
    traffic, times = 0, []
    for i in range(ANSWER):
        start = time.perf_counter_ns()
        pos = len(prefix) - 1 if cached and i else 0
        x = front(torch.tensor([prefix[pos:]]), pos)
        actual, nbytes = predict(x, pos)
        prefix.append(actual)
        times.append(time.perf_counter_ns() - start)
        traffic += nbytes
    return prefix[PROMPT:], traffic, times


def load_stage(stage, path):
    with np.load(path, allow_pickle=False) as shard:
        stage.load_state_dict({name: torch.from_numpy(shard[name]) for name in shard.files})
    return stage.eval()


@torch.inference_mode()
def worker(back_path, front_path=None):
    back = load_stage(Back(), back_path)
    front = load_stage(Front(), front_path) if front_path else None
    while True:
        if front is None:
            frame = read_frame(sys.stdin.buffer, back.position)
            if frame is None:
                return
            token, _ = local_token(back, *frame)
            reply = TOKEN.pack(token)
        else:
            raw = sys.stdin.buffer.read(QUESTION_IDS.size)
            if not raw:
                return
            prompt = QUESTION_IDS.unpack(raw)
            if max(prompt) >= len(WORDS):
                raise ValueError("invalid prompt")
            tokens, _, _ = generate(prompt, front, partial(local_token, back), True)
            reply = ANSWER_IDS.pack(*tokens)
        sys.stdout.buffer.write(reply)
        sys.stdout.buffer.flush()


def whole_request(prompt, proc, delay_ms):
    proc.stdin.write(QUESTION_IDS.pack(*prompt))
    proc.stdin.flush()
    tokens = ANSWER_IDS.unpack(read_exact(proc.stdout, ANSWER_IDS.size))
    if delay_ms:
        time.sleep(delay_ms / 1000)
    return list(tokens), QUESTION_IDS.size + ANSWER_IDS.size, []


def exchange(proc, x, position, size, delay_ms):
    data = x.numpy().astype(DTYPES[size], copy=False).tobytes()
    proc.stdin.write(HEADER.pack(position, x.size(1), size))
    proc.stdin.write(data)
    proc.stdin.flush()
    token, = TOKEN.unpack(read_exact(proc.stdout, TOKEN.size))
    if token >= len(WORDS):
        raise ValueError("invalid token")
    if delay_ms:
        # One extra wait for the entire round trip, including the first token.
        time.sleep(delay_ms / 1000)
    return token, len(data) + HEADER.size + TOKEN.size


def timing_us(values):
    return {"median": round(statistics.median(values) / 1000, 2),
            "p95": round(sorted(values)[math.ceil(len(values) * 0.95) - 1] / 1000, 2)}


@torch.inference_mode()
def benchmark(request, repeats, exchanges, wait_ms=0):
    first, decode, answers = [], [], []
    traffic = calls = 0
    for run in range(repeats + 1):  # first pass warms both processes
        for row in DATA.tolist():
            prompt = row[:PROMPT]
            start = time.perf_counter_ns()
            tokens, nbytes, timings = request(prompt)
            elapsed = time.perf_counter_ns() - start
            if tokens != row[PROMPT:]:
                raise ValueError("answer differs from expected token sequence")
            if run:
                answers.append(elapsed)
                traffic += nbytes
                calls += len(tokens)
                if timings:
                    first.append(timings[0])
                    decode.extend(timings[1:])
    result = {"checked_tokens": calls, "bytes_per_answer": traffic // len(answers),
              "exchanges_per_answer": exchanges, "injected_wait_ms_per_exchange": wait_ms,
              "answer_us": timing_us(answers)}
    if first:
        result.update(first_token_us=timing_us(first), decode_us=timing_us(decode))
    return result


@contextmanager
def launch(*paths):
    cmd = [sys.executable, "-I", "-B", __file__, "--worker", *map(str, paths)]
    with subprocess.Popen(cmd, stdin=subprocess.PIPE, stdout=subprocess.PIPE) as proc:
        try:
            yield proc
        finally:
            proc.stdin.close()
            try:
                proc.wait(timeout=10)
            except subprocess.TimeoutExpired:
                proc.kill()
                proc.wait()
                raise
        if proc.returncode:
            raise RuntimeError(f"worker exited with {proc.returncode}")


def run():
    front, back, parameters = train()
    results = {}
    repeats = 5
    for name, cached in (("local_full_prefix", False), ("local_cached", True)):
        results[name] = benchmark(partial(generate, front=front, predict=partial(local_token, back),
                                          cached=cached), repeats, 0)

    with tempfile.TemporaryDirectory() as folder:
        path = Path(folder) / "back.npz"
        np.savez(path, **{k: v.numpy() for k, v in back.state_dict().items()})
        del back
        # Only the last two blocks and the output head go to the split worker.
        with launch(path) as proc:
            for name, cached, size, wait_ms in (
                ("split_full_prefix_fp32", False, 4, 0),
                ("split_cached_fp32", True, 4, 0),
                ("split_cached_fp16", True, 2, 0),
                ("split_cached_fp16_wait_2ms", True, 2, 2),
                ("split_cached_fp16_wait_10ms", True, 2, 10),
            ):
                predict = partial(exchange, proc, size=size, delay_ms=wait_ms)
                request = partial(generate, front=front, predict=predict, cached=cached)
                results[name] = benchmark(request, repeats, ANSWER, wait_ms)
        # A new control worker runs the entire model for a full answer per request.
        front_path = Path(folder) / "front.npz"
        np.savez(front_path, **{k: v.numpy() for k, v in front.state_dict().items()})
        del request, predict, front
        with launch(path, front_path) as proc:
            for wait_ms in (0, 2, 10):
                name = "whole_cached" + (f"_wait_{wait_ms}ms" if wait_ms else "")
                request = partial(whole_request, proc=proc, delay_ms=wait_ms)
                results[name] = benchmark(request, repeats, 1, wait_ms)
    return {"torch": str(torch.__version__), "numpy": np.__version__, "seed": SEED,
            "transport": "local anonymous pipes", "device": "cpu", "threads_per_process": 1,
            "parameters": parameters, "hidden_width": WIDTH, "layers_per_stage": 2,
            "prompts": len(ROWS), "prompt_tokens": PROMPT, "repeats": repeats,
            "tokens_per_answer_including_eos": DATA.shape[1] - PROMPT,
            "example": " ".join(ROWS[7][PROMPT:-1]), "results": results}


if __name__ == "__main__":
    torch.set_num_threads(1)
    torch.set_num_interop_threads(1)
    if len(sys.argv) in (3, 4) and sys.argv[1] == "--worker":
        worker(*sys.argv[2:])
    elif len(sys.argv) == 1:
        # The report holds Vietnamese text; a Windows console defaults to cp1252,
        # and `python -I` ignores PYTHONUTF8/PYTHONIOENCODING.
        sys.stdout.reconfigure(encoding="utf-8")
        print(json.dumps(run(), ensure_ascii=False, indent=2))
    else:
        sys.exit("Run split_trial.py without arguments.")
