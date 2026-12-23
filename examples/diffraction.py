"""Open a local study of missing double-slit fringes with a computed intensity trace."""
from math import asin, cos, pi, sin
import sys

from scripted import run_study

# Fraunhofer diffraction at normal incidence. All lengths are in micrometres.
wavelength, width, separation = 0.6328, 40, 120


def intensity(angle, slit_width=width):
    k = pi * sin(angle) / wavelength
    envelope = sin(slit_width * k) / (slit_width * k) if k else 1
    return (envelope * cos(separation * k)) ** 2


def scan():
    yield "Angle (mrad),Relative intensity"
    for i in range(-400, 401):
        yield f"{i/20:g},{intensity(i/20000):.9g}"


def study():
    third = asin(3 * wavelength / separation)
    narrower = width * 0.75
    steps = [
        "Could a coarse scan skip the peaks? I’ll calculate the field at the exact fringe angles.",
        "The slits are 40 µm wide and 120 µm apart. At order m, the phase spans 2πm/3 across each slit.",
        f"At 632.8 nm, order 3 falls at {third * 1000:.2f} mrad. The phase spans a full cycle, so the field from each slit sums to zero.",
        f"Narrowing each slit to {narrower:g} µm restores order 3 at {intensity(third, narrower):.1%} of the central intensity. Now every fourth order vanishes.",
    ]
    run_study("Demo · Why is every third fringe missing?", steps, "diffraction",
              result=("diffraction.csv", "\n".join(scan()) + "\n"), interactive=sys.stdin.isatty() and sys.stdout.isatty())


if __name__ == "__main__":
    if sys.argv[1:] == ["--csv"]:
        print(*scan(), sep="\n")
    else:
        study()
