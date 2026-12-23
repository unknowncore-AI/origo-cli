"""Reproduce the angular sampling example in the CLI walkthrough."""
from math import radians, sin
from statistics import fmean


def scan(spacing, offset):
    angles = range(offset, 360, spacing)
    intensity = [sin(18 * radians(angle)) ** 2 for angle in angles]
    return max(intensity), fmean(intensity)


if __name__ == "__main__":
    print("I(θ) = sin²(18θ)\n")
    print("Grid   Offset    Peak    Mean")
    for grid, offset in [(10, 0), (10, 5), (5, 0), (2, 0), (1, 0)]:
        peak, mean = scan(grid, offset)
        print(f"{grid:2}°      {offset:2}°   {peak:.3f}   {mean:.3f}")
    print("\nExact over one revolution")
    print("Peak  1.000    Mean  0.500")
