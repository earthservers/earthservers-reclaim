# AI upscaler model

The Enhance "AI" mode runs **2x-HFA2kAVCCompact** by Helaman (Phhofm), a 2x
SRVGGNetCompact model (the compact video architecture from Real-ESRGAN),
trained to clean up H.264 compression while upscaling. It runs in real time
at 480p on an RTX 4060 Ti, with about the same per-frame cost as the
Real-ESRGAN model used before 1.2.8, and keeps faces and fabric looking
natural instead of painted.

| File | What it is | Input | Output |
| --- | --- | --- | --- |
| `hfa2kavc-x2-rgba8.onnx` (installed) | The author's fp16 export with packed 8-bit RGBA I/O added | `rgba` uint8 `1xHxWx4` | `rgba_out` uint8 `1x(2H)x(2W)x4`, alpha 255 |
| `hfa2kavc-x2.onnx` (reference) | The author's fp32 export, unmodified | `input` float32 `1x3xHxW`, RGB in [0,1] | float32 `1x3x(2H)x(2W)` |

The reference file is kept so the RGBA8 file can be checked against it
(`rgba8_model_matches_planar_model` in `crates/earth-media/src/aisr.rs`).

## Credit and license

"2x-HFA2kAVCCompact" by Helaman (Phhofm), licensed under
[CC BY 4.0](https://creativecommons.org/licenses/by/4.0/).

- Source: <https://github.com/Phhofm/models/releases/tag/2xHFA2kAVCCompact>
  (also listed at <https://openmodeldb.info/models/2x-HFA2kAVCCompact>)
- `hfa2kavc-x2.onnx` is `2xHFA2kAVCCompact_fp32_opset17.onnx`, unmodified
  (sha256 `b29fd3d80e73554decd88136ac822cb0b93d66760eb135cf268624e2825231c7`).
- `hfa2kavc-x2-rgba8.onnx` is **modified**: it is
  `2xHFA2kAVCCompact_fp16_opset17.onnx`
  (sha256 `de5aa4b5007364ab09f68b7ba102803327800f9666b305bf32ff311f8235b7a4`)
  with an input/output wrapper added by `scripts/aisr/wrap_rgba8.py`. The
  weights are unchanged.

The network architecture is SRVGGNetCompact from
[Real-ESRGAN](https://github.com/xinntao/Real-ESRGAN) by Xintao Wang
(BSD 3-Clause).

## Regenerating the RGBA8 file

The wrapper moves the pixel packing into the graph: cast, channel slice,
transpose and scale on the way in, then clamp, round, alpha pad and cast on
the way out. That puts the format conversion on the GPU and cuts transfers to
a quarter, about 20% faster per frame. fp16 models are cast at the model
boundary, so the pixel maths stays in float32.

```bash
python3 -m pip install onnx          # any recent release, opset >= 13 needed
curl -LO https://github.com/Phhofm/models/releases/download/2xHFA2kAVCCompact/2xHFA2kAVCCompact_fp16_opset17.onnx
python3 scripts/aisr/wrap_rgba8.py 2xHFA2kAVCCompact_fp16_opset17.onnx \
    resources/aisr/hfa2kavc-x2-rgba8.onnx
```

`wrap_rgba8.py` works for any one-input, one-output float32 or float16 NCHW
2x model. A different model needs its own file name, both here and in
`MODELS` in `aisr.rs`. The TensorRT engine cache is keyed on the file name
and graph layout, not the weights, so a model replaced in place under the old
name could reuse the old model's engine until `trt-cache/` is cleared.

## Runtime

- `scripts/install-ai-upscaler.sh` installs the RGBA8 file to
  `~/.earthreclaim/aisr/` (or `$EARTH_AISR_DIR`), together with
  onnxruntime-gpu, the CUDA userland and TensorRT 10. An NVIDIA GPU is
  required. Installs from before 1.2.8 have the Real-ESRGAN model
  (`realesr-x2.onnx`), which the player still uses until this file is added.
- The model runs as an fp16 **TensorRT** engine, with CUDA as the fallback
  for anything TensorRT declines. `EARTH_AISR_TRT=off` forces CUDA only. The
  first AI engage builds the engine and caches it in
  `~/.earthreclaim/aisr/trt-cache/`.
- At startup the player times the model once and, per video, sizes the AI
  input so a frame fits in about 75% of the frame interval. Sources too big
  for that are shrunk before the model (still at least 1.5x net), and if
  even that misses the budget the player uses FSR instead.
