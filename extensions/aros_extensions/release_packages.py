"""Complete release archives, shared by direct links and software catalogues."""
from __future__ import annotations

import os
from html.parser import HTMLParser
from http.client import HTTPException
from pathlib import Path
import tempfile
from urllib.parse import quote, unquote, urljoin, urlsplit
from urllib.request import Request, urlopen
import uuid

from .packages import PackageError, PackageUnavailable
from .source_repositories import SourceCacheMiss, fetch_archive, metadata_unavailable


class _AssetLinks(HTMLParser):
    def __init__(self, prefix):
        super().__init__()
        self.prefix, self.links = prefix, {}

    def handle_starttag(self, tag, attrs):
        href = dict(attrs).get("href", "")
        if tag == "a" and href.startswith(self.prefix):
            name = unquote(href.removeprefix(self.prefix))
            if name and "/" not in name:
                self.links[name] = {"name": name, "browser_download_url": urljoin("https://github.com", href)}


def public_release(repository, tag=None):
    """Read public release links when GitHub's JSON API cannot be reached."""
    base = "https://github.com/" + repository
    headers = {"User-Agent": "Agentic-Research-OS", "Accept": "text/html"}
    if tag is None:
        try:
            with urlopen(Request(base + "/releases/latest", headers=headers), timeout=25) as response:
                final = urlsplit(response.geturl())
        except (OSError, HTTPException) as error:
            raise PackageUnavailable(f"software release could not be read: {error}") from error
        prefix = "/" + repository + "/releases/tag/"
        if final.hostname != "github.com" or not final.path.startswith(prefix):
            raise PackageError("no published stable software release was found")
        tag = unquote(final.path.removeprefix(prefix))
    encoded = quote(tag, safe="")
    try:
        with urlopen(Request(base + "/releases/expanded_assets/" + encoded, headers=headers), timeout=25) as response:
            content = response.read(2 * 1024 * 1024 + 1)
    except (OSError, HTTPException) as error:
        raise PackageUnavailable(f"software release assets could not be read: {error}") from error
    if len(content) > 2 * 1024 * 1024:
        raise PackageError("release asset index exceeds 2 MiB")
    parser = _AssetLinks("/" + repository + "/releases/download/" + encoded + "/")
    parser.feed(content.decode("utf-8"))
    return {"tag_name": tag, "draft": False, "prerelease": False, "assets": list(parser.links.values())}


def is_archive_url(url):
    parsed = urlsplit(url)
    return parsed.scheme in {"http", "https"} and parsed.path.lower().endswith(
        (".zip", ".tar.gz", ".tgz"))


def release_asset(url, fetch_json):
    """Resolve a GitHub asset to a versioned URL and asset identity."""
    parsed = urlsplit(url)
    if parsed.username or parsed.password:
        raise PackageError("use a download URL without embedded credentials")
    parts = parsed.path.strip("/").split("/")
    if parsed.hostname not in {"github.com", "www.github.com"}:
        return {"type": "archive", "url": url}
    if len(parts) != 6 or parts[2:4] not in (["releases", "download"], ["releases", "latest"]):
        raise PackageError("provide a GitHub release asset download link")
    owner, repo = parts[:2]
    if parts[3] == "latest":
        if parts[4] != "download":
            raise PackageError("provide a GitHub release asset download link")
        endpoint = "latest"
    else:
        endpoint = "tags/" + parts[4]
    try:
        release = fetch_json(f"https://api.github.com/repos/{owner}/{repo}/releases/{endpoint}")
    except Exception as error:
        if not metadata_unavailable(error):
            raise
        if parts[3] == "download":
            # This is already a versioned public asset, not a repository ref.
            # Its actual download establishes availability without an API call.
            return {"type": "archive", "url": url, "version": unquote(parts[4])}
        release = public_release(f"{owner}/{repo}")
    asset = next((item for item in release.get("assets", []) if item["name"] == unquote(parts[5])), None)
    if not asset:
        raise PackageError("the selected release has no such downloadable asset")
    return {"type": "archive", "url": asset["browser_download_url"],
            "version": release["tag_name"], **({"asset_id": asset["id"]} if "id" in asset else {})}


def archive_root(cache_root, locator, *, timeout=300, max_bytes=128 * 1024 * 1024, cache_only=False):
    """Publish only fully extracted downloads; an interrupted fetch is retryable."""
    identity = str(locator.get("asset_id", "")) + ":" + locator["url"]
    key = uuid.uuid5(uuid.NAMESPACE_URL, identity).hex
    parent = Path(cache_root) / "archives"
    target = parent / key
    if target.is_dir():
        return target
    if cache_only:
        raise SourceCacheMiss(locator["url"])
    parent.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(prefix="download-", dir=parent) as temporary:
        staged = Path(temporary) / "package"
        fetch_archive(locator["url"], staged, timeout=timeout, max_bytes=max_bytes)
        try:
            os.rename(staged, target)
        except OSError:
            if not target.is_dir():
                raise
    return target

