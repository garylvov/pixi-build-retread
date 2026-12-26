"""Runs a compiled operator of mmcv, and checks that its CUDA code was compiled too. Needs no GPU."""
import mmdet3d.models
import torch
from mmcv.ops import get_compiling_cuda_version, nms

boxes = torch.tensor([[0.0, 0, 10, 10], [1, 1, 11, 11], [50, 50, 60, 60]])
kept = nms(boxes, torch.tensor([0.9, 0.8, 0.7]), iou_threshold=0.5)[1].tolist()
assert kept == [0, 2], kept
cuda = get_compiling_cuda_version()
print(f"mmdet3d {mmdet3d.__version__} with operators of mmcv compiled for CUDA {cuda}")
assert cuda.startswith("12."), cuda
