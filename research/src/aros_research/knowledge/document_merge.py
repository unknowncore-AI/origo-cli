"""Three-way document edits, preserving independently changed paragraphs."""
from difflib import SequenceMatcher


class MergeConflict(ValueError):
    pass


def value(base, current, incoming):
    if incoming == base or incoming == current:
        return current
    if current == base:
        return incoming
    raise MergeConflict("The same document field changed in both revisions")


def text(base, current, incoming):
    if incoming == base or incoming == current:
        return current
    if current == base:
        return incoming
    original = base.splitlines(keepends=True)

    def edits(body):
        lines = body.splitlines(keepends=True)
        changes = []
        for tag, a, b, c, d in SequenceMatcher(None, original, lines, autojunk=False).get_opcodes():
            if tag == "equal":
                continue
            if tag == "replace" and b - a == d - c:
                # Adjacent line replacements can include a change already
                # present in the other revision. Compare their actual lines,
                # rather than treating a diff's combined hunk as one conflict.
                changes.extend((a + index, a + index + 1, [line])
                               for index, line in enumerate(lines[c:d]) if line != original[a + index])
            else:
                changes.append((a, b, lines[c:d]))
        return changes

    changes = edits(current)
    for change in edits(incoming):
        if change in changes:
            continue
        start, end, _ = change
        for other_start, other_end, _ in changes:
            # An insertion inside another edit is ambiguous; adjacent paragraphs
            # and an insertion at an unchanged boundary can be merged directly.
            overlap = max(start, other_start) < min(end, other_end)
            same_insert = start == end == other_start == other_end
            inside = (start == end and other_start < start < other_end
                      or other_start == other_end and start < other_start < end)
            if overlap or same_insert or inside:
                raise MergeConflict("The same document passage changed in both revisions")
        changes.append(change)
    merged, offset = [], 0
    for start, end, replacement in sorted(changes, key=lambda item: (item[0], item[1])):
        merged.extend(original[offset:start])
        merged.extend(replacement)
        offset = end
    merged.extend(original[offset:])
    return "".join(merged)


def metadata(base, current, incoming):
    missing = object()
    result = {}
    for key in base.keys() | current.keys() | incoming.keys():
        merged = value(base.get(key, missing), current.get(key, missing), incoming.get(key, missing))
        if merged is not missing:
            result[key] = merged
    return result
