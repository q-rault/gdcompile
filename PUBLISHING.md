# Publishing

A release is one run of **Cut release**, from the Actions tab. There is no local release command.

Cut release commits the new version and pushes a `v<version>` tag, which starts **Publish release** (`.github/workflows/release.yml`). Publish release checks that the tag matches the version in `Cargo.toml`, publishes to crates.io (trusted publishing, no token; run again, it skips what crates.io already has), then creates the GitHub release, which has no binary archives: gdsuite builds gdcompile in from crates.io. Tags with a prerelease suffix (`v1.3.0-rc.1`) become GitHub prereleases and are not sent to gdsuite.

## Releasing

**Actions → Cut release → Run workflow**, on `main`:

| Input | Values |
| --- | --- |
| bump | `patch`, `minor` or `major` |
| pre | `none` for a stable release, or `alpha`, `beta`, `rc` |
| version | an exact version instead, such as `1.3.0-rc.1` (overrides the two above) |
| dry run | pick the version and run the tests, push nothing |

It updates `Cargo.toml` and `Cargo.lock`, runs the tests (only `cargo check` when main's CI already passed on that commit), merges `release: v<version>` into `main` through a pull request it opens and merges itself (`main` takes no direct push), pushes the tag and starts Publish release. The run summary shows the version it picked.

How the version is picked, from the current one:

| Current | bump | pre | Next |
| --- | --- | --- | --- |
| 1.2.3 | patch | none | 1.2.4 |
| 1.2.3 | minor | none | 1.3.0 |
| 1.2.3 | major | none | 2.0.0 |
| 1.2.3 | minor | beta | 1.3.0-beta.1 |
| 1.3.0-beta.1 | minor | beta | 1.3.0-beta.2 |
| 1.3.0-beta.2 | minor | rc | 1.3.0-rc.1 |
| 1.3.0-rc.1 | minor | none | 1.3.0 |
| 1.3.0-rc.1 | major | none | 2.0.0 |

From a prerelease, a bump that already leads to its version stays on it, so keep the same `bump` through the betas, the release candidates and the release. Going back (from `rc` to `beta`) is refused. To see a pick without releasing, run Cut release with **dry run**, or `python scripts/release.py next-version minor rc`.

## When a release fails

- **Publish release failed on a transient error** (runner or network): open the run and use **Re-run failed jobs**.
- **It needs a fix, and crates.io does not have the version yet**: delete the tag (Code → Tags, or `git push origin --delete v<version>`) and the GitHub release if one was created, merge the fix to `main`, then run Cut release with **version** set to the same version. It tags `main` as it is, since the version is already there.
- **crates.io already has the version**: it cannot be published again. Release the fix as the next patch.

## Automation set up once

### Telling gdsuite: `GDSUITE_TRIGGER_TOKEN`

After a stable release, Publish release starts gdsuite's pin-tools workflow, which opens or updates gdsuite's PR pinning this release. That needs the `GDSUITE_TRIGGER_TOKEN` secret here; [gdsuite's RELEASING.md](https://github.com/q-rault/gdsuite/blob/main/RELEASING.md) says how to create it. Without it, the release still succeeds and warns that gdsuite was not told.

### Following gdanalyzer: `DEPENDENCY_PR_TOKEN`

**Update gdanalyzer** (`.github/workflows/update-gdanalyzer.yml`, which calls gdsuite's reusable `update-crate.yml`) keeps one PR open, on the `auto/update-gdanalyzer` branch, that moves the `gdanalyzer = "..."` requirement in `Cargo.toml` and `Cargo.lock` to gdanalyzer's latest stable release. gdanalyzer's Publish release starts it; it can also be run from the Actions tab. Once CI passes on its latest commit, **Merge automatic PRs** (`.github/workflows/merge-auto-prs.yml`) merges it with `DEPENDENCY_PR_TOKEN`; if the PR changed nothing but `Cargo.toml` and `Cargo.lock`, it then starts Cut release with a patch bump, and gdsuite's pin PR follows. If CI fails, push the needed changes to the branch: it merges once CI passes, and releasing is then yours.

A PR opened with a workflow's default token gets no CI, so it needs a token of yours: the `gdsyntax update PRs` fine-grained token of the other tools (**Contents** and **Pull requests**: Read and write), with `q-rault/gdcompile` added, stored with `gh secret set DEPENDENCY_PR_TOKEN -R q-rault/gdcompile`. Without it, the PR is opened but neither tested nor merged by itself.
