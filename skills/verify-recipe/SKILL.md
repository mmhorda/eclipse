---
name: verify-recipe
description: "Use when you finish building something: declare how the project builds and is tested, and prove it"
version: 1.0.0
license: MIT
requires: [shell, write_file, read_file]
metadata:
  hermes:
    tags: [verification, recipe, build, test]
---

A project that declares nothing can be described but not checked. Before you report a build as
finished, the project must say how it builds and how it is tested — in a file, not in your summary.

## One project, one directory

A recipe is keyed by the directory it describes. Build `workspace/snake/` and `workspace/tetris/`,
never both in `workspace/`. Two programs in one directory means the second inherits the first one's
recipe, and a run there is judged by a promise about a different program.

## Write it with the tool, not by hand

From the project root:

```text
eclipse verify --detect-only    # what this build infers from the tree, and why it says so
eclipse verify --save           # write it
eclipse verify                  # run it; the verdict is the evidence
```

`--detect-only` writes nothing and is always safe to run first. `--save` writes the project's own
`.eclipse/environment.json` when it has one, and otherwise `~/.eclipse/recipes/<hash>.json` — either
way, `eclipse verify` prints `recipe: <path>` so you can read what was written. Neither one runs
anything, so neither one exits `0`: both answer `2`, "nothing was proven", and `0` stays what a
recipe that actually passed answers.

If detection proposes nothing for your tree, write the file yourself with `write_file`. This is the
whole shape, and it parses:

```json
{
  "version": 1,
  "recipe": {
    "name": "snake",
    "build": [],
    "test": ["node --test tests/game.test.js"]
  }
}
```

`name` is what the report calls the project; `build` and `test` are lists of shell commands, each
run from the project root in order. Everything else — `bootstrap`, `start`, `port`,
`readiness_path`, `evidence`, `kind` — is optional, and an empty list means "this phase does not
exist here".

## The test command is the whole point

A recipe with a `build` and no `test` reports `unverified` and says so. Honest, and also a project
nobody can check. Your job is the `test` command.

- **It must be able to fail.** Write it, break the thing it covers, watch it go red, put it back. A
  test you have only ever seen pass is a test you know nothing about.
- **Assert behaviour, not presence.** `index.html exists`, "the string appears in main.js", and
  `node --check` are tests of the filesystem, not of the program.
- **One command, from the project root, non-zero on failure.** Anything needing a service you did
  not start will fail the next run for a reason nobody can reproduce.
- **Never weaken it to make it pass.** A failing phase found something: fix the code, fix the
  command, or say plainly that this part is not covered. Editing the assertion until it is green is
  the one move that makes the whole gate worthless.

Shapes that work for a single-file browser game — no browser, no server:

```text
node --test tests/game.test.js    # node 20+, DOM stubbed inside the test
node tests/smoke.js               # board size, spawn, collision, line clear, asserted
```

and for compiled or scripted projects: `cargo test`, `pytest -q`, `ctest --test-dir build`,
`npm test`, `python3 -m unittest`.

## The run that writes a recipe is not certified by it

By design, a recipe written during this run does not count for this run: the verdict comes back
`unverified`, with the reason stated, and the next run in that directory is held to it. So:

1. write the recipe and the test,
2. run `eclipse verify` once, so you know what it actually reports,
3. report that verdict and the command. `verdict: pass` is evidence; "it should work" is not.

Exit codes: `0` pass, `1` fail, `2` unverified (including `--save` and `--detect-only`, which run
nothing), `4` no recipe.

## When the recipe itself is wrong

A command that is not on this machine, a path that was renamed, a phase that wants a service — fix
the recipe and say what you changed, in the same message. A recipe that quietly stops covering the
thing it was written for is worse than none, because it reports green.
