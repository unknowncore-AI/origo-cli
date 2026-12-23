# Can a weaker material response hide the same cylinder?

The research objective asks for a new cloaking principle. This calculation uses **known transformation optics** as a reference. It shows why a drop in one material parameter can be misleading.

## Two shells with identical scattering

Use the free-space wavelength λ as the length unit. An electric field parallel to a perfectly conducting cylinder propagates along +x. Its incident amplitude is one and the time convention is exp(−iωt). The cylinder radius is a = 3, the shell ends at b = 6 and the virtual conductor has radius δ = 0.1.

Map the *physical* radius r to a virtual radius f(r), leaving the angle unchanged. Both maps take a to δ and b to b. Outside the shell f(r) = r.

- Linear map, f(r) = δ + (r − a)(b − δ)/(b − a).
- Power map, f(r) = b(r/b)ᵖ with p = ln(b/δ)/ln(b/a).

Write q = d ln f / d ln r. For this polarization the relative constitutive parameters are μθ = q, μr = 1/q and εz = q(f/r)². The field equals the virtual solution at f(r). At r = b both the field and its magnetic flux factor (1/μθ) ∂Ez/∂r match free space. At r = a the field vanishes. The exterior therefore depends on δ alone for this class of ideal maps.

The average of q over ln r must equal p. No such map can have peak q below p, and the power map attains it everywhere. The linear map reaches 59 at a. The power map reduces the peak to 5.907 but lowers εz at the inner wall from 0.06556 to 0.00656. The material has to approach zero more closely.

**Open question.** Can a mechanism outside this family retain low scattering without requiring a near-zero response? A physical design would also have to account for loss, dispersion, construction tolerances, polarization and finite length.

## What the program computes

Let k = 2π, θ be the observation angle from +x and ρ be the radius of the equivalent conductor (a or δ). With J and H⁽¹⁾ the Bessel and outgoing Hankel functions, the angular coefficients are

$$c_m=-J_m(kρ)/H_m^{(1)}(kρ).$$

For u = f(r), the total field follows from the conducting boundary condition,

$$E_z=e^{iku\cos θ}+c_0H_0^{(1)}(ku)+2\sum_{m=1}^M i^m c_m H_m^{(1)}(ku)\cos(mθ).$$

Here M = 44 for the bare cylinder and 16 for the shell. The two-dimensional counterpart of differential radar cross section is the scattering width per angle. Its integral W has units of length.

$$\frac{dW}{dθ}=\frac{2}{πk}\left|c_0+2\sum_{m=1}^M c_m\cos(mθ)\right|^2,\qquad W=\frac{4}{k}\left(|c_0|^2+2\sum_{m=1}^M |c_m|^2\right).$$

- `scattering.csv` gives the differential widths in λ per radian at 1° intervals. `scattering-db.csv` uses 10 log₁₀ relative to 1 λ/rad. Both maps share the same curve.
- `total-*.csv` and `scattered-*.csv` show real parts at zero phase on a λ/8 display grid. Scattered field here means total minus the incident wave at the **physical** point. Rows run from +y to −y, columns from −x to +x. Blank samples mask the core. Use the series for quantitative work where the field varies rapidly.
- `rays-*.csv` pulls straight virtual rays back through each map. Column headers give incident offsets, in λ. The plotted trajectories satisfy y f(r)/r = offset. Only rays missing the virtual conductor are shown. They illustrate the geometry. The wave solution determines scattering.

To repeat the calculation on Linux, run `mkdir fields && python3 cloaking.py fields`. The solver uses the integer-order Bessel functions in glibc.

## Background

[Ruan et al.](https://arxiv.org/abs/0704.1183) analyze cylindrical cloaks with a Fourier–Bessel expansion. [Yan et al.](https://doi.org/10.1364/JOSAA.25.000968) study how perturbations affect scattering. [On optimal cloaking-by-mapping transformations](https://arxiv.org/abs/2109.02397) considers distortion as a design objective.
