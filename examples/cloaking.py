"""A finite cylindrical cloak. Run with Python 3 on Linux, no model required.

All lengths are in free-space wavelengths. The time convention is exp(-iωt).
The conducting core enforces Ez=0. This is a reference calculation for the
open research objective in cloaking.md, independent of any model response.
"""
import cmath
import ctypes
from functools import lru_cache
import json
from math import cos, hypot, log, log10, pi, sin
from pathlib import Path
import sys

a, b, delta = 3.0, 6.0, 0.1
k = 2 * pi
power = log(b / delta) / log(b / a)
linear_peak = a * (b - delta) / (delta * (b - a))

# Use the platform's integer-order Bessel functions without a Python dependency.
libm = ctypes.CDLL("libm.so.6")
jn, yn = libm.jn, libm.yn
for function in (jn, yn):
    function.argtypes = [ctypes.c_int, ctypes.c_double]
    function.restype = ctypes.c_double


def hankel(m, z):
    return complex(jn(m, z), yn(m, z))


def modes(radius, order):
    z = k * radius
    return [-jn(m, z) / hankel(m, z) for m in range(order + 1)]


def width(coeff):
    return 4 / k * sum((1 if m == 0 else 2) * abs(c)**2 for m, c in enumerate(coeff))


def angular(coeff, theta):
    # Differential scattering width, per radian. θ=0 is forward.
    amp = coeff[0] + 2 * sum(c * cos(m * theta) for m, c in enumerate(coeff[1:], 1))
    return 2 / (pi * k) * abs(amp)**2


def virtual(r, profile):
    if r >= b:
        return r
    if profile == "linear":
        return delta + (r - a) * (b - delta) / (b - a)
    return b * (r / b)**power


def total_field(coeff, profile):
    @lru_cache(maxsize=16384)
    def radial(r):
        z = k * virtual(r, profile)
        return z, [c * (1j**m) * hankel(m, z) for m, c in enumerate(coeff)]

    def field(x, y):
        r = hypot(x, y)
        if r < a:
            return 0j
        z, terms = radial(r)
        u = x / r
        # Chebyshev recurrence for cos(mθ).
        prev, curr, scattered = 1., u, terms[0]
        for c in terms[1:]:
            scattered += 2 * c * curr
            prev, curr = curr, 2 * u * curr - prev
        return cmath.exp(1j * z * u) + scattered
    return field


def ray_y(x, impact, profile):
    # Pull a straight virtual ray back to physical space. Rays with
    # |impact| <= delta meet the virtual conductor and are excluded.
    if hypot(x, impact) >= b:
        return impact
    lo, hi = a, b
    for _ in range(46):
        r = (lo + hi) / 2
        if (x / r)**2 + (impact / virtual(r, profile))**2 > 1:
            lo = r
        else:
            hi = r
    return impact * r / virtual(r, profile)


def table(root, name, header, rows):
    with (root / name).open("w", encoding="utf-8", newline="") as f:
        print(*header, sep=",", file=f)
        for row in rows:
            print(*row, sep=",", file=f)


def calculate(root):
    bare, shell = modes(a, 44), modes(delta, 16)
    base, reduced = width(bare), width(shell)
    gain = 10 * log10(base / reduced)
    angles = range(-180, 181)
    table(root, "scattering.csv", ["Angle (deg)", "Bare", "Cloaked"],
          ((i, f"{angular(bare, i*pi/180):.8g}", f"{angular(shell, i*pi/180):.8g}") for i in angles))

    table(root, "scattering-db.csv", ["Angle (deg)", "Bare (dB)", "Cloaked (dB)"],
          ((i, *(f"{10*log10(angular(c, i*pi/180)):.6f}" for c in (bare, shell))) for i in angles))

    impacts = [i/4 for i in range(-24, 25, 3) if i]
    grid = [i/8 for i in range(-48, 49)]
    for profile in ("linear", "power"):
        table(root, f"rays-{profile}.csv", ["x/λ"] + [f"{u:g}" for u in impacts],
              ([x] + [f"{ray_y(x, u, profile):.5f}" for u in impacts]
               for x in (i/16 for i in range(-144, 145))))
        field = total_field(shell, profile)
        for kind in ("total", "scattered"):
            def sample(x, y):
                if hypot(x, y) < a:
                    return ""
                z = field(x, y)
                if kind == "scattered":
                    z -= cmath.exp(1j * k * x)
                return f"{z.real:.3f}"
            table(root, f"{kind}-{profile}.csv", ["y/x"] + grid,
                  ([y] + [sample(x, y) for x in grid] for y in reversed(grid)))

    return dict(diameter=2*a, outer_radius=b, virtual_radius=delta,
                width_bare=base, width_cloaked=reduced, reduction_db=gain,
                stretch_linear=linear_peak, stretch_power=power,
                epsilon_linear=linear_peak*(delta/a)**2,
                epsilon_power=power*(delta/a)**2)


if __name__ == "__main__":
    print(json.dumps(calculate(Path(sys.argv[1])), indent=2))
