#!/usr/bin/env python3
"""Unit tests for the strixd multi-stream serving benchmark engine.

Adapted from MBufo tests/tools/serving_bench_test.py (MIT, see
THIRD_PARTY_NOTICES.md); no GPU/weights/network beyond patched urlopen.
"""

from __future__ import annotations

import io
import json
import os
import sys
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

REPO_ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(REPO_ROOT / "scripts"))

from strixd_verify import serving_bench  # noqa: E402

MBUFO_USAGE = {
    "prompt_tokens": 12,
    "completion_tokens": 2,
    "total_tokens": 14,
    "draft_tokens": 8,
    "draft_tokens_accepted": 4,
    "prompt_tokens_details": {"cached_tokens": 2},
    "mbufo": {
        "cache_hit": True,
        "prefill_tokens": 10,
        "prefill_ms": 20.0,
        "decode_ms": 10.0,
        "queue_ms": 1.0,
        "ttft_ms": 21.0,
        "mean_inter_token_ms": 5.0,
        "max_inter_token_ms": 6.0,
        "requested_logical_concurrency": 4,
        "physical_execution_width": 1,
        "execution_plan": "serial-fallback",
    },
}
OPENAI_USAGE = {"prompt_tokens": 12, "completion_tokens": 2, "total_tokens": 14}
LLAMA_TIMINGS = {
    "prompt_n": 10,
    "prompt_ms": 20.0,
    "cache_n": 2,
    "predicted_n": 2,
    "predicted_ms": 10.0,
    "draft_n": 8,
    "draft_n_accepted": 4,
}


class FakeResponse:
    status = 200

    def __init__(self, usage=None, timings=None, content=("one", " two")):
        usage = MBUFO_USAGE if usage is None else usage
        chunks = [
            {"choices": [{"index": 0, "delta": {"role": "assistant"}, "finish_reason": None}]}
        ]
        for part in content:
            chunks.append(
                {
                    "choices": [
                        {"index": 0, "delta": {"content": part}, "finish_reason": None}
                    ]
                }
            )
        final = {"choices": [], "usage": usage}
        if timings is not None:
            final["timings"] = timings
        chunks.append(final)
        self.lines = []
        for chunk in chunks:
            self.lines.extend([f"data: {json.dumps(chunk)}\n".encode(), b"\n"])
        self.lines.extend([b"data: [DONE]\n", b"\n"])

    def __enter__(self):
        return self

    def __exit__(self, *_args):
        return False

    def __iter__(self):
        return iter(self.lines)


FINGERPRINT = {"fingerprintId": "a" * 64, "canonical": {"gpu": "gfx1151"}}


def fake_urlopen(request, timeout):
    del timeout
    body = json.loads(request.data)
    assert body["stream"] is True
    assert body["stream_options"]["include_usage"] is True
    return FakeResponse(usage=OPENAI_USAGE, timings=LLAMA_TIMINGS)


class ServingBenchTests(unittest.TestCase):
    def test_percentile_distribution_and_concurrency_parser(self) -> None:
        self.assertEqual(serving_bench.percentile([1.0, 2.0, 3.0, 4.0], 0.5), 2.5)
        dist = serving_bench.distribution([None, 1.0, 2.0, 3.0])
        self.assertEqual(dist["minimum"], 1.0)
        self.assertEqual(dist["maximum"], 3.0)
        self.assertEqual(serving_bench.parse_concurrency_levels("1,2,4,2"), [1, 2, 4])
        with self.assertRaises(Exception):
            serving_bench.parse_concurrency_levels("0")

    def test_benchmark_openai_profile_reports_privacy_safe_schema(self) -> None:
        with patch.object(serving_bench.urllib.request, "urlopen", side_effect=fake_urlopen):
            report = serving_bench.run_benchmark(
                base_url="https://private.example",
                model="test-model",
                prompt="public benchmark prompt",
                workload_id="test-v1",
                max_tokens=2,
                temperature=0.0,
                concurrency_levels=[1, 2, 4],
                warmup_rounds=0,
                repetitions=1,
                timeout_seconds=5.0,
                fingerprint=serving_bench.load_fingerprint(None),
                source_revision="b" * 40,
                source_dirty=False,
                endpoint_profile="openai",
            )
        self.assertEqual(report["artifactType"], "servingBenchmark")
        self.assertEqual(report["benchmarkSchema"], "strixd.serving-benchmark.v1")
        self.assertEqual(sorted(report["results"]), ["c1", "c2", "c4"])
        self.assertEqual(report["fingerprintSource"], "unavailable")
        self.assertEqual(report["fingerprintId"], "0" * 64)
        self.assertIn("unavailable", report["canonical"])
        c4 = report["results"]["c4"]
        self.assertEqual(c4["stage"]["prefill_tokens_per_second"]["median"], 500.0)
        self.assertEqual(c4["stage"]["decode_tokens_per_second"]["median"], 200.0)
        self.assertEqual(c4["speculative"]["acceptance"], 0.5)
        self.assertEqual(c4["metricsSources"], ["llama_timings"])
        serialized = json.dumps(report)
        self.assertNotIn("public benchmark prompt", serialized)
        self.assertNotIn("private.example", serialized)
        self.assertNotIn("one two", serialized)
        self.assertNotIn("/home/", serialized)

    def test_fingerprint_file_and_fallback(self) -> None:
        fallback = serving_bench.load_fingerprint(None)
        self.assertEqual(fallback["fingerprintId"], "0" * 64)
        self.assertIn("diagnose", fallback["canonical"]["unavailable"])
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "fp.json"
            path.write_text(json.dumps(FINGERPRINT), encoding="utf-8")
            loaded = serving_bench.load_fingerprint(path)
            self.assertEqual(loaded["fingerprintId"], "a" * 64)
            self.assertEqual(loaded["source"], "file")
            missing_path = Path(tmp) / "missing.json"
            missing = serving_bench.load_fingerprint(missing_path)
            self.assertEqual(missing["fingerprintId"], "0" * 64)
            self.assertIn("FileNotFoundError", missing["canonical"]["unavailable"])
            self.assertNotIn(str(missing_path), json.dumps(missing))
            invalid_path = Path(tmp) / "invalid.json"
            invalid_path.write_text(
                json.dumps({"fingerprintId": "not-hex"}), encoding="utf-8"
            )
            invalid = serving_bench.load_fingerprint(invalid_path)
            self.assertEqual(invalid["fingerprintId"], "0" * 64)
            self.assertEqual(invalid["source"], "unavailable")
            self.assertIn("64-hex", invalid["canonical"]["unavailable"])
            self.assertNotIn(str(invalid_path), json.dumps(invalid))

    def test_request_profiles_sampling_auth_and_redaction(self) -> None:
        original = serving_bench.urllib.request.urlopen

        def request_with(fake, **overrides):
            serving_bench.urllib.request.urlopen = fake
            try:
                return serving_bench.run_request(
                    base_url="https://private.example",
                    model="test-model",
                    prompt="p",
                    max_tokens=2,
                    temperature=0.0,
                    timeout_seconds=5.0,
                    client_id="t",
                    concurrency=1,
                    repetition=0,
                    request_index=0,
                    **overrides,
                )
            finally:
                serving_bench.urllib.request.urlopen = original

        def openai_fake(request, timeout):
            del timeout
            return FakeResponse(usage=OPENAI_USAGE)

        plain = request_with(openai_fake, endpoint_profile="openai", cache_prompt=False)
        self.assertEqual(plain.metrics_source, "none")
        self.assertIsNone(plain.decode_ms)
        self.assertEqual(plain.prefill_tokens, 12)

        def llama_fake(request, timeout):
            del timeout
            body = json.loads(request.data)
            self.assertNotIn("cache_prompt", body)
            return FakeResponse(usage=OPENAI_USAGE, timings=LLAMA_TIMINGS)

        llama = request_with(llama_fake, endpoint_profile="openai")
        self.assertEqual(llama.metrics_source, "llama_timings")
        self.assertEqual(llama.decode_tokens_per_second, 200.0)
        self.assertEqual(llama.prefill_tokens_per_second, 500.0)
        self.assertEqual(llama.draft_tokens, 8)
        self.assertEqual(llama.draft_acceptance, 0.5)
        self.assertEqual(llama.cached_prompt_tokens, 2)
        self.assertTrue(llama.cache_hit)
        self.assertEqual(llama.server_inter_token_ms, 10.0)

        with self.assertRaisesRegex(RuntimeError, "incompatible schema"):
            request_with(llama_fake, endpoint_profile="mbufo")

        def mbufo_fake(request, timeout):
            del timeout
            return FakeResponse()

        mbufo = request_with(mbufo_fake, endpoint_profile="mbufo")
        self.assertEqual(mbufo.metrics_source, "mbufo")
        self.assertEqual(mbufo.execution_plan, "serial-fallback")

        def null_details(request, timeout):
            del timeout
            return FakeResponse(
                usage={
                    "prompt_tokens": 12,
                    "completion_tokens": 2,
                    "total_tokens": 14,
                    "prompt_tokens_details": None,
                }
            )

        null_details_obs = request_with(null_details, endpoint_profile="openai")
        self.assertEqual(null_details_obs.cached_prompt_tokens, 0)
        self.assertFalse(null_details_obs.cache_hit)

        def neutral(request, timeout):
            body = json.loads(request.data)
            self.assertEqual(body["temperature"], 0)
            self.assertEqual(body["top_p"], 1)
            self.assertEqual(body["frequency_penalty"], 0)
            self.assertEqual(body["presence_penalty"], 0)
            self.assertNotIn("repeat_penalty", body)
            self.assertNotIn("top_k", body)
            return openai_fake(request, timeout)

        request_with(neutral, endpoint_profile="openai")

        def neutral_mbufo(request, timeout):
            body = json.loads(request.data)
            self.assertEqual(body["temperature"], 0)
            self.assertEqual(body["repeat_penalty"], 1)
            self.assertEqual(body["top_k"], 0)
            self.assertEqual(body["min_p"], 0)
            return FakeResponse()

        request_with(neutral_mbufo, endpoint_profile="mbufo")

        for api_key in ("", "benchmark-test-secret"):
            with patch.dict(os.environ, {"OPENAI_API_KEY": api_key}):
                expected = f"Bearer {api_key}" if api_key else None

                def authenticated(request, timeout):
                    self.assertEqual(request.get_header("Authorization"), expected)
                    return openai_fake(request, timeout)

                observation = request_with(authenticated, endpoint_profile="openai")
                if api_key:
                    self.assertNotIn(api_key, json.dumps(observation.public()))

                def discovered(request, timeout):
                    self.assertEqual(request.get_header("Authorization"), expected)
                    return io.BytesIO(b'{"data":[{"id":"test-model"}]}')

                with patch.object(
                    serving_bench.urllib.request, "urlopen", side_effect=discovered
                ):
                    self.assertEqual(
                        serving_bench.discover_model("https://private.example", 5),
                        "test-model",
                    )

    def test_corpus_benchmark_exactness_and_suite_hash(self) -> None:
        with patch.object(serving_bench.urllib.request, "urlopen", side_effect=fake_urlopen):
            report = serving_bench.run_corpus_benchmark(
                base_url="https://private.example",
                model="test-model",
                cases=[
                    serving_bench.PromptCase("repeat", "repetitive", "red blue blue"),
                    serving_bench.PromptCase("json", "structured", "return JSON"),
                ],
                workload_id="test-corpus-v1",
                max_tokens=2,
                temperature=0.0,
                concurrency_levels=[1, 2],
                warmup_rounds=0,
                repetitions=1,
                timeout_seconds=5.0,
                fingerprint=FINGERPRINT,
                source_revision="c" * 40,
                source_dirty=False,
                suite_bytes=b"test suite",
                endpoint_profile="openai",
            )
        self.assertEqual(
            report["workload"]["suiteSha256"],
            serving_bench.hashlib.sha256(b"test suite").hexdigest(),
        )
        c2 = report["results"]["c2"]
        self.assertEqual(c2["requestCount"], 2)
        self.assertEqual(c2["completionExactness"]["exactRate"], 1.0)
        self.assertEqual(sorted(c2["categories"]), ["repetitive", "structured"])
        self.assertEqual(
            c2["cases"]["repeat"]["completionHashes"],
            [serving_bench.hashlib.sha256(b"one two").hexdigest()],
        )
        serialized = json.dumps(report)
        self.assertNotIn("red blue blue", serialized)
        self.assertNotIn("private.example", serialized)

    def test_corpus_record_workload_reps_uses_repetitions_not_round_count(self) -> None:
        with patch.object(serving_bench.urllib.request, "urlopen", side_effect=fake_urlopen):
            report = serving_bench.run_corpus_benchmark(
                base_url="https://private.example",
                model="test-model",
                cases=[
                    serving_bench.PromptCase("a", "cat", "prompt a"),
                    serving_bench.PromptCase("b", "cat", "prompt b"),
                    serving_bench.PromptCase("c", "cat", "prompt c"),
                ],
                workload_id="test-corpus-reps-v1",
                max_tokens=2,
                temperature=0.0,
                concurrency_levels=[1, 2],
                warmup_rounds=0,
                repetitions=1,
                timeout_seconds=5.0,
                fingerprint=FINGERPRINT,
                source_revision="e" * 40,
                source_dirty=False,
                suite_bytes=b"test suite",
                endpoint_profile="openai",
            )
        self.assertEqual(report["workload"]["reps"], 1)
        self.assertEqual(report["results"]["c1"]["roundCount"], 3)
        bodies = serving_bench.benchmark_record_bodies(report, engine="libosmos")
        self.assertEqual(
            {body["workload"]["concurrency"]: body["workload"]["reps"] for body in bodies},
            {1: 1, 2: 1},
        )

    def test_capacity_warning_and_atomic_write(self) -> None:
        warnings: list[str] = []
        summary = {"logicalConcurrency": [1]}
        serving_bench._warn_capacity(warnings, 4, summary)
        self.assertEqual(len(warnings), 1)
        self.assertIn("exceeded", warnings[0])
        with tempfile.TemporaryDirectory() as tmp:
            target = Path(tmp) / "artifact.json"
            serving_bench.atomic_json(target, {"b": 1, "a": 2})
            self.assertEqual(json.loads(target.read_text(encoding="utf-8")), {"a": 2, "b": 1})
            leftovers = [p for p in Path(tmp).iterdir() if p.name.startswith(".")]
            self.assertEqual(leftovers, [])

    def test_benchmark_record_bodies_map_to_s37_identity(self) -> None:
        with patch.object(serving_bench.urllib.request, "urlopen", side_effect=fake_urlopen):
            report = serving_bench.run_benchmark(
                base_url="https://private.example",
                model="test-model",
                prompt="prompt text",
                workload_id="test-v1",
                max_tokens=2,
                temperature=0.0,
                concurrency_levels=[1, 2],
                warmup_rounds=0,
                repetitions=1,
                timeout_seconds=5.0,
                fingerprint=FINGERPRINT,
                source_revision="d" * 40,
                source_dirty=False,
                endpoint_profile="openai",
            )
        bodies = serving_bench.benchmark_record_bodies(
            report, engine="libosmos", recipe_id="libosmos/test", route="test-route"
        )
        self.assertEqual(len(bodies), 2)
        for body in bodies:
            self.assertEqual(body["engine"], "libosmos")
            self.assertEqual(body["outcome"], "ok")
            self.assertFalse(body["heuristic"])
            workload = body["workload"]
            for key in (
                "kind",
                "prompt_tokens",
                "depth",
                "sampler",
                "concurrency",
                "reps",
            ):
                self.assertIn(key, workload)
            self.assertEqual(workload["kind"], "chat-stream")
            self.assertIn("decode_tok_s", body)
            self.assertIn("benchmarkSchema", body["report_json"])
            self.assertNotIn("prompt text", body["report_json"])
        only_c2 = serving_bench.benchmark_record_bodies(
            report, engine="libosmos", concurrency=2
        )
        self.assertEqual([b["workload"]["concurrency"] for b in only_c2], [2])
        with self.assertRaises(ValueError):
            serving_bench.benchmark_record_bodies(report, engine="x", outcome="bogus")


if __name__ == "__main__":
    unittest.main()
