"""Draws a triangle that covers half of the image with the CUDA code of nvdiffrast. Needs a GPU."""
import nvdiffrast.torch as dr
import torch

corners = torch.tensor([[[-1.0, -1, 0, 1], [1, -1, 0, 1], [0, 1, 0, 1]]], device="cuda")
triangles = torch.tensor([[0, 1, 2]], dtype=torch.int32, device="cuda")
image, _ = dr.rasterize(dr.RasterizeCudaContext(), corners, triangles, [64, 64])
drawn = int((image[..., 3] > 0).sum())
print(f"{drawn} of {64 * 64} pixels drawn")
assert 1900 < drawn < 2200
