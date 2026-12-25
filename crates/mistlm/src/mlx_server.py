"""Runs the pinned MLX-LM server for `mistl lm --device mlx`.

mlx_lm.server has no API key, loads whatever model a request names, fetches
image URLs and logs request bodies it cannot parse. This wrapper serves one
local model to holders of the session key and turns all of that off. mistl
starts it with an empty environment; the key is in MISTLM_API_KEY.
"""

import hmac
import json
import logging
import os
import sys
import threading
import time
import traceback

# The parent before the slow imports: it may be gone after them.
PARENT = os.getppid()
SITE, MODEL, ALIAS, CONTEXT, SLOTS, DEVICE = sys.argv[1:7]
CONTEXT, SLOTS = int(CONTEXT), int(SLOTS)
KEY = os.environ.pop("MISTLM_API_KEY")
sys.path.insert(0, SITE)
os.environ.update(
    HF_HUB_OFFLINE="1",
    TRANSFORMERS_OFFLINE="1",
    HF_HUB_DISABLE_TELEMETRY="1",
    # Nothing may be read from, or written to, the user's own cache.
    HF_HOME=os.path.join(MODEL, "no-hub-cache"),
)
# Its messages can contain request bodies.
logging.disable(logging.CRITICAL)


def watch(alive=lambda: True):
    """End with mistl, also after a `kill -9` of it, and with the generator."""
    while alive():
        if os.getppid() != PARENT:
            os._exit(1)
        time.sleep(0.5)
    print("The generation thread ended.", file=sys.stderr, flush=True)
    os._exit(1)


threading.Thread(target=watch, daemon=True).start()

import mlx.core as mx  # noqa: E402
from mlx_lm import server  # noqa: E402
from mlx_lm.generate import maybe_set_recommended_wired_limit  # noqa: E402


def no_download(*_args, **_kwargs):
    raise ValueError("Image URLs are not supported.")


server.urlopen = no_download


class Generator(server.ResponseGenerator):
    def _run_generate(self):
        try:
            self._generate()
        except BaseException:
            traceback.print_exc()
            self._generation_failed = True

    def _tokenize(self, tokenizer, request, args):
        result = super()._tokenize(tokenizer, request, args)
        used = len(result[0])
        if used >= CONTEXT:
            raise ValueError(
                f"The request ({used} tokens) exceeds the available context size "
                f"({CONTEXT} tokens)"
            )
        # Both callers read max_tokens only after this.
        args.max_tokens = min(args.max_tokens, CONTEXT - used)
        return result


class Handler(server.APIHandler):
    routes = ("/v1/chat/completions", "/v1/completions")

    def log_message(self, *_args):
        pass

    def _set_cors_headers(self):
        pass

    def _set_completion_headers(self, status_code=200):
        # Upstream answers 404 to every request it cannot serve.
        if status_code == 404 and self.command == "POST" and self.path in self.routes:
            status_code = 400
        super()._set_completion_headers(status_code)

    def reply(self, status, value):
        body = json.dumps(value).encode()
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def authorized(self):
        given = self.headers.get("Authorization", "").encode()
        if hmac.compare_digest(given, f"Bearer {KEY}".encode()):
            return True
        self.reply(401, {"error": {"message": "Invalid API key", "code": 401}})
        return False

    def do_OPTIONS(self):
        self.reply(403, {"error": {"message": "Not allowed", "code": 403}})

    def do_GET(self):
        if not self.authorized():
            return
        if self.path in ("/v1/models", f"/v1/models/{ALIAS}"):
            model = {"id": ALIAS, "object": "model", "owned_by": "mistl"}
            one = self.path != "/v1/models"
            self.reply(200, model if one else {"object": "list", "data": [model]})
        elif self.path == "/health":
            self.handle_health_check()
        else:
            self.reply(404, {"error": {"message": "Not found", "code": 404}})

    def do_POST(self):
        if not self.authorized():
            return
        if self.path not in self.routes:
            self.reply(404, {"error": {"message": "Not found", "code": 404}})
            return
        self.started = time.perf_counter()
        self.first = None
        super().do_POST()

    def validate_model_parameters(self):
        super().validate_model_parameters()
        # One model per session, whatever the request names.
        self.requested_model = self.requested_draft_model = "default_model"
        self.adapter = None

    def generate_response(self, *args, **kwargs):
        if self.first is None:
            self.first = time.perf_counter()
        response = super().generate_response(*args, **kwargs)
        response["model"] = ALIAS
        for choice in response["choices"]:
            for key in ("delta", "message"):
                part = choice.get(key)
                # The name mistl and llama-server use.
                if part and "reasoning" in part:
                    part["reasoning_content"] = part.pop("reasoning")
        return response

    def completion_usage_response(self, prompt=0, completion=0, cached=None):
        response = super().completion_usage_response(prompt, completion, cached)
        response["model"] = ALIAS
        first = self.first or time.perf_counter()
        prompt -= cached or 0
        # The first token belongs to the prompt time.
        rates = (
            ("prompt", prompt, first - self.started),
            ("predicted", completion - 1, time.perf_counter() - first),
        )
        response["timings"] = {}
        for name, count, seconds in rates:
            if count > 0 and seconds > 0:
                response["timings"] |= {
                    f"{name}_n": count,
                    f"{name}_ms": seconds * 1000,
                    f"{name}_per_second": count / seconds,
                }
        return response


def main():
    if DEVICE == "cpu":  # only for tests on machines without Metal
        mx.set_default_device(mx.cpu)
        mx.disable_compile()  # would need a C++ compiler
    elif not mx.metal.is_available():
        sys.exit("MLX found no Metal GPU it can use.")
    else:
        maybe_set_recommended_wired_limit()

    options = server.argparse.Namespace(
        model=MODEL,
        adapter_path=None,
        draft_model=None,
        num_draft_tokens=0,
        trust_remote_code=False,
        chat_template="",
        use_default_chat_template=False,
        # The defaults of llama-server, except that thinking is off.
        temp=0.8,
        top_p=0.95,
        top_k=40,
        min_p=0.05,
        max_tokens=CONTEXT,
        chat_template_args={"enable_thinking": False},
        decode_concurrency=SLOTS,
        prompt_concurrency=SLOTS,
        prefill_step_size=2048,
        prompt_cache_size=SLOTS,
        prompt_cache_bytes=None,
        kv_bits=None,
        kv_group_size=64,
        quantized_kv_start=0,
        pipeline=False,
        allowed_origins=[],
    )
    provider = server.ModelProvider(options)
    generator = Generator(provider, server.LRUPromptCache(SLOTS))
    # model_key is set after the weights are there.
    while provider.model_key is None or provider.model is None:
        if not generator.generation_available():
            os._exit(1)
        time.sleep(0.02)
    threading.Thread(
        target=watch, args=(generator.generation_available,), daemon=True
    ).start()

    info = mx.device_info() if DEVICE != "cpu" else {}
    state = {
        "gpu": info.get("device_name", "CPU"),
        "layers": len(provider.model.layers),
        "bytes": mx.get_active_memory(),
    }
    httpd = server.ThreadingHTTPServer(
        ("127.0.0.1", 0),
        lambda *args: Handler(generator, *args, system_fingerprint="mlx"),
    )
    print("mistl-mlx: " + json.dumps(state), flush=True)
    print(f"listening on http://127.0.0.1:{httpd.server_port}", flush=True)
    httpd.serve_forever()


main()
