#!/usr/bin/env python3
"""Capture one real page in a fresh Playwright context, retaining local evidence."""
import argparse
from importlib.metadata import version
import json
import os
from pathlib import Path
import sys


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    target = parser.add_mutually_exclusive_group(required=True)
    target.add_argument("--url")
    target.add_argument("--file", type=Path)
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--browser-executable")
    parser.add_argument("--click", action="append", default=[])
    parser.add_argument("--wait-for")
    parser.add_argument("--timeout-ms", type=int, default=30000)
    args = parser.parse_args()
    args.output.mkdir(parents=True, exist_ok=False)
    browser_receipt = Path(sys.prefix) / "browser-runtime.json"
    if not args.browser_executable and browser_receipt.is_file():
        config = json.loads(browser_receipt.read_text(encoding="utf-8"))
        if config["playwright_version"] != version("playwright"):
            parser.error("Playwright differs from the prepared browser version")
        os.environ["PLAYWRIGHT_BROWSERS_PATH"] = str(Path(sys.prefix) / config["browsers_path"])
    from playwright.sync_api import sync_playwright
    evidence = {"status": "failed", "console_errors": [], "page_errors": []}
    try:
        with sync_playwright() as playwright:
            options = {"headless": True}
            if args.browser_executable:
                options["executable_path"] = args.browser_executable
            browser = playwright.chromium.launch(**options)
            context = browser.new_context(viewport={"width": 1440, "height": 900})
            page = context.new_page()
            page.set_default_timeout(args.timeout_ms)
            page.on("pageerror", lambda error: evidence["page_errors"].append(str(error)))
            page.on("console", lambda msg: evidence["console_errors"].append(msg.text) if msg.type == "error" else None)
            page.goto(args.file.resolve(strict=True).as_uri() if args.file else args.url,
                      wait_until="load", timeout=args.timeout_ms)
            for selector in args.click:
                page.locator(selector).click()
            if args.wait_for:
                page.locator(args.wait_for).wait_for(state="visible")
            page.screenshot(path=str(args.output / "page.png"), full_page=True)
            (args.output / "page.txt").write_text(page.locator("body").inner_text(), encoding="utf-8")
            evidence.update(status="captured", url=page.url, title=page.title(),
                            browser_version=browser.version, playwright_version=version("playwright"))
            context.close()
            browser.close()
    except Exception as error:
        evidence["error"] = str(error)
        raise
    finally:
        (args.output / "capture.json").write_text(json.dumps(evidence, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
    print(json.dumps(evidence, ensure_ascii=False))


if __name__ == "__main__":
    main()
