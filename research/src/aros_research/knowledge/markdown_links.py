"""Local Markdown/Obsidian links, retaining their original spelling and anchors."""
from dataclasses import dataclass
import posixpath
import re
from urllib.parse import unquote, urlsplit


_LINK_START = re.compile(r"!?\[")


@dataclass(frozen=True)
class MarkdownLink:
    target: str
    label: str
    anchor: str
    embedded: bool
    start: int
    end: int
    wiki: bool = False


def _visible(text):
    """Mask code and comments while preserving offsets into the authored text."""
    chars = list(text)

    def mask(start, end):
        chars[start:end] = ["\n" if char == "\n" else " " for char in text[start:end]]

    fence, offset = None, 0
    for line in text.splitlines(keepends=True):
        found = re.match(r" {0,3}(`{3,}|~{3,})", line)
        if fence is not None:
            mask(offset, offset + len(line))
            if found and found[1][0] == fence[0] and len(found[1]) >= len(fence):
                fence = None
        elif found:
            fence = found[1]
            mask(offset, offset + len(line))
        offset += len(line)
    visible = "".join(chars)
    for match in re.finditer(r"<!--[\s\S]*?(?:-->|$)|(?<!`)(`+)(?!`)[\s\S]*?(?<!`)\1(?!`)", visible):
        mask(*match.span())
    return "".join(chars)


def _destination(value):
    value = value.strip()
    if value.startswith("<"):
        closing = value.find(">")
        return value[1:closing] if closing >= 0 else ""
    # Quoted titles are not part of a Markdown destination.
    value = re.split(r'\s+[\'"(]', value, maxsplit=1)[0]
    return re.sub(r"\\([ !\"#$%&'()*+,\-./:;<=>?@\[\]^_`{|}~])", r"\1", value)


def _local(target):
    parsed = urlsplit(target)
    if parsed.scheme or parsed.netloc or target.startswith("//"):
        return None
    return unquote(parsed.path), unquote(parsed.fragment)


def links(text):
    """Extract local wikilinks, embeds and inline/reference Markdown links."""
    visible = _visible(text)
    definitions = {}
    for match in re.finditer(r"(?m)^ {0,3}\[([^]\n]+)\]:\s*(.+)$", visible):
        definitions[" ".join(match[1].split()).casefold()] = _destination(match[2])
    result, position = [], 0
    while position < len(visible):
        found = _LINK_START.search(visible, position)
        if found is None:
            break
        start = found.start()
        opened = found.end() - 1
        embedded = visible[start] == "!"
        wiki = visible.startswith("[[", opened)
        if start and visible[start - 1] == "\\":
            position = opened + 1
            continue
        if wiki:
            closing = visible.find("]]", opened + 2)
            if closing < 0 or "\n" in visible[opened:closing]:
                position = opened + 2
                continue
            value = visible[opened + 2:closing]
            target, _, label = value.partition("|")
            end = closing + 2
        else:
            closing = visible.find("]", opened + 1)
            if closing < 0 or "\n" in visible[opened:closing]:
                position = opened + 1
                continue
            label = visible[opened + 1:closing]
            end = closing + 1
            if visible.startswith("(", end):
                index, depth, escaped = end + 1, 1, False
                while index < len(visible) and depth:
                    char = visible[index]
                    if not escaped:
                        if char == "(":
                            depth += 1
                        elif char == ")":
                            depth -= 1
                    escaped = char == "\\" and not escaped
                    index += 1
                if depth:
                    position = end
                    continue
                target = _destination(visible[end + 1:index - 1])
                end = index
            elif visible.startswith("[", end):
                last = visible.find("]", end + 1)
                if last < 0:
                    position = end
                    continue
                key = visible[end + 1:last] or label
                target = definitions.get(" ".join(key.split()).casefold(), "")
                end = last + 1
            elif visible.startswith(":", end):
                position = end + 1
                continue
            else:
                target = definitions.get(" ".join(label.split()).casefold(), "")
        local = _local(target.strip()) if target.strip() else None
        if local is not None:
            path, anchor = local
            if path or anchor:
                result.append(MarkdownLink(path, label or path, anchor, embedded, start, end, wiki))
        position = end
    return result


class LinkResolver:
    def __init__(self, paths):
        self.paths = set(paths)
        self.names = {}
        for path in self.paths:
            for name in {posixpath.basename(path), posixpath.splitext(posixpath.basename(path))[0]}:
                self.names.setdefault(name, []).append(path)

    def resolve(self, source, link):
        if not link.target:
            return source
        target = link.target.replace("\\", "/")
        direct = target.lstrip("/")
        relative = posixpath.normpath(posixpath.join(posixpath.dirname(source), target))
        candidates = (direct, relative) if link.wiki else (relative, direct)
        for candidate in candidates:
            if candidate in self.paths:
                return candidate
            if candidate + ".md" in self.paths:
                return candidate + ".md"
        if "/" not in target:
            matches = self.names.get(target, [])
            if len(matches) == 1:
                return matches[0]
        return None


def title(text, path):
    heading = re.search(r"(?m)^#\s+(.+?)\s*#*\s*$", _visible(text))
    return heading[1] if heading else posixpath.splitext(posixpath.basename(path))[0]
