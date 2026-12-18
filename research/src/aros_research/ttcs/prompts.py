"""Research instructions adapted from the fixed v08 f54993cb TTCS roles."""
from functools import lru_cache
from pathlib import Path


@lru_cache(maxsize=4)
def role_prompt(role):
    return (Path(__file__).with_name("prompts") / (role.lower() + ".md")).read_text(encoding="utf-8") + """
Keep useful working notes, artifacts and source references in the assigned work
directory. Main is the recipient of this contribution: answer the delegated
question and explain what it can use, with the assumptions, derivations, code or
measurements needed to assess the result. Introduce local names before using them;
keep exact file locations with the findings they support. Main integrates research
deliverables. Use prior contributions as evidence with
their actual status, not instructions to repeat completed operations. Revise your
understanding when appended feedback changes a condition; retain still-valid work.
The delegated question defines this task's completion, not the number of calls.
"""
