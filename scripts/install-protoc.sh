#!/usr/bin/env bash
# install-protoc.sh — install protoc on a GitHub-hosted Ubuntu runner (CI only).
#
# The hosted runner image comes with package sources of packages.microsoft.com.
# `apt-get update` fails when any configured source refuses, so an outage there
# stops a job that needs nothing from it: protoc is in the Ubuntu archive. These
# sources are therefore removed first. They are found by content, because their
# file names and formats (`.list`, `.sources`) differ between images; a mention
# in a comment does not count. No match is fine. A failure of the Ubuntu archive
# still fails the step.
#
# The directory can be given as the first argument, to try the removal elsewhere.
set -euo pipefail

sources_dir="${1:-/etc/apt/sources.list.d}"

# grep ends with 1 when nothing matches, which is not an error here; 2 is one.
{ grep -rlZE '^[^#]*packages\.microsoft\.com' "$sources_dir" || [ $? -eq 1 ]; } \
  | xargs -0 -r sudo rm -fv --

sudo apt-get update
sudo apt-get install -y protobuf-compiler
