# Optional packaging report

Use this script when investigating missing release files, accidentally included
local material or large files. It is not required before each commit or push.
Its file list follows the bundled repository template; other valid project
layouts may not contain those paths.

Keep the current research directory. `<skill-dir>` is the parent directory of
the root `SKILL.md`'s `file_path` from `extensions.read`; use the actual repository
path (the example uses a sibling `deliverables/` directory):

```bash
bash "<skill-dir>/scripts/check_publishable.sh" \
  ../deliverables/open_source_repo
```

The script writes `PUBLISH_PLAN.md` in the target repository. It reports Git
state, template files, file sizes and possible private content. Filename and
text matches are clues, not proof that a file is private or unsuitable. Interpret
the report for the actual release and omit it from the public repository unless
it belongs there. The script neither pushes files nor grants publication rights.
