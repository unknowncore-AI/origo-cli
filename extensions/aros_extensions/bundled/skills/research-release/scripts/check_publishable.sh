#!/usr/bin/env bash
set -u

repo="${1:-.}"
cd "$repo" || exit 2

plan="PUBLISH_PLAN.md"
blockers=0
warnings=0

write() {
  printf '%s\n' "$*" >> "$plan"
}

section() {
  write ""
  write "## $*"
}

blocker() {
  blockers=$((blockers + 1))
  write "BLOCKER: $*"
}

warning() {
  warnings=$((warnings + 1))
  write "WARNING: $*"
}

: > "$plan"
write "# Publish Plan"
write ""
write "Generated: $(date -Iseconds)"
write "Repository: $(pwd)"

section "Required Files"
for f in README.md LICENSE CITATION.cff .gitignore scripts/reproduce.sh docs/REPRODUCIBILITY.md; do
  if [ -f "$f" ]; then
    write "OK: $f"
  else
    blocker "missing required file: $f"
  fi
done

section "Git State"
if git rev-parse --is-inside-work-tree >/dev/null 2>&1; then
  write "OK: git repository"
  write ""
  write "### Remote"
  if git remote -v >> "$plan" 2>/dev/null && [ "$(git remote | wc -l)" -gt 0 ]; then
    :
  else
    warning "no git remote configured"
  fi
  write ""
  write "### Branch"
  git branch --show-current >> "$plan" 2>/dev/null || true
  write ""
  write "### Status"
  git status --short >> "$plan" 2>/dev/null || true
  write ""
  write "### Diff Stat"
  git diff --stat >> "$plan" 2>/dev/null || true
  write ""
  write "### Staged Diff Stat"
  git diff --cached --stat >> "$plan" 2>/dev/null || true
else
  blocker "not a git repository; run git init before publishing"
fi

section "Secret-Like File Names"
secret_files="$(
  find . -path ./.git -prune -o -type f \( \
    -name '.env' -o -name '*.env' -o -name '*.key' -o -name '*.pem' -o \
    -name '*.p12' -o -name '*.pfx' -o -name 'id_rsa*' -o -name 'id_ed25519*' -o \
    -name '*credential*' -o -name '*secret*' -o -name '*token*' \
  \) -print
)"
if [ -n "$secret_files" ]; then
  write "$secret_files"
  blocker "secret-like files found"
else
  write "OK: no secret-like filenames found"
fi

section "Private Key Content"
private_key_hits="$(
  if command -v rg >/dev/null 2>&1; then
    rg -n --hidden --glob '!.git/**' --glob '!PUBLISH_PLAN.md' \
      'BEGIN (OPENSSH|RSA|DSA|EC) PRIVATE KEY' . || true
  else
    grep -RIn --exclude-dir=.git --exclude=PUBLISH_PLAN.md \
      'BEGIN \(OPENSSH\|RSA\|DSA\|EC\) PRIVATE KEY' . || true
  fi
)"
if [ -n "$private_key_hits" ]; then
  write "$private_key_hits"
  blocker "private key content found"
else
  write "OK: no private key blocks found"
fi

section "Possible Secret Text"
possible_secret_hits="$(
  if command -v rg >/dev/null 2>&1; then
    rg -n --hidden --glob '!.git/**' --glob '!PUBLISH_PLAN.md' -i \
      '(OPENAI_API_KEY|ANTHROPIC_API_KEY|GITHUB_TOKEN|GITHUB_PAT|api[_-]?key[[:space:]]*[:=]|secret[_-]?key[[:space:]]*[:=]|password[[:space:]]*[:=])' . || true
  else
    grep -RIn --exclude-dir=.git --exclude=PUBLISH_PLAN.md -i \
      -e 'OPENAI_API_KEY' -e 'ANTHROPIC_API_KEY' -e 'GITHUB_TOKEN' -e 'GITHUB_PAT' \
      -e 'api[_-]*key[[:space:]]*[:=]' -e 'secret[_-]*key[[:space:]]*[:=]' -e 'password[[:space:]]*[:=]' . || true
  fi
)"
if [ -n "$possible_secret_hits" ]; then
  write "$possible_secret_hits"
  warning "possible secret-like text found; inspect before publishing"
else
  write "OK: no common secret text patterns found"
fi

section "Large Files"
too_large="$(find . -path ./.git -prune -o -type f -size +100M -print)"
large="$(find . -path ./.git -prune -o -type f -size +20M -print)"
if [ -n "$too_large" ]; then
  write "$too_large"
  blocker "files larger than 100 MB found"
elif [ -n "$large" ]; then
  write "$large"
  warning "files larger than 20 MB found"
else
  write "OK: no files larger than 20 MB"
fi

section "Local Paths"
internal_hits="$(
  if command -v rg >/dev/null 2>&1; then
    rg -n --hidden --glob '!.git/**' --glob '!PUBLISH_PLAN.md' --glob '!.gitignore' \
      '(/home/[^ /]+|/Users/[^ /]+|Sessions/.*/trace|workspace/briefing|API_KEY)' . || true
  else
    grep -RIn --exclude-dir=.git --exclude=PUBLISH_PLAN.md --exclude=.gitignore \
      -e '/home/' -e '/Users/' -e 'workspace/briefing' -e 'API_KEY' . || true
  fi
)"
if [ -n "$internal_hits" ]; then
  write "$internal_hits"
  warning "machine-specific or session-local paths found"
else
  write "OK: no common machine-specific or session-local paths found"
fi

section "Summary"
write "Blockers: $blockers"
write "Warnings: $warnings"

if [ "$blockers" -gt 0 ]; then
  write ""
  write "Result: NOT publishable yet."
  echo "NOT publishable yet. See $plan"
  exit 1
fi

write ""
write "Result: template checks completed. Interpret the findings for the intended release."
echo "Publish check passed with $warnings warning(s). See $plan"
exit 0
