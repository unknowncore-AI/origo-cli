---
name: research-release
description: Prepare a research repository or supplement with editable sources, reproducible commands, data access instructions, licensing and citation metadata; publish to an authorized Git remote.
descriptions:
  zh-CN: "整理研究仓库或补充材料：可编辑的源文件、运行命令、数据获取说明、许可与引用信息，并发布到已授权的 Git 远端。"
---

# Research release

Use for releasing software, a dataset, a paper supplement or a reproducible
experiment. Continue the existing project repository when it already serves this
purpose; a release does not require a new copy of the research workspace.

## Assemble the contribution

Make the result and its reproduction path easy to find. Include the source,
necessary data or acquisition instructions, environment requirements, exact
commands and expected outputs. State which parts require an external service,
specialized equipment or unavailable data. Keep editable figure and manuscript
sources when they are part of the release.

Choose files that serve the contribution. A software library, dataset and proof
supplement need different layouts; the bundled template is a starting point,
not a required directory standard. Select the license for the released content
and preserve third-party attribution and data terms.

For a new repository, keep the current research directory. `<skill-dir>` is the
parent directory of this guide's `file_path` from `extensions.read`. Use this
Session's supplied deliverables path; the example assumes a sibling directory:

```bash
python -B "<skill-dir>/scripts/init_open_source_repo.py" \
  --target ../deliverables/open_source_repo \
  --project-name "<project-name>" \
  --description "<research contribution>" \
  --author "<author or team>" \
  --license MIT
```

The script creates local template files and preserves existing files unless
`--force` is selected. Replace the reproduction placeholder with the project's
actual command. For existing work, adapt its files directly.

## Prepare and publish

Use Git to select the intended release content and record a meaningful commit.
Keep credentials, private data and unrelated research out of the published
content. Large data can stay in an appropriate repository or archive with access
instructions and version references in the release.

Publish the content, destination and branch authorized by the user. Existing
authorization continues to apply; ask when that scope is missing or changes.
Use the executor's configured authentication, without copying credentials into
files or command arguments. Local preparation does not publish anything.

After pushing, retain the remote URL, revision and reproduction entrypoint so
another researcher can use the result.

## Related material

- `references/build-repo.md`: repository assembly and reproduction examples.
- `references/github-access.md`: using configured remote access.
- `references/push.md`: ordinary commit and push commands.
- `references/check-publishable.md`: an optional template-oriented file report
  when packaging problems need investigation; not a commit or research gate.
- `repo_template/`: editable starting files, including licenses and citation metadata.
