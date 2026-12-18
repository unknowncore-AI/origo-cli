"""Search configuration belongs to the user's research service, never tool input."""
import json
import os

from .search import KEY_ENV, SearchProvider
from .search_providers import CATALOGS


# Complementary public catalogs, rather than every specialty catalog per query.
# Intervals follow their unauthenticated limits; explicit configuration owns its
# own selection and intervals. See knowledge/README.md for the provider sources.
DEFAULT_CATALOGS = {"crossref": 1.0, "datacite": 0.6, "openlibrary": 1.0, "github": 6.0}


def search_configuration(data_dir):
    path = data_dir / "knowledge.json"
    if path.exists():
        config = json.loads(path.read_text(encoding="utf-8"))
        return [SearchProvider(**item) for item in config.get("search_providers", [])]
    return [SearchProvider(kind="arxiv", default=False), *[
        SearchProvider(kind=kind, default=kind in DEFAULT_CATALOGS,
                       min_interval=DEFAULT_CATALOGS.get(kind)) for kind in CATALOGS
    ], *[
        # Preserve legacy search opt-ins; a model key does not select DeepSeek Search.
        SearchProvider(kind=kind, api_key_env=KEY_ENV[kind])
        for kind in ("tavily", "exa", "serper") if os.environ.get(KEY_ENV[kind])
    ]]
