"""Bracketed citation markers in authored Markdown, not generated display text."""
from dataclasses import dataclass
from bisect import bisect_right
from collections import deque
import re
import string

from .markdown_links import _visible


@dataclass(frozen=True)
class Citation:
    start: int
    end: int
    source: str
    items: list[dict]


@dataclass(frozen=True)
class FootnotePlan:
    citations: list[Citation]
    note_numbers: list[int]
    labels: list[str | None]


@dataclass(frozen=True)
class _Footnote:
    label: str
    start: int
    end: int
    parts: list[tuple[int, str]]


_MARKER = re.compile(r"\[\s*(@[^\[\]]+)\]")
_ITEM = re.compile(r"@([^\s\[\];,@]+)(?:\s*,\s*(.+?))?\s*\Z", re.S)
_NOTE_LABEL = r"((?:\\.|[^\s\\\[\]])+)"
_NOTE = re.compile(r"\[\^" + _NOTE_LABEL + r"\]")
_DEFINITION = re.compile(r"^ {0,3}\[\^" + _NOTE_LABEL + r"\]:[ \t]*")
_LABELS = {"p": "page", "pp": "page", "page": "page", "pages": "page",
           "ch": "chapter", "chapter": "chapter", "sec": "section", "section": "section",
           "fig": "figure", "figure": "figure", "para": "paragraph", "paragraph": "paragraph",
           "vol": "volume", "volume": "volume", "line": "line", "lines": "line"}


def literal(text, *, footnote=False):
    """Keep formatter text literal, including beside authored LaTeX delimiters."""
    entities = {"&": "&#38;", "\\": "&#92;", "[": "&#91;", "]": "&#93;",
                "(": "&#40;", ")": "&#41;"}
    punctuation = string.punctuation if footnote else "`*_{}<>"
    return "".join(entities.get(char, "\\" + char if char in punctuation else char)
                   for char in text)


def _mask(text, spans):
    chars = list(text)
    for start, end in spans:
        chars[start:end] = ["\n" if char == "\n" else " " for char in text[start:end]]
    return "".join(chars)


def _front(visible):
    front = re.match(r"\A---[ \t]*\r?\n.*?\r?\n(?:---|\.\.\.)[ \t]*(?:\r?\n|$)", visible, re.S)
    return _mask(visible, [front.span()]) if front else visible


def _escaped(text, start):
    preceding = start
    while preceding and text[preceding - 1] == "\\":
        preceding -= 1
    return (start - preceding) % 2


def _prose(text, *, front=False):
    visible = _front(_visible(text)) if front else _visible(text)
    ignored = [match.span() for match in re.finditer(
        r"(?m)^(?: {4}|\t).*$|^ {0,3}\[[^]\n]+\]:.*$", visible)]
    # A citation-like marker inside a link label or destination is still a link.
    stack = []
    for index, char in enumerate(visible):
        if char not in "[]" or _escaped(visible, index):
            continue
        if char == "[":
            stack.append(index)
        elif stack:
            start, end = stack.pop(), index + 1
            if visible[end:end + 1] == "(":
                depth, end = 1, end + 1
                while end < len(visible) and depth:
                    if not _escaped(visible, end):
                        depth += (visible[end] == "(") - (visible[end] == ")")
                    end += 1
                if depth:
                    continue
            elif visible[end:end + 1] == "[":
                closing = visible.find("]", end + 1)
                if closing < 0:
                    continue
                end = closing + 1
            elif not visible.startswith("[[", start):
                continue
            ignored.append((start, end))
    return _mask(visible, ignored)


def _layout(text):
    visible, notes, offset, index = _front(_visible(text)), [], 0, 0
    lines = visible.splitlines(keepends=True)
    while index < len(lines):
        line = lines[index]
        found = _DEFINITION.match(line)
        if not found:
            offset, index = offset + len(line), index + 1
            continue
        start = offset
        parts = [(offset + found.end(), text[offset + found.end():offset + len(line)])]
        offset, index = offset + len(line), index + 1
        while index < len(lines):
            line = text[offset:offset + len(lines[index])]
            column = indent = 0
            while indent < len(line) and line[indent] in " \t" and column < 4:
                column += 4 - column % 4 if line[indent] == "\t" else 1
                indent += 1
            if line.strip() and column < 4:
                break
            parts.append((offset + indent, text[offset + indent:offset + len(line)]))
            offset, index = offset + len(line), index + 1
        notes.append(_Footnote(found[1].casefold(), start, offset, parts))
    body = _mask(_prose(text, front=True), [(note.start, note.end) for note in notes])
    return body, notes


def _calls(visible):
    for match in _NOTE.finditer(visible):
        if not _escaped(visible, match.start()):
            yield match.start(), match[1].casefold()


def _citations(text, visible):
    for match in _MARKER.finditer(visible):
        start, end = match.span()
        if _escaped(text, start) or (start and text[start - 1] in "[!") or text[end:end + 1] in {"(", "[", ":", "]"}:
            continue
        items = []
        for segment in match[1].split(";"):
            item = _ITEM.fullmatch(segment.strip())
            if item is None:
                break
            value = {"key": item[1]}
            if item[2]:
                locator = " ".join(item[2].split())
                label = re.match(r"([a-z]+)\.?\s+(.+)\Z", locator, re.I)
                if label and label[1].lower() in _LABELS:
                    value.update(label=_LABELS[label[1].lower()], locator=label[2])
                else:
                    value.update(label="page", locator=locator)
            items.append(value)
        else:
            if items:
                yield Citation(start, end, text[start:end], items)


def _called_notes(body, notes):
    definitions, seen = {}, set()
    for note in notes:
        definitions.setdefault(note.label, note)
    pending = deque(label for _, label in _calls(body))
    # GFM emits the whole body first, then visits definitions in footer order.
    # References discovered inside a definition join the end of that order.
    while pending:
        label = pending.popleft()
        if label in seen or label not in definitions:
            continue
        seen.add(label)
        note = definitions[label]
        content, offsets, length = [], [], 0
        for start, part in note.parts:
            offsets.append((length, start))
            content.append(part)
            length += len(part)
        content = "".join(content)
        visible = _prose(content)
        pending.extend(label for _, label in _calls(visible))
        yield note, content, visible, offsets


def citations(text):
    body, notes = _layout(text)
    found = list(_citations(text, body))
    for _, content, visible, offsets in _called_notes(body, notes):
        positions = [pair[0] for pair in offsets]
        for marker in _citations(content, visible):
            first = offsets[bisect_right(positions, marker.start) - 1]
            last = offsets[bisect_right(positions, marker.end - 1) - 1]
            start, end = first[1] + marker.start - first[0], last[1] + marker.end - last[0]
            found.append(Citation(start, end, text[start:end], marker.items))
    yield from sorted(found, key=lambda marker: marker.start)


def plan_footnotes(text, markers):
    """Order resolved citations by their actual note, retaining authored labels."""
    body, notes = _layout(text)
    definitions, inside, events = {}, {}, list(_calls(body))
    starts = [note.start for note in notes]
    for note in notes:
        definitions.setdefault(note.label, note)
    for marker in markers:
        index = bisect_right(starts, marker.start) - 1
        if index >= 0 and marker.start < notes[index].end:
            inside.setdefault(notes[index].label, []).append(marker)
        else:
            events.append((marker.start, marker))
    reserved = {label for _, label in _calls(_visible(text))} | definitions.keys()
    found, numbers, labels, seen, number, suffix = [], [], [], set(), 0, 0
    for _, event in sorted(events, key=lambda item: item[0]):
        if isinstance(event, str):
            if event not in definitions or event in seen:
                continue
            seen.add(event)
            number += 1
            for marker in inside.get(event, []):
                found.append(marker)
                numbers.append(number)
                labels.append(None)
        else:
            number += 1
            suffix += 1
            while f"aros-cite-{suffix}" in reserved:
                suffix += 1
            label = f"aros-cite-{suffix}"
            reserved.add(label)
            found.append(event)
            numbers.append(number)
            labels.append(label)
    for note, _, _, _ in _called_notes(body, notes):
        if note.label in seen:
            continue
        seen.add(note.label)
        number += 1
        for marker in inside.get(note.label, []):
            found.append(marker)
            numbers.append(number)
            labels.append(None)
    return FootnotePlan(found, numbers, labels)


def replace_footnotes(text, plan, rendered):
    replacements, definitions = [], []
    newline = "\r\n" if "\r\n" in text else "\n"
    for marker, label, value in zip(plan.citations, plan.labels, rendered, strict=True):
        escaped = literal(value, footnote=True).replace("\r\n", "\n").replace("\r", "\n")
        if label is None:
            replacements.append((marker, escaped.replace("\n", newline + "    ")))
        else:
            replacements.append((marker, f"[^{label}]"))
            definitions.append(f"[^{label}]: " + escaped.replace("\n", newline + "    "))
    result = replace(text, sorted(replacements, key=lambda item: item[0].start))
    if definitions:
        separation = "" if result.endswith(newline * 2) else newline if result.endswith(newline) else newline * 2
        result += separation + (newline * 2).join(definitions) + newline
    return result


def replace(text, replacements):
    chunks, position = [], 0
    for marker, rendered in replacements:
        chunks.extend((text[position:marker.start], rendered))
        position = marker.end
    chunks.append(text[position:])
    return "".join(chunks)
