"""Explicit channel configuration and deployment-owned credential references."""
import json
import os
import re
from urllib.parse import urlsplit

EVENTS = {"decision_requested", "reply", "communication"}


class CredentialError(ValueError):
    pass


def credential(ref):
    """The owning account's ResearchConfig.env supplies this allowlist.

    API channel settings can select a reference, never an environment variable
    outside that list. Secret values are not persisted in notification state.
    """
    try:
        refs = json.loads(os.environ.get("AROS_NOTIFICATION_CREDENTIAL_REFS", "{}"))
        name = refs.get(ref) if isinstance(refs, dict) else None
        if not isinstance(name, str) or not re.fullmatch(r"[A-Za-z_][A-Za-z_0-9]*", name):
            raise CredentialError("Notification credential reference is not configured for this account")
        value = os.environ.get(name)
        if not value:
            raise CredentialError("Notification credential is unavailable")
        return value
    except (TypeError, json.JSONDecodeError):
        raise CredentialError("Notification credential allowlist is invalid") from None


def _text(value, name, maximum=512):
    if not isinstance(value, str) or not value.strip() or len(value) > maximum or any(c in value for c in "\r\n\x00"):
        raise ValueError(f"{name} must be nonempty single-line text (at most {maximum} characters)")
    return value


def validate(settings):
    if set(settings) != {"name", "kind", "enabled", "events", "scope_filter", "config"}:
        raise ValueError("Channel fields are name, kind, enabled, events, scope_filter and config")
    _text(settings["name"], "name", 120)
    if type(settings["enabled"]) is not bool:
        raise ValueError("enabled must be a boolean")
    events = settings["events"]
    if not isinstance(events, list) or not events or any(not isinstance(item, str) or item not in EVENTS for item in events):
        raise ValueError("Select decision_requested, reply or communication events")
    filters = settings["scope_filter"]
    if not isinstance(filters, dict) or set(filters) - {"workspace_id", "project_id", "session_id"}:
        raise ValueError("scope_filter selects workspace_id, project_id or session_id")
    for key, value in filters.items():
        _text(value, key)
    config = settings["config"]
    if not isinstance(config, dict):
        raise ValueError("Channel config must be an object")
    if config.get("credential_ref") is not None:
        _text(config["credential_ref"], "credential_ref", 120)
    if settings["kind"] == "smtp":
        required = {"host", "port", "tls", "from_address", "to_address"}
        if not required <= config.keys() or config.keys() - required - {"username", "credential_ref"}:
            raise ValueError("SMTP config requires host, port, tls, from_address and to_address")
        _text(config["host"], "host", 255)
        if type(config["port"]) is not int or not 1 <= config["port"] <= 65535:
            raise ValueError("SMTP port must be between 1 and 65535")
        if config["tls"] not in {"starttls", "tls", "plain"}:
            raise ValueError("SMTP tls must be starttls, tls or explicitly plain")
        for key in ("from_address", "to_address"):
            value = _text(config[key], key, 254)
            if value.count("@") != 1 or any(c in value for c in " <>,;()"):
                raise ValueError("SMTP addresses must be single mailbox addresses")
        if bool(config.get("username")) != bool(config.get("credential_ref")):
            raise ValueError("SMTP username and credential_ref must be configured together")
        if config.get("username"):
            _text(config["username"], "username", 254)
    elif settings["kind"] == "webhook":
        if "url" not in config or config.keys() - {"url", "credential_ref"}:
            raise ValueError("Webhook config requires url, with optional credential_ref")
        url = urlsplit(_text(config["url"], "url", 2048))
        if url.scheme not in {"http", "https"} or not url.hostname or url.username or url.password or url.fragment:
            raise ValueError("Webhook requires an HTTP(S) URL without embedded credentials or fragments")
    else:
        raise ValueError("Channel kind must be smtp or webhook")
    return {**settings, "events": sorted(set(events)), "config": {key: value for key, value in config.items() if value is not None}}
