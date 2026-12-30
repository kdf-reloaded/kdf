# Continuous integration: no second run for the same content

A full run of the `Tests` workflow is about thirty jobs and three and a half runner hours. Many
commits change only documentation, and for them a full run tests content that already passed.
The `Tests` workflow therefore skips its builds and tests when the same CI-relevant content
already passed a full run, and says which run that was. Nothing is tested less: a result is
reused only for identical content, and every doubt means a full run.

- The logic is one script: [`scripts/ci-fingerprint.sh`](../scripts/ci-fingerprint.sh).
- Its self-test: [`scripts/ci-fingerprint-test.sh`](../scripts/ci-fingerprint-test.sh).
- The wiring is the `fingerprint` job and the `tests-passed` job of
  [`.github/workflows/test.yml`](../.github/workflows/test.yml).

## Which workflows take part

Only `Tests` (`test.yml`). It is the workflow behind the one required status check,
`tests-passed`.

| Workflow | Takes part | Why |
|---|---|---|
| `Tests` (`test.yml`) | yes | builds and tests; required check `tests-passed` |
| `Release` (`release.yml`), `Staging Build`, `Dev Build`, `Dev Build with RPC Dump`, `Build *` | no, always in full | they produce binaries; the commit id and date are built into `kdf`, so equal content does not mean equal artifacts |
| `Check C header`, `Security Audit` | no | they already start only for the paths they read, and are not required checks |
| CodeQL | no | it is GitHub's default setup, not a workflow file of this repository, and has no hook for this |

## The exclusion list

Every tracked file is CI-relevant unless a pattern of the exclusion list matches it. The list is
the `EXCLUDE` array at the top of `scripts/ci-fingerprint.sh`:

| Pattern | Files | Why they can be left out |
|---|---|---|
| `docs/**` | everything under `docs/`: guides, plans, the CRD, release test records, the public key | no job of `Tests` reads them; no Rust source, build script, test or CI script opens a file under `docs/` |
| `*.md` | Markdown files in the root directory only: `README.md`, `CHANGELOG.md`, `AGENTS.md`, `CLAUDE.md` and the like | the same; the root `Cargo.toml` has no package that could include them |

The patterns are git pathspecs with `glob` magic, counted from the repository root: `*` does not
cross a `/`, `**` does. So `*.md` does not match `mm2src/trezor/README.md`.

Everything else stays relevant, on purpose also where a change cannot affect a test: all of
`.github/` (workflows, agent files, templates), `LEGAL/`, `Cargo.toml` and `Cargo.lock` files,
`rust-toolchain.toml`, `rustfmt.toml`, `.cargo/`, `scripts/`, the Dockerfiles, `tools/`, and
every file under `mm2src/`, `rust-lightning-patched/` and `vendor-patches/`, their Markdown files
and test fixtures included.

`Tests` has no job that checks documentation. If one is added, it must not carry the `if:` line
of the skipped jobs (see [Adding a job](#adding-a-job-to-tests)).

To add a pattern, show that no job of `Tests` reads the files, add the pattern with its reason
to `EXCLUDE` and to the table above, and add a case to the self-test. A change of the list
changes the script, which is itself CI-relevant, so no earlier result is reused across it.

List what a commit contributes:

```sh
scripts/ci-fingerprint.sh files [<commit>]      # the CI-relevant files
scripts/ci-fingerprint.sh excluded [<commit>]   # the files left out
scripts/ci-fingerprint.sh fingerprint [<commit>]
```

## The fingerprint

The fingerprint is the SHA-256 hash over

1. the epoch (the number `EPOCH` in the script),
2. the exclusion list, and
3. for every CI-relevant file of the commit: its mode, its git blob id and its path, in the byte
   order of the paths.

It is computed from the commit's tree with git, not from the work tree. It does not depend on
the commit id, the message, the author, the date, the parents or the locale. Two commits with
the same relevant files have the same fingerprint; a changed, added, removed, renamed file or a
changed file mode gives another one.

For a pull request the fingerprint describes the merge commit that GitHub builds and the jobs
test (`refs/pull/<n>/merge`), not the head of the branch.

## When a result is reused

The `fingerprint` job computes the fingerprint and then decides, in this order:

1. **Always full**, whatever ran before:
   - the weekly scheduled run;
   - a manual run, unless `force_full` was switched off;
   - a run for the release lines: a push to `staging` or `main`, or a pull request into them;
   - a pull request with the label `ci-full`;
   - an event other than `push`, `pull_request` and `workflow_dispatch`.
2. It reads the latest 100 completed runs of `Tests` and walks them from the newest. Left out
   are: the current run, cancelled runs, runs older than 14 days, and runs that did not start
   from a branch of this repository (a run for a pull request from a fork never counts, neither
   as a proof nor as a failure).
3. Every other run is checked. **Nothing an earlier run stored or printed is believed:**
   - GitHub's own run record must name the commit the run tested: the head commit for `push`,
     `schedule` and `workflow_dispatch`; for `pull_request` the merge commit from which the run
     loaded its reusable workflow, which must have the run's head commit as its second parent;
   - that commit is fetched, and its fingerprint is **computed again, here, from that commit**.
4. A run that cannot be checked like this (no tested commit in its record, a commit that cannot
   be fetched, a merge commit that does not fit its head, a fingerprint that cannot be computed)
   may be the newest run of this content. If it did not succeed, the walk ends: **full**. If it
   succeeded, it is passed over: it could at most have been one more proof.
5. The newest checked run with the same fingerprint decides:
   - it succeeded and every one of its jobs was executed and succeeded: **reuse**, with a link
     to it;
   - it succeeded but skipped jobs, so it reused a result itself: it proves nothing, the walk
     goes on to older runs. A reuse is never the proof for another reuse, and the link always
     names the run that did the builds and tests;
   - it failed, or one of its jobs did not succeed: **full**.
6. The API not available, a run list that cannot be read, no run with this fingerprint:
   **full**.

"Every one of its jobs" includes the jobs that are not required: `docker-tests`,
`trezor-emulator-tests`, `windows-io`, `aarch64-linux` and `external-network-tests`. A flaky
failure of one of them in the newest run of a content therefore blocks the reuse for that
content until a new full run of it passes.

Because the workflow files are part of the fingerprint, a run with the same fingerprint ran the
same jobs with the same commands.

## What a reused run looks like

- `fingerprint` and `fmt` run and succeed. `fmt` is cheap and is never skipped.
- Every build and test job is shown as skipped.
- `tests-passed` runs and succeeds, so the required check is green. It carries a notice with the
  link to the run that did the builds and tests; the run's summary page has the same link, the
  fingerprint and the reason.

`tests-passed` accepts skipped jobs only in this one case: the `fingerprint` job succeeded and
reported a reuse with a run link, `fmt` succeeded, and every other job it waits for is exactly
`skipped`.

If the `fingerprint` job itself fails (its checkout, the self-test of the script, or the script),
nothing is built or tested in that run and `tests-passed` fails. This is on purpose: a broken
decision must show as a red run, not as a full run that hides it. Fix the cause or re-run the
job.

No workflow-level path filter is used. A workflow that does not start leaves a required check
waiting forever; here the workflow always starts and the required check always reports.

## Forcing a full run

- **On a pull request:** add the label `ci-full`, then push a commit or choose "Re-run all jobs"
  on the latest `Tests` run. The label is read when the run starts, so adding it alone starts
  nothing. Remove the label to return to the normal behavior.
- **On any branch:** Actions → Tests → "Run workflow", with `force_full` checked (the default).
  With `force_full` unchecked, a manual run follows the same reuse rules as a push.
  A manual run of a pull request's branch reports on the same head commit. If it is cancelled,
  its failed `tests-passed` stays on that commit until a newer run reports; a manual run with
  `force_full` unchecked then adds a passing one.
- **For everything:** raise `EPOCH` in `scripts/ci-fingerprint.sh` by one. Every earlier result
  becomes unusable. Do this after a change of a build input that is not a tracked file, for
  example a repository secret or variable that a job reads.

## The weekly full run

`Tests` runs in full every Monday at 03:23 UTC on the default branch. It exists to notice a
change outside the repository: a new runner image, a moved download, a changed container image.
If it fails, its failure is the newest result for that content, so the next run with the same
fingerprint is full again instead of reusing an older success.

## Limits and assumptions

- **The runner image is not part of the fingerprint.** GitHub does not record the image version
  of an earlier run in a place this job can trust, so it cannot be compared. What covers it: the
  Rust toolchain, the formatter's nightly, protoc, geth and the container images are pinned in
  tracked files; a reused run is at most 14 days old; and the weekly full run. The image of the
  `fingerprint` job is printed in the run summary for reference.
- **The commit id and date are built into the `kdf` binary**, so two full runs of equal content
  build binaries that differ in the version string. The tests that read that string check its
  form or compare it with itself, so they pass for any commit id. Workflows that publish
  binaries do not take part for this reason.
- **A job of `Tests` must not depend on the event or the branch.** A pull request run can be the
  proof for the push that merges it, and the other way round. A job that behaves differently per
  event or branch would break this; raise `EPOCH` if such a job is ever added, and change the
  script to keep the events apart.
- **Pull request runs can be checked only while `Tests` calls a reusable workflow** (today the
  job `aarch64-linux`). GitHub records the tested merge commit only for such a call. Without
  one, no pull request run can be the proof, and every failed pull request run among the latest
  runs ends the walk, so nearly every run is full.
- **Fork pull requests** are decided by the same rules and can reuse a result from this
  repository's own runs; their runs are never the proof for anything.
- **In-flight runs are not waited for.** If the run that would be the proof is still going, or
  was cancelled by a newer push, the new run is full, as before this mechanism.
- The fingerprint uses git's blob ids. A run is accepted only from this repository's own
  branches, so the content behind those ids was pushed by someone with write access.

## Adding a job to `Tests`

- A job that builds or tests: add `fingerprint` to its `needs:` and the line
  `if: needs.fingerprint.outputs.mode != 'reuse'`. Without them the job simply runs every time,
  which is safe.
- A job that reads excluded files, such as a documentation check: no `if:` line, so it runs on
  every commit.
- A job that should be required: add it to the `needs:` of `tests-passed`, as before.

## Trying it locally

```sh
scripts/ci-fingerprint-test.sh                                    # the self-test, no network
GITHUB_REPOSITORY=kdf-reloaded/kdf scripts/ci-fingerprint.sh decide [<commit>]
```

`decide` prints what a run for that commit would do and why. It only reads: the GitHub API
through `gh`, and commits that are already in the clone. It fetches nothing unless `CI_FETCH=1`
is set, as the workflow does, so by hand it answers "full" more often than a runner would: a
failed run whose commit is not in the clone cannot be checked. Both scripts are written for
Linux (bash 4.4 or newer, git, jq, GNU coreutils).
