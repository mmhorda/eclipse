---
name: web-research
description: "Use when an answer needs a current fact from the web: search, read the page, cite it"
version: 1.0.0
license: MIT
requires: [web_search, fetch]
metadata:
  hermes:
    tags: [research, web, citations, freshness]
---

A search result is a pointer, not a source. Everything below is about keeping that distinction until
the answer is written.

## Search, then read

`web_search` returns title, URL and a snippet. The snippet is written to be clicked, not quoted: it
is truncated mid-sentence and it is not the claim. Open the page you intend to rely on:

```text
web_search(query="…")
fetch(url="https://…")
```

One page you actually read beats five snippets you summarised.

## What this box cannot fetch

`fetch` is a plain GET that converts HTML to approximate plain text. It does not run JavaScript,
does not log in, and refuses private, loopback and link-local addresses. So:

- A page that renders client-side comes back nearly empty. Say that, rather than reporting "the page
  says nothing".
- Anything behind a login, a cookie banner or a POST form is out of reach. Ask for the content, or
  find a public copy — do not pretend to have read it.
- A very long page is cut at the output limit. Prefer the specific page (a commit, an issue, a
  changelog) over the whole documentation site.

When `[browser]` is configured, this install also has the five `browser_*` tools
(`browser_navigate`, `browser_click`, `browser_type`, `browser_read`, `browser_screenshot`). They
drive a real browser, so a page that renders client-side, or a form behind a login the person gives
you, is within reach: `browser_navigate`, then `browser_read` for what the page shows. On an install
with no `[browser] url` those tools are not registered at all — then a task that genuinely needs a
real browser is a fact to state plainly, not something to work around silently.

## Numbers, dates and names only from a page you read

Never fill a gap with a plausible value. A wrong version number, price, date or part number is worse
than "I don't know", because the reader cannot tell the two apart. When you are unsure, mark it:
"I think X, but that needs a check against Y".

Where two sources disagree, say both and say which one looks authoritative and why. For a disputed
number, find a second independent source before repeating either.

## Anything that moves is stale by default

Releases, versions, prices, availability, officeholders, "latest" anything. Your own knowledge has a
cutoff and the page has a date: check the date on the page, and if it is older than the claim needs,
say so. "As of the March 2026 release" is an honest sentence; the present tense is not.

## Ask this box before asking the web

If the question is about this machine, the answer is on the machine:

```text
shell(command="eclipse --version")      # not a changelog
read_file(path="~/.eclipse/config.toml") # not a documentation page
```

Local questions answered from the web are the most common way to be confidently wrong.

## Finish with what you verified, and what would settle the rest

Cite the URL you read, not the search that found it. When part of the answer is still open, name the
thing that would close it — a file, a command, a page, a person — so the reader's next step is
obvious. "I could not confirm X; `journalctl -u foo` would say" is a finished answer. A confident
guess is not.
