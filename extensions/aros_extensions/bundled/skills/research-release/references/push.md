# Commit and push

Use for a prepared research repository and the authorized publication scope.

## Commit

From the repository root:

```bash
git status --short
git diff --stat
git add README.md LICENSE CITATION.cff .gitignore paper supplement src data figures notebooks scripts docs
git status --short
git commit -m "<clear release commit message>"
```

Stage the files that belong in this release, using the project's actual paths.

## Publication

Use the destination, content and branch authorized by the user. Existing explicit
authorization remains valid; ask only when the requested publication scope is
missing or materially changes. Local preparation never grants publication rights.

Then:

```bash
git remote -v
git branch --show-current
git push -u origin main
```

Use the actual branch name if it is not `main`.

## After push

Record in session notes:

- GitHub URL;
- commit hash;
- release date;
- what was published;
- what was intentionally not published.

Do not claim the GitHub release is complete until the remote page is reachable or the push output confirms success.
