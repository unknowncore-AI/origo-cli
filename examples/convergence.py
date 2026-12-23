"""Run a four-step Qiushi Engine CLI session with a local, deterministic model endpoint."""
import math

from scripted import run_study

GOAL = "Estimate the order of classical RK4 for y' = -y, y(0) = 1, at t = 1."


def error(n):
    h = 1 / n
    factor = 1 - h + h**2 / 2 - h**3 / 6 + h**4 / 24
    return abs(factor**n - math.exp(-1))


errors = [error(n) for n in (16, 32, 64)]
orders = [math.log2(a / b) for a, b in zip(errors, errors[1:])]
steps = [
    "Double the step count twice and compare with exp(-1).",
    "For this equation one RK4 step multiplies y by 1 - h + h²/2 - h³/6 + h⁴/24.",
    "Absolute errors at 16, 32 and 64 steps: " + ", ".join(f"{e:.6g}" for e in errors),
    f"The observed orders are {orders[0]:.3f} and {orders[1]:.3f}, approaching four.",
]


if __name__ == "__main__":
    run_study(GOAL, steps, "rk4")
