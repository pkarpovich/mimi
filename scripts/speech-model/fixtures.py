import sys

import numpy as np
import onnx
import torch
from onnx import TensorProto, helper

from gigaam.preprocess import FeatureExtractor

out = sys.argv[1]
rate, seconds = 16000, 2
t = np.arange(rate * seconds) / rate
chirp = 0.3 * np.sin(2 * np.pi * (100 * t + (7000 - 100) / (2 * seconds) * t * t))
noise = 0.05 * np.random.default_rng(20261210).standard_normal(len(t))
signal = (chirp + noise).astype("<f4")
signal[12800:16000] = 0.0
signal.tofile(f"{out}/signal.f32")
extractor = FeatureExtractor(
    sample_rate=16000, features=64, win_length=320, hop_length=160, n_fft=320,
    center=False, mel_scale="htk", mel_norm=None, lowfreq=0, highfreq=8000,
)
with torch.inference_mode():
    mel = extractor.featurizer(torch.from_numpy(signal)[None])[0]
mel.numpy().T.astype("<f4").tofile(f"{out}/mel.f32")

graph = helper.make_graph(
    [helper.make_node("Add", ["a", "one"], ["next_a"])],
    "echo",
    [helper.make_tensor_value_info("a", TensorProto.FLOAT, [1, "n"])],
    [helper.make_tensor_value_info("next_a", TensorProto.FLOAT, [1, "n"])],
    [helper.make_tensor("one", TensorProto.FLOAT, [1], [1.0])],
)
model = helper.make_model(graph, opset_imports=[helper.make_opsetid("", 17)], ir_version=9)
onnx.checker.check_model(model)
onnx.save(model, f"{out}/echo.onnx")
