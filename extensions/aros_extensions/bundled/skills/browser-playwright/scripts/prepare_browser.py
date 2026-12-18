#!/usr/bin/env python3
"""Install the browser matching this selected Python environment; no OS mutation."""
import argparse
from importlib.metadata import version
import json
import os
from pathlib import Path
import subprocess
import sys


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--browser", choices=["chromium"], default="chromium")
    args = parser.parse_args()
    prefix = Path(sys.prefix)
    if sys.prefix == sys.base_prefix:
        parser.error("use a dedicated prepared venv interpreter")
    receipt = prefix / "browser-runtime.json"
    if receipt.exists():
        parser.error("this environment has a browser receipt; use a new environment version")
    browsers = prefix / "browsers"
    os.environ["PLAYWRIGHT_BROWSERS_PATH"] = str(browsers)
    subprocess.run([sys.executable, "-m", "playwright", "install", args.browser], check=True)
    from playwright.sync_api import sync_playwright
    with sync_playwright() as playwright:
        browser = playwright.chromium.launch()
        page = browser.new_page()
        page.set_content("<title>Browser ready</title><p>prepared</p>")
        assert page.title() == "Browser ready"
        evidence = {"format": 1, "browser": args.browser, "browser_version": browser.version,
                    "playwright_version": version("playwright"), "browsers_path": "browsers",
                    "executable": str(Path(playwright.chromium.executable_path).relative_to(prefix)),
                    "launch_verified": True}
        browser.close()
    receipt.write_text(json.dumps(evidence, indent=2) + "\n", encoding="utf-8")
    print(json.dumps(evidence))


if __name__ == "__main__":
    main()
