---
name: skill-authoring
description: "Use when writing or fixing a SKILL.md so a later session actually benefits from it"
version: 1.0.0
license: MIT
requires: [skill_manage, skill_view, shell]
metadata:
  hermes:
    tags: [skills, authoring, memory, procedure]
---

A skill is read by a session that has none of your context. It works only if the description alone
makes that session load it, and the body then tells it something it could not have guessed.

## The description is the whole interface

Only the name and description sit in the prompt. Everything else waits for `skill_view`. So the
description names the **trigger**, not the topic:

- Good: `Use when a render fights the resident model for VRAM: how to evict and hand back.`
- Useless: `Notes about ComfyUI and GPU scheduling.`

Target one line, roughly 90 characters, starting "Use when…". If two skills would both match a task,
the descriptions are too vague and the wrong one loads.

## One rule per lesson, imperative, with the why

Write from the second line of the body as instructions, not as a report: "Check the bind address
before trusting a LAN URL, because the aggregator only publishes on loopback."

Every rule earns its place by having been wrong once. A rule without a why is folklore the next
session will quietly drop. Keep the body dense — 40 to 120 lines is a good shape; a skill longer than
that is usually two skills or a reference file.

State the shape of the failure, not the incident: no dates, no issue numbers, no "during yesterday's
session". The lesson has to read as true a year from now.

## Never name a tool the agent does not have

A skill that says "call `browser_navigate`" on an install with no browser tool is worse than no
skill: it is trusted instruction into a wall, and the session will improvise around it. Check the
surface first (`eclipse tools list`), and put the expectation in frontmatter so the index can say it:

```yaml
requires: [shell, read_file, patch]
```

Say what the skill cannot do on this install too. "There is no browser here; if a page needs one,
say so" is a rule that keeps the next session honest.

## Extend before you add

Load the neighbouring skill first (`skill_view`, or `skill_search` when the index was cut short). A
second skill on the same subject splits the knowledge and neither gets loaded. Patch the existing one
— `skill_manage` with `patch` keeps it one file and one history:

```text
skill_manage(action="patch", name="comfyui", old="…", new="…")
```

Depth goes in `references/<topic>.md` via `write_file`, and the body links to it. That keeps the
loaded body short and the depth available.

## Mind the index budget

The index has a budget (`[skills] index_budget_chars`, 4000 by default) and entries are kept
narrowest-scope-first. Past the budget, skills are silently left out of the prompt — still loadable
by name, invisible to a session that does not already know to ask. So: keep descriptions tight, and
when the index note says skills were left out, that is the signal to merge or delete, not to add.

## Verify it loads

```bash
eclipse skills validate          # one line per broken skill
eclipse skills list              # source and path — where did it actually come from?
```

Then load it the way a session would: `skill_view` and read what came back. A frontmatter typo
(`name` missing, no `---` line) makes the whole skill invisible, and `skills list` is the only place
that says so.

## Never store a secret, and never store a machine's private shape

A skill is re-read in every future session and may be copied to another machine. No tokens, no
passwords, no internal hostnames that only resolve on one LAN, no absolute paths belonging to one
user's home. Put the command shape in the skill and the value in config.
