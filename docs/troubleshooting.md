---
sidebar_position: 10
---
# Troubleshooting

## No active profile

Run `ign profile list`, then `ign profile use dev` with the intended profile name. Check that the environment variable referenced by the profile is set in the shell running `ign`.

## Authentication rejected

Run `ign doctor`. For an Ignition 8.3 native REST endpoint, use the full API token in `name:key` form. A 401 indicates rejected authentication. A 403 indicates that the token was recognized but the requested access was refused. Check the token's security level, gateway permissions, and HTTPS requirements.

## WebDev routes are missing

Tag value/config verbs refuse with `routes_not_deployed` until the CLI's routes are on the gateway: `ign webdev deploy`. If they refuse with `route_version_mismatch`, your deployed routes are older than the CLI — re-run `ign webdev deploy` (never pin an old CLI version to match stale routes). `ign webdev status` shows the per-route version handshake.

## MCP or LSP transport misbehaves

After any upgrade, make sure the client launches the NEW binary: PATH resolves the installed `~/.cargo/bin/ign`, not a repo build — run `ign --version` exactly as the client would see it, and re-run `cargo install ignition-cli` after transport-affecting changes. `ign mcp serve` clients that see connection-closed on startup are almost always launching a stale pre-transport binary.

The CLI requires its own route bundle for runtime tags, alarms, and history. Read the WebDev section of the [reference](https://thethoughtagen.github.io/ignition-cli/docs/reference/commands/) before running `ign webdev deploy`. Deploying replaces the CLI-owned route project.

## `deploy projects` refuses `release_drift`

The check found live project files or owned tags that equal neither the release the gateway last received nor the release you are deploying. The deploy would overwrite them. The message lists the first 10 entries, files by path and tags as `tag:<provider>/<path>`, then says how many more there are. Nothing was written.

The gateway holds content that no release holds, for example a Designer edit that never reached the repo. A file or tag that equals either release is fine. A tag's runtime value is ignored, but below `_types_/` a UDT definition's member value is the type's default, so a change to it counts as drift.

Do one of these:

- Put what the gateway holds into the repo, release it, and deploy that release.
- Overwrite it on purpose: rerun with `--allow-release-drift <REASON>`, 1 to 500 characters. The reason is kept in `data.release_drift.allowed` and in the run's `run.json`.

`ign deploy projects --check` refuses the same way and lists the same entries, so run it first. If the refusal is `deploy_journal_present` instead, an earlier run was left unfinished: run the command the message names to undo it.

## `deploy projects` refuses `release_drift_unverifiable`

The deploy cannot look for live content that no release holds, because the release the gateway last received cannot be read from `--repo`. The message names its tag. Either the tag is not in `--repo`, or the files at that tag are not a project this version can read, for example the tag has no `project.json` at `--repo`'s path. When `--repo` is a subdirectory of its git repository, the tag is read at that same path.

- Fetch the tags: run `git fetch --tags` in `--repo` and try again. In GitHub Actions, check out with `fetch-depth: 0`. The `ign` composite actions already do.
- If the tag cannot be fetched, or it is there and its files are not a project, deploy without the comparison: rerun with `--allow-release-drift <REASON>`. `data.release_drift.status` is then `not_checked` with the reason `previous_release_unreadable`.

## Import or resource update behaves unexpectedly

Some resource edits use an export / overwrite-import cycle for the whole project. Concurrent Designer changes can be replaced. Read the command's operation notes and inspect a development copy before applying the operation to shared work.

For a bug report, include `ign version`, the subcommand, gateway version, and a redacted error. Open an [issue](https://github.com/TheThoughtagen/ignition-cli/issues).
