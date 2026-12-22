"""Role-specific research bundles with shared method and output contracts."""
from __future__ import annotations

from hashlib import sha256
from pathlib import Path

from .meta_trace import MODES, PHASES, ROLES

PROMPTS = Path(__file__).with_name("prompts")
ROLE_FILES = dict(zip(ROLES, ("agent1_orchestrator.md", "agent2_constructor.md",
                            "agent3_actuator.md", "agent4_preceptor.md")))
SPIRIT_METHODS = ("spirit/agent.md", "spirit/research_judgment.md", "spirit/intervention.md")
SPIRIT_FILES = (*SPIRIT_METHODS, "spirit/response.md")
SOURCE_VERSION = "v08:f54993cb;research-contract:2026-11-09;bundles:3"


def mode_file(mode: str, name: str) -> str:
    return name if mode == "discovery" else f"modes/{mode}/{name}"


def source_file(name: str) -> str | None:
    """Original loaded source, not an assertion of byte-for-byte equivalence."""
    if name in {"common.md", "tools.md", "core.md"}:
        return None
    if name == "discovery.md":
        return "qiushi_engine_v08.md"
    if name in {"coding.md", "writing.md"}:
        return f"modes/{name[:-3]}/profile.md"
    if name.startswith("spirit/"):
        original = {"agent.md": "spirit_agent.md", "research_judgment.md": "spirit_research_judgment.md",
                    "intervention.md": "spirit_intervention_policy.md", "response.md": "spirit_output_schema.md"}
        return "spirit_persistent/" + original[name.split("/")[1]]
    return name


class PromptLoader:
    """Load a complete package once; never silently substitute Discovery."""

    def __init__(self, prompts_dir: Path | None = None):
        root = Path(prompts_dir) if prompts_dir is not None else PROMPTS
        names = ["common.md", "tools.md", "core.md", *SPIRIT_FILES]
        for mode in MODES:
            names.extend([f"{mode}.md", mode_file(mode, "coherence_protocol.md")])
            names.extend(mode_file(mode, name) for name in ROLE_FILES.values())
            names.extend(mode_file(mode, f"taste_{phase.lower()}.md") for phase in PHASES)
        self.prompts = {}
        for name in names:
            text = (root / name).read_text(encoding="utf-8")
            if not text.strip():
                raise ValueError(f"Empty research prompt: {name}")
            self.prompts[name] = text

    def files(self, mode: str, actor: str, phase: str, *, purpose: str | None = None) -> tuple[str, ...]:
        if mode not in MODES or actor not in (*ROLES, "SessionSpirit") or phase not in PHASES:
            raise ValueError("Unknown actor, phase or research mode")
        if actor == "SessionSpirit":
            if purpose == "initial_dialogue":
                return ("common.md", "tools.md", "spirit/agent.md", "spirit/response.md")
            if purpose == "step_boundary":
                return ("common.md", "tools.md", *SPIRIT_METHODS)
            return ("common.md", "tools.md", *SPIRIT_FILES)
        return (f"{mode}.md", "common.md", mode_file(mode, "coherence_protocol.md"),
                "tools.md", "core.md", mode_file(mode, ROLE_FILES[actor]),
                mode_file(mode, f"taste_{phase.lower()}.md"))

    def manifest(self, files: tuple[str, ...]) -> list[dict]:
        return [{"path": name, "sha256": sha256(self.prompts[name].encode("utf-8")).hexdigest(),
                 "source": source_file(name)} for name in files]
