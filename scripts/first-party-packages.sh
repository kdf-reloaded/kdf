#!/usr/bin/env bash
# first-party-packages.sh — print the names of the first-party workspace
# packages, one per line.
#
# First-party means every workspace package that is not named in the `vendored`
# list of `[workspace.metadata.provenance]` in the root Cargo.toml. The `fmt` and
# `clippy` jobs in .github/workflows/test.yml and .githooks/pre-commit select
# their packages through this script, so all of them skip the same set.
#
# The list is checked first. The script prints nothing and fails when
#   * a workspace package's manifest is under a `*-patched/` directory but the
#     package is not in the list, or
#   * the list names a package that is not in the workspace.
set -euo pipefail

meta=$(cargo metadata --no-deps --format-version 1)

problems=$(jq -r '
  .metadata.provenance.vendored as $vendored
  | if ($vendored | type) != "array" then
      "Cargo.toml has no [workspace.metadata.provenance] vendored list"
    else
      .workspace_root as $root
      | (([.packages[]
           | select(.manifest_path | ltrimstr($root + "/") | test("-patched/"))
           | .name] - $vendored)[]
         | "under a *-patched/ directory but not listed as vendored: \(.)"),
        (($vendored - [.packages[].name])[]
         | "listed as vendored but not a workspace package: \(.)")
    end
' <<<"$meta")

if [[ -n "$problems" ]]; then
  sed 's/^/first-party-packages: /' <<<"$problems" >&2
  echo "first-party-packages: fix [workspace.metadata.provenance] vendored in Cargo.toml" >&2
  exit 1
fi

jq -r '.metadata.provenance.vendored as $vendored
  | .packages[] | .name | select(IN($vendored[]) | not)' <<<"$meta"
