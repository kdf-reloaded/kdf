#!/usr/bin/env bash
# ci-fingerprint-test.sh — self-test of ci-fingerprint.sh.
#
# Builds small git repositories in a temporary directory and checks the
# fingerprint and the decision of ci-fingerprint.sh against them. The GitHub
# API is replaced by a stub `gh` that answers from files, so the test needs no
# network and no login. The Tests workflow runs it before every decision.

set -euo pipefail
export LC_ALL=C

SCRIPT=$(cd "$(dirname "$0")" && pwd)/ci-fingerprint.sh
WORK=$(mktemp -d)
trap 'rm -rf "$WORK"' EXIT
FIX=$WORK/fixtures
STUB=$WORK/stub
REPO=example/project
NOW=$(date -u +%Y-%m-%dT%H:%M:%SZ)
failures=0
mkdir -p "$FIX" "$STUB"

export GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_SYSTEM=/dev/null
export GIT_AUTHOR_NAME=test GIT_AUTHOR_EMAIL=test@example.invalid
export GIT_COMMITTER_NAME=test GIT_COMMITTER_EMAIL=test@example.invalid

# The stub: `gh api <endpoint> [--jq <filter>]` answers from $FIXTURES.
cat > "$STUB/gh" << 'EOF'
#!/usr/bin/env bash
[ "$1" = api ] || exit 1
case "$2" in
  */actions/workflows/test.yml/runs\?*) file=$FIXTURES/runs.json ;;
  */actions/runs/*/jobs\?*) id=${2#*/actions/runs/}; file=$FIXTURES/jobs-${id%%/*}.json ;;
  */issues/*/labels\?*) file=$FIXTURES/labels.json ;;
  *) exit 1 ;;
esac
[ -f "$file" ] || exit 1
if [ "${3:-}" = --jq ]; then jq -r "$4" "$file"; else cat "$file"; fi
EOF
chmod +x "$STUB/gh"

check() { # <what> <command...>
  local what=$1
  shift
  if "$@"; then echo "ok    $what"; else echo "FAIL  $what"; failures=$((failures + 1)); fi
}
same() { [ "$1" = "$2" ]; }
differ() { [ "$1" != "$2" ]; }

commit() { git add -A && git commit -q -m "$1" && git rev-parse HEAD; }
fp() { "$SCRIPT" fingerprint "${1:-HEAD}"; }

# ---------------------------------------------------------------- fingerprint

git init -q -b main "$WORK/repo"
cd "$WORK/repo"
mkdir -p src docs/plans .github/workflows crate/tests/fixtures
echo 'fn main() {}' > src/main.rs
echo 'lock 1' > Cargo.lock
echo 'on: push' > .github/workflows/test.yml
echo 'vector' > crate/tests/fixtures/vector.hex
echo 'nested' > crate/README.md
echo 'plan' > docs/plans/plan.md
echo 'readme' > README.md
printf '#!/bin/sh\n' > build.sh
A=$(commit base)
FP_A=$(fp)

check "the fingerprint is 64 hex digits" grep -qE '^[0-9a-f]{64}$' <<< "$FP_A"

echo 'plan, revised' > docs/plans/plan.md
echo 'readme, revised' > README.md
echo 'new' > CHANGELOG.md
echo 'key' > docs/key.asc
B=$(commit "documentation only")
check "a change of excluded files keeps the fingerprint" same "$FP_A" "$(fp)"
check "an excluded file is listed as excluded" grep -q "	docs/key.asc$" <(cd "$WORK/repo" && "$SCRIPT" excluded)
check "a nested Markdown file is CI-relevant" grep -q "	crate/README.md$" <(cd "$WORK/repo" && "$SCRIPT" files)

# The same content in a commit with another message, date and parent.
tree=$(git rev-parse "$A^{tree}")
other=$(GIT_AUTHOR_DATE='2001-01-01T00:00:00Z' GIT_COMMITTER_DATE='2001-01-01T00:00:00Z' \
  git commit-tree -m "another commit, same tree" "$tree")
check "the commit id does not matter" same "$FP_A" "$(fp "$other")"
check "the locale does not matter" same "$FP_A" "$(LC_ALL=en_US.UTF-8 LANG=cs_CZ.UTF-8 "$SCRIPT" fingerprint "$A")"
echo 'dirty' > src/main.rs
check "the work tree does not matter" same "$FP_A" "$(fp "$A")"
git checkout -q -- src/main.rs

relevant_change() { # <what> <command...> : the command changes the tree; the fingerprint must change, and change back
  local what=$1 changed
  shift
  "$@"
  changed=$(commit "$what")
  check "$what changes the fingerprint" differ "$FP_A" "$(fp "$changed")"
  git reset -q --hard "$B"
}
edit() { echo "changed" >> "$1"; }
relevant_change "a source file" edit src/main.rs
relevant_change "a workflow file" edit .github/workflows/test.yml
relevant_change "Cargo.lock" edit Cargo.lock
relevant_change "a test fixture" edit crate/tests/fixtures/vector.hex
relevant_change "a nested Markdown file" edit crate/README.md
relevant_change "a new file" touch src/new.rs
relevant_change "a removed file" git rm -q crate/tests/fixtures/vector.hex
relevant_change "a renamed file" git mv src/main.rs src/renamed.rs
relevant_change "a file mode" chmod +x build.sh
relevant_change "a file moved out of docs/" git mv docs/plans/plan.md src/plan.md
relevant_change "a file name with a space and a quote" touch "src/it's odd.rs"
check "the fingerprint is back after the changes" same "$FP_A" "$(fp)"

sed 's/^EPOCH=.*/EPOCH=999/' "$SCRIPT" > "$WORK/other-epoch.sh"
check "the epoch changes the fingerprint" differ "$FP_A" "$(bash "$WORK/other-epoch.sh" fingerprint)"

# ------------------------------------------------------------------- decision

# C: other content. H and M: a pull request head and the merge commit GitHub
# would test for it, with the content of A.
edit src/main.rs
C=$(commit "code change")
git reset -q --hard "$B"
git checkout -q -b pr "$A"
echo 'plan from the pull request' > docs/plans/other.md
H=$(commit "pull request head")
git checkout -q main
git merge -q --no-ff -m "merge" pr
M=$(git rev-parse HEAD)
git reset -q --hard "$B"
check "the merge commit of a documentation pull request has the fingerprint" same "$FP_A" "$(fp "$M")"

run() { # <id> <event> <head> [<merge commit>] : one record of the run list
  jq -n --argjson id "$1" --arg event "$2" --arg head "$3" --arg merge "${4:-}" --arg repo "$REPO" --arg now "$NOW" '{
    id: $id, event: $event, head_sha: $head, status: "completed", conclusion: "success",
    path: ".github/workflows/test.yml", created_at: $now,
    repository: {full_name: $repo}, head_repository: {full_name: $repo},
    referenced_workflows: (if $merge == "" then [] else
      [{path: ($repo + "/.github/workflows/build.yml@" + $merge), sha: $merge, ref: "refs/pull/7/merge"}] end)}'
}
runs() { jq -s '{total_count: length, workflow_runs: .}' > "$FIX/runs.json"; } # records on stdin
jobs() { # <run id> <conclusion of the job "build"> [<total_count>]
  jq -n --arg c "$2" --argjson total "${3:-3}" '{total_count: $total, jobs: [
    {name: "fingerprint", status: "completed", conclusion: "success"},
    {name: "build", status: "completed", conclusion: $c},
    {name: "tests-passed", status: "completed", conclusion: "success"}]}' > "$FIX/jobs-$1.json"
}
decide() { # [<VAR=value>...] : the decision for commit B, whose content is that of A
  (cd "$WORK/repo" && env PATH="$STUB:$PATH" FIXTURES="$FIX" GITHUB_REPOSITORY=$REPO "$@" "$SCRIPT" decide "$B" 2>> "$WORK/log")
}
expect() { # <full|reuse> <what> [<VAR=value>...]
  local want=$1 what=$2 got
  shift 2
  got=$(decide "$@" | sed -n 's/^mode=//p') || got="error"
  check "$what -> $want" same "$want" "$got"
}

jobs 1 success
jobs 2 skipped
echo '[]' > "$FIX/labels.json"

run 1 push "$A" | runs
expect reuse "a push run with the same content"
check "the reused run is linked" grep -qx "reused_run_url=https://github.com/$REPO/actions/runs/1" <(decide)
: > "$WORK/out"
decide GITHUB_OUTPUT="$WORK/out" GITHUB_STEP_SUMMARY="$WORK/summary" > /dev/null
check "the job outputs are written" grep -qx 'mode=reuse' "$WORK/out"
check "the job summary links the run" grep -q "actions/runs/1)" "$WORK/summary"

expect full "the run itself" GITHUB_RUN_ID=1
run 1 push "$C" | runs
expect full "a run with other content"
run 1 push "$A" | jq '.head_repository.full_name = "fork/project"' | runs
expect full "a run from a fork"
run 1 push "$A" | jq '.head_repository = null' | runs
expect full "a run whose repository is gone"
run 1 push "$A" | jq '.conclusion = "failure"' | runs
expect full "a failed run"
run 1 push "$A" | jq '.path = ".github/workflows/other.yml"' | runs
expect full "a run of another workflow"
run 1 push "$A" | jq --arg old "$(date -u -d '30 days ago' +%Y-%m-%dT%H:%M:%SZ)" '.created_at = $old' | runs
expect full "a run that is too old"
run 1 push 0000000000000000000000000000000000000000 | runs
expect full "a run whose commit is not available"
run 1 issue_comment "$A" | runs
expect full "a run of another event"

run 2 push "$A" | runs
expect full "a run with a skipped job (itself a reuse)"
failed() { jq '.conclusion = "failure"'; }
{ run 3 push "$A" | failed; run 1 push "$A"; } | runs
expect full "a failed run in front of a successful one, same content"
{ run 1 push "$A"; run 3 push "$A" | failed; } | runs
expect reuse "a successful run in front of a failed one"
{ run 3 push "$C" | failed; run 1 push "$A"; } | runs
expect reuse "a failed run with other content in front"
{ run 3 push "$A" | jq '.conclusion = "cancelled"'; run 1 push "$A"; } | runs
expect reuse "a cancelled run in front"
{ run 3 push "$A" | failed | jq '.head_repository.full_name = "fork/project"'; run 1 push "$A"; } | runs
expect reuse "a failed run from a fork in front"
jobs 3 failure
{ run 3 push "$A"; run 1 push "$A"; } | runs
expect full "a run with a failed job in front of a clean one"
{ run 2 push "$B"; run 1 push "$A"; } | runs
expect reuse "a reuse run in front of the run that did the work"
check "the link names the run that did the work" grep -qx 'reused_run_id=1' <(decide)
run 1 push "$A" | runs
jobs 1 failure
expect full "a run with a failed job"
jobs 1 success 4
expect full "a job list that is not complete"
jq '.jobs |= map(select(.name != "tests-passed"))' "$FIX/jobs-1.json" | jq '.total_count = 2' > "$FIX/jobs-1.tmp"
mv "$FIX/jobs-1.tmp" "$FIX/jobs-1.json"
expect full "a run without the gate job"
rm "$FIX/jobs-1.json"
expect full "no answer for the job list"
jobs 1 success

run 1 pull_request "$H" "$M" | runs
expect reuse "a pull request run, by its merge commit"
run 1 pull_request "$C" "$M" | runs
expect full "a pull request run whose merge commit has another head"
run 1 pull_request "$H" | runs
expect full "a pull request run without a recorded merge commit"
run 1 pull_request "$H" "$M" | jq '.referenced_workflows[0].ref = "refs/heads/main"' | runs
expect full "a pull request run whose workflow came from a branch"
run 1 pull_request "$H" "$M" | jq --arg c "$C" '.referenced_workflows += [.referenced_workflows[0] | .sha = $c]' | runs
expect full "a pull request run with two recorded commits"
run 1 pull_request "$A" "$A" | runs
expect full "a pull request run whose recorded commit is no merge"

run 1 push "$A" | runs
expect full "a scheduled run" GITHUB_EVENT_NAME=schedule
expect full "a manual run" GITHUB_EVENT_NAME=workflow_dispatch
expect full "a manual run with force_full" GITHUB_EVENT_NAME=workflow_dispatch CI_FORCE_FULL=true
expect reuse "a manual run without force_full" GITHUB_EVENT_NAME=workflow_dispatch CI_FORCE_FULL=false
expect full "an unknown event" GITHUB_EVENT_NAME=merge_group
expect full "a push to staging" CI_TARGET_BRANCH=staging
expect full "a pull request into main" GITHUB_EVENT_NAME=pull_request CI_PR_NUMBER=7 CI_TARGET_BRANCH=main
expect reuse "a pull request into dev" GITHUB_EVENT_NAME=pull_request CI_PR_NUMBER=7 CI_TARGET_BRANCH=dev
echo '[{"name": "bug"}, {"name": "ci-full"}]' > "$FIX/labels.json"
expect full "a pull request with the label ci-full" GITHUB_EVENT_NAME=pull_request CI_PR_NUMBER=7 CI_TARGET_BRANCH=dev
rm "$FIX/labels.json"
expect full "a pull request whose labels cannot be read" GITHUB_EVENT_NAME=pull_request CI_PR_NUMBER=7 CI_TARGET_BRANCH=dev
echo '[]' > "$FIX/labels.json"
rm "$FIX/runs.json"
expect full "no answer for the run list"
echo 'not json' > "$FIX/runs.json"
expect full "a run list that is not JSON"
echo '{"workflow_runs": []}' > "$FIX/runs.json"
expect full "an empty run list"

# ---------------------------------------------------------------------- fetch

# A shallow clone, as on a runner, gets the commit of the earlier run from the
# remote and stays shallow. A full clone is never made shallow.
git -C "$WORK/repo" config uploadpack.allowAnySHA1InWant true
git clone -q --depth=1 "file://$WORK/repo" "$WORK/shallow"
git clone -q "file://$WORK/repo" "$WORK/full"
run 1 push "$A" | runs
decide_in() { # <clone> [<VAR=value>...]
  local dir=$1
  shift
  (cd "$dir" && env PATH="$STUB:$PATH" FIXTURES="$FIX" GITHUB_REPOSITORY=$REPO "$@" "$SCRIPT" decide 2>> "$WORK/log") | sed -n 's/^mode=//p'
}
check "a shallow clone lacks the earlier commit" bash -c "! git -C '$WORK/shallow' cat-file -e '$A^{commit}' 2> /dev/null"
check "without CI_FETCH nothing is fetched -> full" same full "$(decide_in "$WORK/shallow")"
check "with CI_FETCH the earlier commit is fetched -> reuse" same reuse "$(decide_in "$WORK/shallow" CI_FETCH=1)"
check "the shallow clone stays shallow" same true "$(git -C "$WORK/shallow" rev-parse --is-shallow-repository)"
(cd "$WORK/repo" && git checkout -q --detach "$A" && git commit -q --allow-empty -m "unreferenced" && git rev-parse HEAD > "$WORK/unreferenced" && git checkout -q main)
run 1 push "$(cat "$WORK/unreferenced")" | runs
check "a full clone fetches a missing commit -> reuse" same reuse "$(decide_in "$WORK/full" CI_FETCH=1)"
check "a full clone is not made shallow" same false "$(git -C "$WORK/full" rev-parse --is-shallow-repository)"

echo
if [ "$failures" -gt 0 ]; then
  echo "ci-fingerprint-test: $failures check(s) FAILED; messages of the decisions:"
  cat "$WORK/log"
  exit 1
fi
echo "ci-fingerprint-test: all checks passed"
