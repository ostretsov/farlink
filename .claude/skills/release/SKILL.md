---
name: release
description: Release a new Farlink version - commit and push any work not committed yet, bump `version` in Cargo.toml (and Cargo.lock), run the tests, commit, tag vX.Y.Z and push to GitHub so CI builds the GitHub Release. Use when asked to bump the version, release, cut or publish a new Farlink version. Argument - patch (default), minor, major, or an exact X.Y.Z.
---

# Bump Farlink's version, commit, tag and push

Pushing a tag `vX.Y.Z` makes `.github/workflows/build.yml` build Linux x86_64/ARM64 + Windows and
publish a GitHub Release. The workflow **fails if the tag differs from `version` in Cargo.toml**, so
the commit and the tag must always go out together.

Argument: `patch` (default), `minor`, `major`, or an exact version like `0.3.0`.

## 1. Check the repository (stop and tell the user if any check fails)

Run everything from `/home/artem/farlink`.

```sh
cd /home/artem/farlink
git rev-parse --show-toplevel   # must print /home/artem/farlink
```

* If it prints `/home/artem` (the home-folder dotfiles repo, which ignores everything) or fails, the
  project has **no repository of its own yet**. Never commit Farlink into the home repo. Stop and offer
  to set it up: `git init -b main`, first commit, `git remote add origin git@github.com:<user>/farlink.git`.
  The user creates the GitHub repo.
* `git remote get-url origin` must point to GitHub.
* `git branch --show-current` must be `main`.
* `git fetch origin` and then `git status -sb` must not say `behind`. If it does, stop: the user decides
  whether to pull.
* Uncommitted changes (`git status --short`): asking for a release means releasing the current work,
  so commit it **before** the release commit, without asking. Read `git diff` and give it its own commit
  with a message saying what changed and why (not "Release …"), ending with the session's attribution
  lines. Stage files by name, not `git add -A` blindly: files listed in `.gitignore` (`target/`, `dist/`,
  `shots/`) never go in. Stop and ask only about files that look unintended: secrets (`.env`, keys,
  `state.json`, `host.json`), data folders a test or server run left behind (`farlink-data/`, `data/`),
  large binaries, or anything unrelated to the work of this session.
* Commits not pushed yet (`ahead` in `git status -sb`) are fine: they go out with the release push.

## 2. Work out the new version

```sh
cur=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)
```

* patch: `0.1.4 → 0.1.5`. minor: `0.1.4 → 0.2.0`. major: `0.1.4 → 1.0.0`.
* An exact version must be `X.Y.Z` and greater than `$cur`.
* The tag must not exist yet: `git tag -l v$new` and `git ls-remote --tags origin v$new` both print nothing.

Tell the user `$cur → $new` in one line, then continue (they asked for the bump, so there's no need to
ask again).

## 3. Tests must be green (GitHub CI does the rest)

```sh
make test               # must pass: stop and report if anything fails
cargo check --locked    # Linux compile check
```

Windows is left to GitHub CI: this machine has no C++ cross-compiler (OpenH264 needs one), so
`make check` can't run here, so don't run it and don't stop because of it. That's safe because in
`.github/workflows/build.yml` the `release` job needs `dist` (every build, after `test-linux`),
`test-windows` and `try-windows` (both programs start on a clean Windows). A tag whose Windows build or
tests fail produces **no** GitHub Release, so servers never see it.

Never release when `make test` is red. A work commit from step 1 then stays local and unpushed: say so
in the report, so the user can fix the problem first.

## 4. Bump

Change only the `version = ` line in the `[package]` section of `Cargo.toml`. It is the first
`^version = ` line in the file; dependency versions are inline tables and never start a line.

```sh
sed -i "0,/^version = \".*\"/s//version = \"$new\"/" Cargo.toml
cargo update --workspace --offline   # updates only farlink's own entry in Cargo.lock
git diff --stat                      # expect Cargo.toml and Cargo.lock only (plus files the user approved)
git diff Cargo.lock                  # exactly one line: farlink's version
```

If `--offline` fails, run `cargo update --workspace` without it. If Cargo.lock changes anything besides
the `farlink` package version, undo with `git checkout Cargo.lock` and use `cargo check --offline` instead.

**Never commit until Cargo.lock says `$new`.** `cargo update` can print "Updating farlink … -> v$new"
and still leave the file unchanged (v0.1.82: the lock kept 0.1.81, CI's `--locked` build refused the
tag, and it had to be cancelled and released again as 0.1.83). Check it, and if it is stale, change
that one line yourself and prove it with `--locked`:

```sh
grep -A1 '^name = "farlink"$' Cargo.lock    # must show version = "$new"
# stale: edit just that version line (the entry right after name = "farlink"), then
cargo check --locked                        # must pass: this is what CI runs
```

Release notes: if `README.md` or other docs show a specific version number, update it too
(`grep -rn "$cur" --include='*.md' .`).

## 5. Commit, tag, push

```sh
git add Cargo.toml Cargo.lock   # the work itself was committed in step 1
git commit -m "Release v$new" -m "<attribution lines for this session>"
git tag -a "v$new" -m "Farlink $new"
git push --atomic origin main "v$new"
```

* End the commit message with the attribution lines the current session tells you to use for commits.
* `--atomic` pushes the branch and the tag together, or neither. The branch push also carries the work
  commits from step 1 and any earlier unpushed ones.
* If the push is rejected, do **not** force-push. Leave the local commit and tag in place, report the
  error, and let the user decide (after a pull, recreate the tag on the new commit with `git tag -f`).

## 6. Watch the build; every CI failure gets a test

Follow the tag's run with the `gh` CLI (in a background loop that stops when the run completes or any job
fails, polling every 30 s; never `sleep` in the foreground):

```sh
gh api "repos/<owner>/<repo>/actions/runs?per_page=5" -q '.workflow_runs[]|"\(.id) \(.head_branch) \(.status) \(.conclusion)"'
gh api repos/<owner>/<repo>/actions/runs/<run>/jobs -q '.jobs[]|"\(.id) \(.name) \(.status) \(.conclusion)"'
gh api repos/<owner>/<repo>/check-runs/<job>/annotations -q '.[]|"\(.path):\(.start_line) \(.title)\n\(.message)"'
gh api repos/<owner>/<repo>/actions/jobs/<job>/logs | grep -E 'FAILED|panicked' -A12   # full log
```

Done when the `GitHub Release` job succeeded and `gh api repos/<owner>/<repo>/releases/tags/v$new` lists the assets.

If any job failed (the release is then skipped, so nothing reached servers):

1. Read the failure (annotations first, then the log). Also look at the earlier failed runs (`main` pushes
   too): a test failing now and then is flaky, and the same one keeps coming back.
2. **Cover it with a test before fixing it**: write a test that fails the way CI failed, see it fail
   (with the old code in place), then fix and see it pass. A doc comment on the test names the CI
   failure (`/// CI (Windows, vX.Y.Z): …`). For a flaky test, force the timing it lost (a long retry
   time, a slow step, an early read) so it fails every time, not now and then. Only when the mistake
   was a timing assumption inside a test (the test read something before it was ready), the fixed
   test itself is the cover: say so in the report.
3. `make test`, commit the fix + its test, then release the **next patch version** with this skill from
   step 1 (never move or reuse a pushed tag), and watch that build the same way.

## 7. Report

In a few lines:

* The work commit(s) made in step 1 (hash + one line each), `$cur → $new`, the release commit hash, the tag.
* CI: `https://github.com/<owner>/<repo>/actions`. The release appears at
  `https://github.com/<owner>/<repo>/releases/tag/v$new` once the build finishes (about 15-20 minutes).
  Whether the build succeeded (step 6); each CI failure found, the test that now covers it and the
  version that carries the fix. Get `<owner>/<repo>` from `git remote get-url origin`.
* Servers installed with `--github OWNER/REPO` (`update_from_github` in their config) pick the release
  up within an hour of it appearing: they update themselves, then the computers. Other servers need
  `farlink-server publish $new <dir>` by hand.
* If a release asset is renamed in `build.yml`, `src/server_update.rs` (`ASSETS`) must change with it,
  or servers stop finding it.
