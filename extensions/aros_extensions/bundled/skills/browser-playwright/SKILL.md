---
name: browser-playwright
description: Use Playwright scripts to inspect web or local HTML, interact through DOM locators, capture screenshots and keep what the page showed.
descriptions:
  zh-CN: "用 Playwright 脚本查看网页或本地 HTML，按页面元素进行操作，截图并保留页面记录。"
---

# Browser scripts

Use a selected Python execution environment with Playwright and a compatible
Chromium installation. This package provides scripts, examples and a preparation
recipe; installing the package does not install a browser or enable a general
desktop-control agent.

Reuse an existing Python environment with Playwright and its working browser.
The capture script uses that environment's prepared browser receipt when present;
`--browser-executable PATH` selects an existing browser explicitly. Use the
included `examples/local-page.html` for a small launch check when compatibility
is unknown.

If Python dependencies are missing, prepare them using the included
`environment-request.example.json` through the environment preparation action.
Select real values for ID/version/destination/base Python; a compatible versioned
`shared_base` can supply existing packages. Its requirements include Playwright.
If no suitable browser is available, run `scripts/prepare_browser.py` with the
prepared environment's interpreter; it installs the
matching Chromium into the environment's `browsers/` directory, launches a real
page and writes `browser-runtime.json`. This is an explicit download/preparation
step; a missing OS library is an error, not a browser-ready result. The script
does not use sudo or install system packages. Reuse this environment version;
create a new one when upgrading Playwright or its browser.

Keep the current research directory and chosen `environment_ref`. `<skill-dir>`
is the parent directory of this guide's `file_path` from `extensions.read`:

```text
python -B "<skill-dir>/scripts/capture.py" \
  --file report.html --output browser-evidence
```

Pass `--url https://...` for a web page. Optional `--click SELECTOR` and
`--wait-for SELECTOR` use Playwright locators, not screen coordinates. The output
contains screenshot, extracted visible text and a JSON record with the final URL,
title, browser/Playwright versions and console/page errors. A fresh browser
context is used each time; no host profile, login or cookies are imported.

An existing browser must support the interactions required by the task; a
successful launch alone does not establish every Playwright feature is compatible.
Use `job.start` for long scripts and its execution receipt for output/cancel.
For HTML slides, `research-writing` has the starter page. Look at the changed
slides in the browser at the size they will be shown or printed.

Browser and OS preparation follow the official [Playwright browser instructions](https://playwright.dev/python/docs/browsers).
