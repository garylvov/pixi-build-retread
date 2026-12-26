"""Fit a line: python -m my_project DEVICE"""
import sys

import numpy as np
import torch
from tqdm import tqdm

x = torch.tensor(np.linspace(-1, 1, 100, dtype=np.float32), device=sys.argv[1])
slope = torch.zeros((), device=sys.argv[1], requires_grad=True)
for _ in tqdm(range(100)):
    loss = ((slope * x - 3 * x) ** 2).mean()
    loss.backward()
    with torch.no_grad():
        slope -= slope.grad
        slope.grad = None
if abs(slope.item() - 3) > 0.01:
    sys.exit(f"the slope is {slope.item()}, not 3")
print(f"works on {sys.argv[1]}, torch {torch.__version__}")
