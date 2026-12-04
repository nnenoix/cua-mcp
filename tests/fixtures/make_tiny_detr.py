"""Writes tiny-detr.onnx and tiny-detr-fp16.onnx: stand-in DETR-style detectors for the tests of
src/vision/detect.rs and for `cua-bench detect`. Input pixel_values [1,3,32,32]; outputs logits [1,2,2]
and pred_boxes [1,2,4]. The head is linear on the channel means: query 0 (cx 0.25) has logits
[-5, 10 * mean red - 5], so a red picture makes it a find of class 1 and a black one does not; query 1
(cx 0.75) has logits [-4, -6] and stays weak. The ONNX protobuf is written by hand, so only the standard
library is needed and the bytes are the same on every run. Run: python -I make_tiny_detr.py [out_dir]"""

import pathlib
import struct
import sys

FLOAT, INT64, FLOAT16 = 1, 7, 10
PACK = {FLOAT: "f", FLOAT16: "e", INT64: "q"}
ATTR_INT, ATTR_INTS = 2, 7
IR_VERSION, OPSET = 8, 17


def varint(n):
    n &= (1 << 64) - 1
    out = bytearray()
    while n > 0x7F:
        out.append(n & 0x7F | 0x80)
        n >>= 7
    out.append(n)
    return bytes(out)


def int_field(field, n):
    return varint(field << 3) + varint(n)


def bytes_field(field, b):
    return varint(field << 3 | 2) + varint(len(b)) + b


def str_field(field, s):
    return bytes_field(field, s.encode())


def tensor(name, elem, dims, values):
    """TensorProto: dims 1, data_type 2, name 8, raw_data 9 (little-endian)."""
    raw = struct.pack("<%d%s" % (len(values), PACK[elem]), *values)
    return b"".join(int_field(1, d) for d in dims) + int_field(2, elem) + str_field(8, name) + bytes_field(9, raw)


def attr_int(name, v):
    """AttributeProto: name 1, i 3, type 20."""
    return str_field(1, name) + int_field(3, v) + int_field(20, ATTR_INT)


def attr_ints(name, values):
    """AttributeProto: name 1, ints 8 (unpacked, as proto2 writes them), type 20."""
    return str_field(1, name) + b"".join(int_field(8, v) for v in values) + int_field(20, ATTR_INTS)


def node(op, inputs, output, attrs=()):
    """NodeProto: input 1, output 2, name 3, op_type 4, attribute 5."""
    return (
        b"".join(str_field(1, i) for i in inputs)
        + str_field(2, output)
        + str_field(3, output)
        + str_field(4, op)
        + b"".join(bytes_field(5, a) for a in attrs)
    )


def value_info(name, elem, dims):
    """ValueInfoProto name 1, type 2 > TypeProto tensor_type 1 > elem_type 1, shape 2 > dim 1 > dim_value 1."""
    shape = b"".join(bytes_field(1, int_field(1, d)) for d in dims)
    return str_field(1, name) + bytes_field(2, bytes_field(1, int_field(1, elem) + bytes_field(2, shape)))


def model(elem):
    w_logits = [0.0, 10.0, 0.0, 0.0] + [0.0] * 8
    b_logits = [-5.0, -5.0, -4.0, -6.0]
    b_boxes = [0.25, 0.5, 0.1, 0.2, 0.75, 0.5, 0.1, 0.2]
    initializers = [
        tensor("w_logits", elem, [3, 4], w_logits),
        tensor("b_logits", elem, [4], b_logits),
        tensor("w_boxes", elem, [3, 8], [0.0] * 24),
        tensor("b_boxes", elem, [8], b_boxes),
        tensor("logits_shape", INT64, [3], [1, 2, 2]),
        tensor("boxes_shape", INT64, [3], [1, 2, 4]),
    ]
    nodes = [
        node("ReduceMean", ["pixel_values"], "means", [attr_ints("axes", [2, 3]), attr_int("keepdims", 0)]),
        node("MatMul", ["means", "w_logits"], "logits_mm"),
        node("Add", ["logits_mm", "b_logits"], "logits_flat"),
        node("Reshape", ["logits_flat", "logits_shape"], "logits"),
        node("MatMul", ["means", "w_boxes"], "boxes_mm"),
        node("Add", ["boxes_mm", "b_boxes"], "boxes_flat"),
        node("Reshape", ["boxes_flat", "boxes_shape"], "pred_boxes"),
    ]
    # GraphProto: node 1, name 2, initializer 5, input 11, output 12.
    graph = (
        b"".join(bytes_field(1, n) for n in nodes)
        + str_field(2, "tiny_detr")
        + b"".join(bytes_field(5, t) for t in initializers)
        + bytes_field(11, value_info("pixel_values", elem, [1, 3, 32, 32]))
        + bytes_field(12, value_info("logits", elem, [1, 2, 2]))
        + bytes_field(12, value_info("pred_boxes", elem, [1, 2, 4]))
    )
    # ModelProto: ir_version 1, producer_name 2, graph 7, opset_import 8 > domain 1, version 2.
    return int_field(1, IR_VERSION) + str_field(2, "make_tiny_detr") + bytes_field(7, graph) + bytes_field(8, str_field(1, "") + int_field(2, OPSET))


def main():
    out = pathlib.Path(sys.argv[1]) if len(sys.argv) > 1 else pathlib.Path(__file__).parent
    for name, elem in (("tiny-detr.onnx", FLOAT), ("tiny-detr-fp16.onnx", FLOAT16)):
        (out / name).write_bytes(model(elem))
        print(name, (out / name).stat().st_size, "bytes")


if __name__ == "__main__":
    main()
