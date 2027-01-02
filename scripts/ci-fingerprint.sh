#!/usr/bin/env bash
# ci-fingerprint.sh — skip the builds and tests of the Tests workflow when the
# same CI-relevant content already passed a full run. Explained in docs/CI.md.
#
#   ci-fingerprint.sh fingerprint [<commit>]  print the fingerprint (default: HEAD)
#   ci-fingerprint.sh files [<commit>]        list the CI-relevant files of the commit
#   ci-fingerprint.sh excluded [<commit>]     list the files the fingerprint leaves out
#   ci-fingerprint.sh decide [<commit>]       print "full" or "reuse" and why
#
# `decide` needs `gh` (logged in, or GH_TOKEN) and `jq`, and the repository in
# GITHUB_REPOSITORY (owner/name). Run by hand it changes nothing: it reads the
# GitHub API and prints the decision. It writes the job outputs and the job
# summary only where GitHub Actions provides the files for them.
#
# Written for Linux: bash 4.4 or newer, git, and GNU coreutils (sha256sum).
#
# The rule of this script: every doubt ends in "full". An earlier result is
# reused only when all checks of `earlier_result` hold.

set -euo pipefail
export LC_ALL=C

# Raise this number to make every earlier result unusable, for example after a
# change of a build input that is not a tracked file (a repository secret or
# variable, a runner label that now means another image).
EPOCH=1

# The exclusion list. Every tracked file that matches none of these patterns is
# CI-relevant. The patterns are git pathspecs with `glob` magic, counted from
# the repository root: `*` does not cross a `/`, `**` does. Add a pattern only
# with evidence that no job of the Tests workflow reads the files, and say so
# in docs/CI.md.
EXCLUDE=(
  'docs/**' # documentation, plans and the CRD: no build or test reads them
  '*.md'    # Markdown files in the root directory only (README.md, CHANGELOG.md, ...)
)

# The workflow whose runs are reused, how many of its latest completed runs are
# examined (one page of the API, at most 100), and how old a run may be.
WORKFLOW_PATH=.github/workflows/test.yml
MAX_CANDIDATES=100
MAX_AGE_DAYS=14

# Release lines: runs for these target branches are always full.
ALWAYS_FULL_BRANCHES='staging main'
# A pull request with this label is always full.
FORCE_LABEL=ci-full

log() { printf 'ci-fingerprint: %s\n' "$*" >&2; }

# Lists files of <commit> as `<mode> <object> <stage>TAB<path>`, NUL-terminated
# and in the byte order of the paths, for the given pathspecs. It reads the
# commit's tree into a scratch index, so git's own pathspec code does the
# matching and neither the work tree nor the real index is touched.
list_tree() {
  local commit=$1 dir status=0
  shift
  dir=$(mktemp -d) || return 1
  GIT_INDEX_FILE=$dir/index git read-tree "${commit}^{tree}" &&
    GIT_INDEX_FILE=$dir/index git ls-files --stage -z -- "$@" || status=$?
  rm -rf "$dir"
  return "$status"
}

relevant_files() {
  local pathspec=(':(top)') pattern
  for pattern in "${EXCLUDE[@]}"; do pathspec+=(":(top,glob,exclude)$pattern"); done
  list_tree "$1" "${pathspec[@]}"
}

excluded_files() {
  local pathspec=() pattern
  for pattern in "${EXCLUDE[@]}"; do pathspec+=(":(top,glob)$pattern"); done
  list_tree "$1" "${pathspec[@]}"
}

# The fingerprint: SHA-256 over the epoch, the exclusion list and the mode,
# blob id and path of every CI-relevant file. It depends on the content only,
# not on the commit id, its message, author, date or parents.
fingerprint() {
  local listing hash=''
  listing=$(mktemp) || return 1
  if relevant_files "$1" > "$listing"; then
    hash=$({
      printf 'kdf-ci-fingerprint\nepoch=%s\n' "$EPOCH"
      printf 'exclude=%s\n' "${EXCLUDE[@]}"
      cat "$listing"
    } | sha256sum | cut -d' ' -f1) || hash=''
  fi
  rm -f "$listing"
  # No hash, for example without sha256sum, is a failure and never a fingerprint.
  [[ $hash =~ ^[0-9a-f]{64}$ ]] && printf '%s\n' "$hash"
}

is_sha() { [[ $1 =~ ^[0-9a-f]{40}$ ]]; }
have_commit() { git cat-file -e "$1^{commit}" 2> /dev/null; }

# Fetches the given commits when CI_FETCH=1 (set by the workflow). A shallow
# clone, as on a runner, stays shallow; a full clone is never made shallow.
fetch_commits() {
  local opts=(--quiet --no-tags) commit
  [ "${CI_FETCH:-0}" = 1 ] && [ "$#" -gt 0 ] || return 0
  if [ "$(git rev-parse --is-shallow-repository)" = true ]; then opts+=(--depth=1); fi
  git fetch "${opts[@]}" origin "$@" 2> /dev/null && return 0
  # One commit that the server refuses must not hide the others.
  for commit in "$@"; do git fetch "${opts[@]}" origin "$commit" 2> /dev/null || true; done
}

# True when <commit> is the merge commit GitHub tested for a pull request whose
# head was <head>: exactly two parents, the second one being the head.
is_merge_of() {
  local parents
  parents=$(git cat-file commit "$1" | awk '/^$/ { body = 1 } !body && /^parent [0-9a-f]+$/ { printf "%s ", $2 }') || return 1
  [[ $parents =~ ^[0-9a-f]{40}\ [0-9a-f]{40}\ $ ]] && [ "${parents:41:40}" = "$2" ]
}

# Prints what the jobs of a run say: "proof" when every job was executed and
# succeeded; "reused" when nothing failed but jobs were skipped, which is a run
# that reused an earlier result itself; "bad" in every other case.
job_verdict() {
  local jobs
  jobs=$(gh api "repos/$REPO/actions/runs/$1/jobs?per_page=100&filter=latest" 2> /dev/null) || { echo bad; return 0; }
  jq -r '
    if (.jobs | length) == 0 or .total_count != (.jobs | length) or any(.jobs[]; .status != "completed") then "bad"
    elif all(.jobs[]; .conclusion == "success") and any(.jobs[]; .name == "tests-passed") then "proof"
    elif all(.jobs[]; .conclusion == "success" or .conclusion == "skipped") then "reused"
    else "bad" end' <<< "$jobs" 2> /dev/null || echo bad
}

# Looks for an earlier result for the fingerprint <fp> and prints one line:
# "reuse <run id>", or "full <reason>".
#
# It walks the latest completed runs of the workflow, newest first, and lets
# the newest run with the same fingerprint decide. Runs of another workflow
# file, runs that did not start from a branch of this repository (forks), runs
# older than MAX_AGE_DAYS, cancelled runs and the current run are left out.
# Every other run is checked:
#   1. GitHub's own run record must name the commit it tested: the head commit
#      for push, schedule and workflow_dispatch; for pull_request the merge
#      commit from which the run loaded its reusable workflows, which must have
#      the run's head commit as its second parent;
#   2. that commit must be here, or be fetched, and its fingerprint is computed
#      here. Nothing the earlier run stored or printed is used.
# A run that cannot be checked like this may be the newest run of this content.
# If it did not succeed, it ends the walk with "full"; if it succeeded, it is
# passed over, because it could at most have been one more proof.
# A checked run with the fingerprint <fp> is the proof when it succeeded and
# every one of its jobs was executed and succeeded. A run that reused a result
# itself proves nothing, and the walk goes on to older runs. A run that failed
# ends the walk: the newest result for this content is a failure.
earlier_result() {
  local fp=$1 runs candidates min_created id event conclusion head tested other why missing=() seen=0

  runs=$(gh api "repos/$REPO/actions/workflows/$(basename "$WORKFLOW_PATH")/runs?status=completed&per_page=$MAX_CANDIDATES" 2> /dev/null) || {
    echo "full the list of earlier runs is not available"
    return 0
  }
  min_created=$(($(date +%s) - MAX_AGE_DAYS * 86400))
  candidates=$(jq -r --arg repo "$REPO" --arg path "$WORKFLOW_PATH" --arg self "${GITHUB_RUN_ID:-}" \
    --argjson min_created "$min_created" '
    .workflow_runs[]
    | select(.status == "completed" and .path == $path)
    | select(.conclusion != null and .conclusion != "cancelled" and .conclusion != "skipped")
    | select(.repository.full_name == $repo and .head_repository.full_name == $repo)
    | select((.id | tostring) != $self)
    | select(((.created_at // "1970-01-01T00:00:00Z") | fromdateiso8601) >= $min_created)
    | ( [ if .event == "pull_request" then
          [.referenced_workflows[]? | select((.path // "") | startswith($repo + "/.github/workflows/"))]
          | select(length > 0 and all(.[]; (.ref // "") | test("^refs/pull/[0-9]+/merge$")))
          | map(.sha) | unique | select(length == 1) | .[0]
        elif .event == "push" or .event == "schedule" or .event == "workflow_dispatch" then
          .head_sha
        else empty end ] | .[0] ) as $tested
    | [.id, .event // "-", .conclusion, .head_sha // "-", $tested // "-"] | @tsv' <<< "$runs" 2> /dev/null) || {
    echo "full the list of earlier runs could not be read"
    return 0
  }

  while IFS=$'\t' read -r id event conclusion head tested; do
    if is_sha "$tested" && ! have_commit "$tested"; then missing+=("$tested"); fi
  done <<< "$candidates"
  fetch_commits ${missing[@]+"${missing[@]}"}

  while IFS=$'\t' read -r id event conclusion head tested; do
    [ -n "$id" ] || continue
    why='' other=''
    if ! [[ $id =~ ^[0-9]+$ && $conclusion =~ ^[a-z_]+$ ]] || ! is_sha "$head" || ! is_sha "$tested"; then
      why="its record does not name a tested commit"
    elif ! have_commit "$tested"; then
      why="its commit $tested is not available"
    elif [ "$event" = pull_request ] && ! is_merge_of "$tested" "$head"; then
      why="$tested is not the merge commit of its head"
    elif ! other=$(fingerprint "$tested"); then
      why="the fingerprint of its commit could not be computed"
    fi
    if [ -n "$why" ]; then
      id=${id//[^0-9]/}
      # A run that cannot be checked may be the newest run of this content.
      if [ "$conclusion" != success ]; then
        echo "full run ${id:-?} could not be checked and did not succeed: $why"
        return 0
      fi
      log "run ${id:-?} ($event): passed over, $why"
      continue
    fi
    seen=$((seen + 1))
    [ "$other" = "$fp" ] || continue
    if [ "$conclusion" != success ]; then
      echo "full the newest run with this fingerprint, run $id, ended with '$conclusion'"
      return 0
    fi
    case "$(job_verdict "$id")" in
      proof)
        echo "reuse $id"
        return 0
        ;;
      reused) log "run $id ($event): same fingerprint, but it reused a result itself; looking further" ;;
      *)
        echo "full not every job of run $id, which has this fingerprint, ran and succeeded"
        return 0
        ;;
    esac
  done <<< "$candidates"
  echo "full none of the $seen earlier runs examined proves this fingerprint"
}

# Prints a reason and returns 0 when the run must be full whatever ran before.
forced_full() {
  local event=${GITHUB_EVENT_NAME:-push} target=${CI_TARGET_BRANCH:-} branch labels
  case "$event" in
    push | pull_request) ;;
    schedule) echo "the scheduled run is always full"; return 0 ;;
    workflow_dispatch)
      [ "${CI_FORCE_FULL:-true}" = false ] || { echo "a manual run with force_full"; return 0; } ;;
    *) echo "runs of the event '$event' are always full"; return 0 ;;
  esac
  for branch in $ALWAYS_FULL_BRANCHES; do
    [ "$target" != "$branch" ] || { echo "runs for the release line '$branch' are always full"; return 0; }
  done
  if [ "$event" = pull_request ]; then
    # The labels are read now, not from the event, so that adding the label and
    # re-running the workflow is enough.
    labels=$(gh api "repos/$REPO/issues/${CI_PR_NUMBER:-0}/labels?per_page=100" --jq '.[].name' 2> /dev/null) || {
      echo "the labels of the pull request could not be read"
      return 0
    }
    ! grep -qxF "$FORCE_LABEL" <<< "$labels" || { echo "the pull request has the label '$FORCE_LABEL'"; return 0; }
  fi
  return 1
}

decide() {
  local commit=${1:-HEAD} mode=full reason fp='' run='' url=''
  REPO=${GITHUB_REPOSITORY:?set GITHUB_REPOSITORY to owner/name}

  if ! fp=$(fingerprint "$commit") || [ -z "$fp" ]; then
    fp=''
    reason="the fingerprint could not be computed"
  elif reason=$(forced_full); then
    :
  else
    read -r mode run <<< "$(earlier_result "$fp")"
    if [ "$mode" = reuse ] && [[ $run =~ ^[0-9]+$ ]]; then
      url="${GITHUB_SERVER_URL:-https://github.com}/$REPO/actions/runs/$run"
      reason="the same CI-relevant content passed every job in run $run"
    else
      mode=full
      reason=${run:-no earlier result was found}
      run=''
    fi
  fi

  printf 'mode=%s\nfingerprint=%s\nreason=%s\nreused_run_id=%s\nreused_run_url=%s\n' \
    "$mode" "$fp" "$reason" "$run" "$url" | tee -a "${GITHUB_OUTPUT:-/dev/null}"
  {
    echo "### CI fingerprint"
    echo
    if [ "$mode" = reuse ]; then
      echo "**Builds and tests are skipped.** The same CI-relevant content already passed every job in [run $run]($url)."
    else
      echo "**Full run:** $reason."
    fi
    echo
    echo "- Fingerprint: \`${fp:-none}\` (epoch $EPOCH)"
    echo "- Runner image of this job: ${ImageOS:-unknown} ${ImageVersion:-}"
    echo "- How this works and how to force a full run: \`docs/CI.md\`"
  } >> "${GITHUB_STEP_SUMMARY:-/dev/null}"
}

cd "$(git rev-parse --show-toplevel)"
case "${1:-}" in
  fingerprint) fingerprint "${2:-HEAD}" ;;
  files) relevant_files "${2:-HEAD}" | tr '\0' '\n' ;;
  excluded) excluded_files "${2:-HEAD}" | tr '\0' '\n' ;;
  decide) decide "${2:-}" ;;
  *)
    sed -n '2,15s/^# \{0,1\}//p' "$0" >&2
    exit 2
    ;;
esac
