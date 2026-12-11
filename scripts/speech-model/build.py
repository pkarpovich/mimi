import hashlib
import json
import os
import random
import shutil
import sys
import urllib.request

import numpy as np
import soundfile
import torch

import gigaam
from gigaam.onnx_utils import OnnxGigaAMStreaming, load_onnx

CHECKPOINT = "3b44d3f09af3619e5a36efa86debc2807158e077457d41f683b9155ca7bd5f19"
VOCABULARY = "73b3f2e0d0eca5d15cf153d5611108ac8f3552926c2c58df16679ec6829a2c3d"
PREFIX = "v4_rnnt_dynamic"
FILES = {
    "stream_frontend.onnx": f"{PREFIX}_stream_frontend.onnx",
    "stream_step.onnx": f"{PREFIX}_stream_step.onnx",
    "decoder.onnx": f"{PREFIX}_e2e_decoder.onnx",
    "joint.onnx": f"{PREFIX}_e2e_joint.onnx",
}
PACKET = 10240


def fail(message):
    sys.exit(f"speech-model: {message}")


def fetch(url, path):
    digest = hashlib.sha256()
    os.makedirs(os.path.dirname(path))
    with urllib.request.urlopen(url) as source, open(path + ".part", "wb") as file:
        for block in iter(lambda: source.read(1 << 20), b""):
            digest.update(block)
            file.write(block)
    if digest.hexdigest() != CHECKPOINT:
        fail(f"the checkpoint is {digest.hexdigest()}, not the one this script was written for")
    os.rename(path + ".part", path)


def join(vocab, tokens):
    return "".join(" ⁇ " if token == 0 else vocab[token] for token in tokens).replace("▁", " ")


def main():
    work, commit, out = sys.argv[1:4]
    torch.set_num_threads(2)
    models, export = os.path.join(work, "models"), os.path.join(work, "onnx")
    fetch(f"{gigaam._URL_DIR}/v4_rnnt.ckpt", os.path.join(models, "v4_rnnt.ckpt"))
    stream = gigaam.load_model("v4_rnnt", streaming=True, future_context_ms=160, download_root=models, device="cpu")
    os.makedirs(export)
    stream.to_onnx(export)
    manifest = json.load(open(os.path.join(export, "streaming.json")))

    sessions, cfg = load_onnx(export, PREFIX, num_threads=2)
    runner = OnnxGigaAMStreaming(cfg, sessions, future_context_ms=640, word_timestamps=False)
    tokenizer = runner._decoders["e2e"][1].tokenizer
    model = tokenizer.model
    size = len(tokenizer)
    vocab = [model.id_to_piece(i) for i in range(size)]
    if size != 1024:
        fail(f"the vocabulary has {size} pieces, not 1024")
    for i, piece in enumerate(vocab):
        if model.is_byte(i) or model.is_control(i) or model.is_unknown(i) != (i == 0) or "\n" in piece or piece == "":
            fail(f"piece {i} is not a plain piece")
    listing = "\n".join(vocab) + "\n"
    if hashlib.sha256(listing.encode()).hexdigest() != VOCABULARY:
        fail("the vocabulary is not the one this script was written for")
    dice = random.Random(1)
    for _ in range(2000):
        tokens = [dice.randrange(size) for _ in range(dice.randrange(1, 40))]
        if join(vocab, tokens).lstrip(" ") != model.decode(tokens):
            fail(f"joining pieces differs from the tokenizer for {tokens}")

    parts = []
    for name, pause in (("ru.wav", 32000), ("en.wav", 8000)):
        part, rate = soundfile.read(os.path.join(work, name), dtype="float32")
        if rate != 16000 or part.ndim != 1:
            fail(f"{name} is not 16 kHz mono")
        parts += [part, np.zeros(pause, dtype="float32")]
    wave = np.concatenate(parts).astype("<f4")
    state = runner.decoder_states["e2e"]
    text = ""
    for start in range(0, len(wave), PACKET):
        text += runner.transcribe_partial(torch.from_numpy(wave[start : start + PACKET]))["e2e"].text
    text += runner.flush()["e2e"].text
    tokens, frames = list(map(int, state.tokens)), list(map(int, state.frames))
    if not tokens or join(vocab, tokens).lstrip(" ") != text:
        fail("the clip gives no text, or a text the pieces do not join to")

    os.makedirs(os.path.join(out, "parity"))
    files = {}
    for name, source in FILES.items():
        shutil.copyfile(os.path.join(export, source), os.path.join(out, name))
    with open(os.path.join(out, "vocab.txt"), "w", encoding="utf-8") as file:
        file.write(listing)
    for name in [*FILES, "vocab.txt"]:
        files[name] = {"bytes": os.path.getsize(os.path.join(out, name))}
    wave.tofile(os.path.join(out, "parity", "clip.f32"))
    with open(os.path.join(out, "parity", "tokens.json"), "w", encoding="utf-8") as file:
        json.dump({"tokens": tokens, "frames": frames, "text": text}, file, ensure_ascii=False)
    with open(os.path.join(out, "manifest.json"), "w", encoding="utf-8") as file:
        json.dump(
            {
                "format": 1,
                "frontend_states": [state["shape"] for state in manifest["frontend"]["states"]],
                "states": [state["shape"] for state in manifest["states"]],
                "files": files,
                "source": {"exporter": commit, "checkpoint_sha256": CHECKPOINT, "torch": torch.__version__},
            },
            file,
            indent=1,
        )
    print(f"speech-model: {len(tokens)} tokens on the clip, {sum(entry['bytes'] for entry in files.values()) >> 20} MB")


main()
