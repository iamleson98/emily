"""Export the Japanese pronunciation scorer to int8 ONNX (how `models/ja-scorer` was made).

Prototype tooling (Python, never shipped). Needs torch, transformers, onnx, onnxscript and
onnxruntime in a throwaway venv, and the Hugging Face model
`vumichien/wav2vec2-large-xlsr-japanese-hiragana` (Apache-2.0) downloaded into MODEL_DIR:

    python -I tools/pronounce-ja/export.py MODEL_DIR

It writes MODEL_DIR/model.int8.onnx (about 320 MB). Emily needs that file and MODEL_DIR/vocab.json
in `~/Library/Application Support/emily/models/ja-scorer/`.
"""
import pathlib
import sys

import torch
from onnxruntime.quantization import QuantType, quantize_dynamic
from transformers import Wav2Vec2ForCTC

d = pathlib.Path(sys.argv[1]).expanduser()
net = Wav2Vec2ForCTC.from_pretrained(str(d)).eval()
x = torch.zeros(1, 32000)
out = d / "model.onnx"
torch.onnx.export(net, (x,), str(out), input_names=["input_values"], output_names=["logits"],
                  dynamic_axes={"input_values": {1: "samples"}, "logits": {1: "frames"}},
                  opset_version=17, dynamo=False)
quantize_dynamic(str(out), str(d / "model.int8.onnx"), weight_type=QuantType.QUInt8, per_channel=True)
out.unlink()
for f in d.glob("model.int8.onnx*"):
    print(f, f.stat().st_size / 1e6, "MB")
