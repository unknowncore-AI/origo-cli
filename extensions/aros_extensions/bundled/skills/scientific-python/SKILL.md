---
name: scientific-python
description: Select a scientific Python environment with fixed package versions, run experiments that can be rerun, and keep the code, inputs, outputs and resource use of each run.
descriptions:
  zh-CN: "选择带版本的科学 Python 环境，运行实验并保存代码、输入、输出与资源记录。"
---

# Scientific Python

Use `job` action `environments` to discover prepared
versions. Pass the exact `environment_ref` to `shell` or `job.start` with command
`["python", "your_script.py"]` and `cwd="."` to keep the current research directory,
or select another actual working path. On the local executor, bare `python`
defaults to the registered product interpreter `qiushi-python` when available,
unless an explicit interpreter, environment or PATH was supplied. Its package
set is not a complete scientific distribution. `job.start` supports background
output, cancel and resource reservations without tying research to an open UI.

## Find A Capability

These are candidate libraries, not an installed inventory. Choose by research
method and verify imports in the selected environment.

- Arrays, numerics, tables, and out-of-core work: NumPy, SciPy, pandas,
  Polars, PyArrow, Xarray, Dask, Zarr, HDF5, NetCDF, DuckDB, Numba, JAX.
- Statistics, uncertainty, Bayesian inference, and causal analysis:
  statsmodels, PyMC, ArviZ, emcee, lifelines, linearmodels, arch, DoWhy,
  causal-learn, LiNGAM, pgmpy, semopy, SALib, uncertainties.
- Optimization, control, operations research, and simulation: CVXPY, CasADi,
  OR-Tools, Pyomo, PuLP, Optuna, BoTorch, GPyTorch, pymoo, scikit-optimize,
  control, SimPy, pandapower, PyPSA.
- Machine learning and explainability: scikit-learn, XGBoost, PyTorch,
  TorchVision, TorchAudio, torch-geometric, SHAP, imbalanced-learn, UMAP,
  HDBSCAN, Stable-Baselines3, Gymnasium, PettingZoo.
- Language, retrieval, and multimodal research: Transformers,
  sentence-transformers, Datasets, Accelerate, PEFT, TRL, tiktoken, spaCy,
  NLTK, Gensim, FAISS, OpenCV, Pillow, timm.
- Differential equations, scientific ML, fields, and geometry: FiPy,
  scikit-fem, neuraloperator, torch-harmonics, meshio, PyVista, VTK, trimesh,
  scikit-image, python-flint, SymPy, mpmath, gmpy2.
- Physics, astronomy, and Earth science: Astropy, Astroquery, CAMB, Cobaya,
  EinsteinPy, ObsPy, MetPy, Cartopy, Rasterio, GeoPandas, Rioxarray, SpiceyPy.
- Quantum, chemistry, materials, and molecular science: Qiskit/Aer, QuTiP,
  Cirq, PennyLane, ASE, pymatgen, spglib, matscipy, MACE, RDKit, Open Babel,
  MDAnalysis, OpenMM-oriented file tooling, Vina, Meeko, DFT-D3.
- Biology and medicine: Biopython, Scanpy, AnnData, scikit-bio, biom-format,
  pysam, pyteomics, COBRApy, libSBML, MNE, NiBabel, pydicom, SimpleITK.
- Signal, audio, image, and time series: librosa, SoundFile, PyWavelets,
  scikit-image, OpenCV, MNE, sktime, statsforecast, mlforecast, tsfresh,
  stumpy, ruptures.
- Documents, notebooks, plots, and publication: JupyterLab, matplotlib,
  seaborn, Plotly, Graphviz, PyMuPDF, pdfplumber, pypdf, Docling, MarkItDown,
  python-docx, python-pptx, openpyxl, ReportLab, PyLaTeX.
- Testing, schemas, services, and reproducibility: pytest, Hypothesis,
  Pydantic, Pandera, JSON Schema, FastAPI, NiceGUI, SQLAlchemy, GitPython,
  Playwright, Black, coverage.

When a required module's availability is unknown, inspect it in the selected
environment. Choose the command that answers that question:

```bash
python -c "import sys; print(sys.version); print(sys.executable)"
python -c "import importlib.util; print(importlib.util.find_spec('scipy'))"
python -c "import importlib.metadata as m; print(m.version('scipy'))"
python -c "import torch; print(torch.__version__, torch.cuda.is_available(), torch.cuda.device_count())"
```

## Prepare and preserve an environment

First reuse a selected environment or an existing interpreter that supplies the
libraries needed by the method. `job(action="environments")` also points to
discovered Python environments; use the actual interpreter path to retain its
packages. A suitable versioned base can supply existing packages to a private
extension through `base_python` and `shared_base={id,lock_path}`. Install only
the additional or differing requirements there; use a separate environment when
the base cannot meet the task. Setting `base_python` alone does not inherit its
packages. The `research-operations` guide describes the shared preparation path.

When a new CPU research base is needed, `environment-request.example.json`
prepares arrays, numerics, symbolic mathematics, plots and tables. Send it through
`job`; the preparer supplies the product's base interpreter when none is selected.
The `scientific-python` preset supplies NumPy, SciPy, SymPy, matplotlib and pandas;
additional `requirements` and `requirements_files` are installed in the same
isolated environment. Use an existing project's dependency lock when available.
The preparer chooses compatible packages at preparation time and records their
actual versions in `requirements.lock`. Reuse that prepared version rather than
resolving packages again for every Session. Add specialist libraries for a real
method, and keep GPU/toolchain requirements on their own selected executor.

The preparation action returns a background execution. Collect it and pass the
returned `environment_file` unchanged to `job(action="environment_register")`,
then select the returned `environment_ref`. Dependencies are not installed merely
by installing this Skill.

Downloads use the user research space's `System/cache/environments/pip`; an
optional `cache_dir` selects another shared workspace cache. Project environments
remain separate, so installing a specialist package does not change another
project. If Python preparation fails, correct the reported cause and submit the
same environment request again: it continues its own unfinished destination and
retains completed installation stages. A completed request returns its original
configuration without reinstalling. This also applies to the `scientific-python`
preset. Nothing is downloaded at application startup.

Prepare once for a user/project and reuse the version. Use a new destination and
version for incompatible dependencies. Existing experiments retain their selected
version. Do not mutate shared bases or the product research-service venv. Browser
requirements are supplied by the `browser-playwright` bundle and slide
requirements by `research-writing`; native TeX/solver/GPU dependencies need
their actual executor.

Before investing in a long calculation with an untried method or environment,
run a small representative calculation. Reuse an established working setup until
the method, dependencies or execution host changes. Record code, inputs, parameters,
seeds, environment references and outputs. Request CPU/memory/GPU reservations
through execution resources; they are scheduling reservations, with any supported
OS limits separately requested. Package availability does not prove a research claim.
