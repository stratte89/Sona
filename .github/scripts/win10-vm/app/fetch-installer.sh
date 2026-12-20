#!/usr/bin/env bash
# Fetches the Windows installer (*_x64-setup.exe) of a release of this repository into
# installer/, for the app smoke test. Drafts count: the job token has write access to
# the repository, which is what makes drafts visible to the API.
#
# RELEASE is a tag. Empty means the newest published release. A tag with dashes where
# the release has dots (v0-1-68 for v0.1.68) is accepted too, because CI branch names
# cannot contain dots.
# Environment: GH_TOKEN, GITHUB_REPOSITORY, RELEASE.
set -Eeuo pipefail

releases=$(gh api --paginate "repos/$GITHUB_REPOSITORY/releases?per_page=100" \
  --jq '.[] | {tag_name, draft, prerelease, assets: [.assets[] | {id, name, size}]}' | jq -s .)
echo "releases visible to this job: $(jq length <<<"$releases"), drafts among them: $(jq '[.[] | select(.draft)] | length' <<<"$releases")"

pick() { jq -c --arg t "$1" 'first(.[] | select(.tag_name == $t)) // empty' <<<"$releases"; }
if [[ -z ${RELEASE:-} ]]; then
  release=$(jq -c 'first(.[] | select((.draft | not) and (.prerelease | not))) // empty' <<<"$releases")
else
  release=$(pick "$RELEASE")
  [[ -n $release ]] || release=$(pick "${RELEASE//-/.}")
fi
if [[ -z $release ]]; then
  echo "::error title=No such release::no release tagged '${RELEASE:-}' (or '${RELEASE//-/.}') is visible"
  exit 1
fi
asset=$(jq -c 'first(.assets[] | select(.name | test("_x64-setup\\.exe$"))) // empty' <<<"$release")
tag=$(jq -r .tag_name <<<"$release")
draft=$(jq -r .draft <<<"$release")
if [[ -z $asset ]]; then
  echo "::error title=No installer::release $tag has no *_x64-setup.exe asset"
  exit 1
fi
name=$(jq -r .name <<<"$asset")

mkdir -p installer
gh api -H 'Accept: application/octet-stream' "repos/$GITHUB_REPOSITORY/releases/assets/$(jq -r .id <<<"$asset")" >"installer/$name"
size=$(stat -c %s "installer/$name")
if [[ $size != "$(jq -r .size <<<"$asset")" ]]; then
  echo "::error title=Short download::$name is $size bytes, the release says $(jq -r .size <<<"$asset")"
  exit 1
fi
sha=$(sha256sum "installer/$name" | cut -d' ' -f1)
echo "release $tag (draft: $draft): $name, $size bytes, SHA-256 $sha"
echo "Installer under test: release \`$tag\` (draft: $draft), \`$name\`, SHA-256 \`$sha\`" >>"${GITHUB_STEP_SUMMARY:-/dev/null}"
