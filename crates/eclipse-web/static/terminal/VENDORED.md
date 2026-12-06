# Vendored xterm.js

The dashboard's terminal pane (`#813`) renders in [xterm.js](https://xtermjs.org/). The files in
this directory are copied verbatim from the published npm packages and compiled into the binary
with `include_str!` — there is no build step, no bundler and no npm dependency for the Rust tree.

| file | package | version | upstream |
| --- | --- | --- | --- |
| `xterm.js` | `@xterm/xterm` | 6.0.0 | <https://www.npmjs.com/package/@xterm/xterm> |
| `xterm.css` | `@xterm/xterm` | 6.0.0 | <https://www.npmjs.com/package/@xterm/xterm> |
| `addon-fit.js` | `@xterm/addon-fit` | 0.11.0 | <https://www.npmjs.com/package/@xterm/addon-fit> |

Vendored: 2026-12-06. Both packages are MIT; `LICENSE` is the copyright notice they ship, which
covers the addon as well.

## Checksums

```sh-sum
14903579ff54664cd72f8e8699e6961a6272c21863ec1c3b118cdc8af5d4a972  xterm.js
854a7c0fb70e8b1a083c16797ab827299fb18744f5ad34f227b48337e33293c6  xterm.css
ba3ea256ce0620a0992a197d6c9baea64823fc93d8da07a9e366ca9943c18527  addon-fit.js
```

Verify from this directory:

```sh
awk '/^```sh-sum$/{f=1;next}/^```$/{f=0}f' VENDORED.md | sha256sum -c -
```

## Do not hand-edit

These files are upstream releases, not project code. To move to a new version, replace the files
and the three hashes **in the same commit**, bump the versions in the table, and re-run the check
above — a page-side patch here is a patch that evaporates on the next refresh.

The URLs the files are served under (`/static/terminal/xterm.js` and friends) are the plain ones,
so the assets carry a long `immutable` cache lifetime and the *file* is what changes, not the URL.
