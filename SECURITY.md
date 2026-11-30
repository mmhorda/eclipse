# Security policy

Eclipse runs commands, edits files and talks to a model, so the things worth reporting are the
ones where a promise it makes does not hold. Report those privately. Please do not open a public
issue for anything in the list below: an issue is indexed and quoted long before it is fixed.

## Reporting

Use GitHub's private vulnerability reporting on this repository:

**https://github.com/mmhorda/eclipse/security/advisories/new**

That channel is private to the maintainer. If it is unavailable, open an issue that says only
"security report, please contact me" and nothing else, and a private channel will be opened.

What helps: the version (`eclipse --version`), the surface (CLI, full-screen interface, the
dashboard, the gateway, cron), the configuration that mattered, and the shortest sequence that
shows the problem. A reproduction beats a description every time.

This is a one-person project with no bug bounty. Reports are answered as time allows, and a fix
lands as an ordinary commit and a release note, crediting the reporter unless asked not to.

## In scope

- **Escaping the tool sandbox.** `[tools] shell_isolate` (`process` or `fs`, bubblewrap) or
  `[tools] shell_allowlist` letting a model-issued command reach a path, a process or a host it
  was documented as unable to reach.
- **Writing outside the workspace.** `[tools] workspace_root` not holding, through any tool
  (`write_file`, `patch`, `script`, a plugin, an MCP server), including via symlinks or `..`.
- **Defeating an approval.** A call that should have parked at `[cli] approval = "ask"` running
  without one; an unanswered approval being treated as consent; `eclipse approve` resuming a run
  with more than the call it answered.
- **The update channel.** A release tarball, digest or version check that can be made to install
  something other than the published artefact, or a swap that leaves a mixed-version set.
- **The dashboard's boundary.** Breaking the loopback-only rule, the bearer token on `/v1`, or
  the origin/CSRF guard on a state-changing route from a page the user did not intend.
- **Leaking secrets.** A key from `.env`, a provider header or a bearer token reaching a log,
  a session store, a transcript, a trace/cassette, or the dashboard.
- **Plugin and MCP process boundaries.** A plugin or MCP server reaching what the manifest and
  the reduced environment say it cannot.

## Not what this file is for

- **Prompt injection of the model itself.** A hook is policy, not authorization (that decision
  is written down in `docs/TODO.md`): if the model can be talked into *asking* for something, the
  tool, the plugin process or the OS sandbox is what has to refuse. A model being persuaded is a
  finding only when it gets past one of those.
- **Anything that needs the attacker to already have the user's shell, `~/.eclipse`, or their
  provider credentials.** At that point they are the user.
- **The cost of a run, or a model doing something silly with no boundary crossed.** Those are
  ordinary issues, and welcome as such.

## Supported versions

The latest release on `main` is what is supported. `eclipse upgrade` is the fix path; there are
no backports to earlier tags.
