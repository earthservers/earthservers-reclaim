#!/usr/bin/env python3
"""Wrap a planar-float SR model with packed 8-bit RGBA I/O for the media player.

The player's frames are RGBA u8 (stride-padded rows). A plain SR export takes
NCHW float32 RGB in [0,1] and returns the same at 2x, which forces two CPU
conversion loops per frame plus 3x larger host<->GPU copies (12 bytes/pixel of
f32 RGB instead of 4 bytes of RGBA). This script folds that layout/format work
into the ONNX graph itself, where the GPU does it for free:

    rgba  uint8 [1, h, w, 4]
      -> Cast f32 -> Slice RGB -> Transpose NCHW -> * 1/255
      -> <the original model>
      -> Transpose NHWC -> Clip [0,1] -> * 255 + 0.5 -> Floor
      -> Pad alpha = 255 -> Cast uint8
    rgba_out uint8 [1, oh, ow, 4]

Floor before the final Cast makes the values exact integers, so the result is
identical whether the runtime's float->uint8 cast truncates or rounds — and it
matches the CPU path's `(v.clamp(0,1) * 255 + 0.5) as u8`.

Models exported with float16 I/O (fp16 weights) work too: the wrapper casts to
float16 right before the model and back to float32 right after it, so the
pixel maths stays in float32 and the weights stay half size.

Usage: wrap_rgba8.py <in.onnx> <out.onnx>
Needs the `onnx` Python package only (no torch, no runtime).
"""
import sys

import onnx
from onnx import TensorProto, helper, numpy_helper
import numpy as np

IN_NAME = "rgba"
OUT_NAME = "rgba_out"


def main(src_path: str, dst_path: str) -> None:
    model = onnx.load(src_path)
    g = model.graph
    if len(g.input) != 1 or len(g.output) != 1:
        sys.exit(f"expected exactly 1 input and 1 output, got {len(g.input)}/{len(g.output)}")
    inner_in, inner_out = g.input[0].name, g.output[0].name
    floats = (TensorProto.FLOAT, TensorProto.FLOAT16)
    for vi, what in ((g.input[0], "input"), (g.output[0], "output")):
        if vi.type.tensor_type.elem_type not in floats:
            sys.exit(f"model {what} must be float32 or float16 (NCHW RGB in [0,1])")
    half_in = g.input[0].type.tensor_type.elem_type == TensorProto.FLOAT16
    half_out = g.output[0].type.tensor_type.elem_type == TensorProto.FLOAT16

    # Internal names for the original graph boundary.
    sr_in, sr_out = "_sr_in", "_sr_out"
    for n in g.node:
        n.input[:] = [sr_in if x == inner_in else x for x in n.input]
        n.output[:] = [sr_out if x == inner_out else x for x in n.output]

    def const(name, arr):
        return numpy_helper.from_array(np.asarray(arr), name)

    g.initializer.extend([
        const("_rgb_starts", np.array([0], np.int64)),
        const("_rgb_ends", np.array([3], np.int64)),
        const("_rgb_axes", np.array([3], np.int64)),
        const("_inv255", np.array(1.0 / 255.0, np.float32)),
        const("_zero", np.array(0.0, np.float32)),
        const("_one", np.array(1.0, np.float32)),
        const("_255", np.array(255.0, np.float32)),
        const("_half", np.array(0.5, np.float32)),
        const("_alpha_pads", np.array([0, 0, 0, 0, 0, 0, 0, 1], np.int64)),
        const("_alpha_value", np.array(255.0, np.float32)),
    ])

    # TensorRT only accepts a uint8 tensor as a network input that is cast to
    # float straight away (and as an output cast from float last) — any other
    # op on uint8 pushes the whole pre-processing off TensorRT. So: Cast first.
    pre = [
        helper.make_node("Cast", [IN_NAME], ["_in_f"], to=TensorProto.FLOAT),
        helper.make_node("Slice", ["_in_f", "_rgb_starts", "_rgb_ends", "_rgb_axes"], ["_rgb_f"]),
        helper.make_node("Transpose", ["_rgb_f"], ["_nchw"], perm=[0, 3, 1, 2]),
        helper.make_node("Mul", ["_nchw", "_inv255"], ["_sr_in_f32" if half_in else sr_in]),
    ]
    if half_in:
        pre.append(helper.make_node("Cast", ["_sr_in_f32"], [sr_in], to=TensorProto.FLOAT16))
    post = [helper.make_node("Cast", [sr_out], ["_sr_out_f32"], to=TensorProto.FLOAT)] if half_out else []
    post += [
        helper.make_node("Transpose", ["_sr_out_f32" if half_out else sr_out], ["_nhwc"], perm=[0, 2, 3, 1]),
        helper.make_node("Clip", ["_nhwc", "_zero", "_one"], ["_clipped"]),
        helper.make_node("Mul", ["_clipped", "_255"], ["_scaled"]),
        helper.make_node("Add", ["_scaled", "_half"], ["_biased"]),
        helper.make_node("Floor", ["_biased"], ["_rounded"]),
        helper.make_node("Pad", ["_rounded", "_alpha_pads", "_alpha_value"], ["_rgba_f"], mode="constant"),
        helper.make_node("Cast", ["_rgba_f"], [OUT_NAME], to=TensorProto.UINT8),
    ]
    nodes = pre + list(g.node) + post
    del g.node[:]
    g.node.extend(nodes)

    del g.input[:]
    g.input.append(helper.make_tensor_value_info(IN_NAME, TensorProto.UINT8, [1, "h", "w", 4]))
    del g.output[:]
    g.output.append(helper.make_tensor_value_info(OUT_NAME, TensorProto.UINT8, [1, "oh", "ow", 4]))

    # The opset must cover Clip/Pad with tensor inputs (>= 11) — the source
    # exports are opset 17, so just assert rather than convert.
    opset = next((o.version for o in model.opset_import if o.domain in ("", "ai.onnx")), 0)
    if opset < 13:
        sys.exit(f"source opset {opset} < 13; re-export the model at a newer opset")

    model.doc_string = (model.doc_string + "\n" if model.doc_string else "") + \
        "Wrapped by earthservers-reclaim scripts/aisr/wrap_rgba8.py: packed RGBA8 I/O."
    onnx.checker.check_model(model, full_check=True)
    onnx.save(model, dst_path)
    print(f"wrote {dst_path}: {IN_NAME} uint8[1,h,w,4] -> {OUT_NAME} uint8[1,oh,ow,4]")


if __name__ == "__main__":
    if len(sys.argv) != 3:
        sys.exit(__doc__)
    main(sys.argv[1], sys.argv[2])
