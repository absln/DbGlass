#!/usr/bin/env bash
# Mirror a published GitHub release — plus the repository's branches and tags — to CNB
# (https://cnb.cool/${CNB_REPOSITORY}), including a CNB-flavoured `latest.json`.
#
# Lives in a script rather than in the workflow body because of how the token is stored. The
# `CNB_TOKEN` secret of this repository is an *environment* secret (environment `CNB_TOKEN`), and
# GitHub does not hand environment secrets to a reusable workflow invoked with `uses:` even when
# that workflow's job names the environment: `secrets.CNB_TOKEN` resolves empty and the mirror
# silently skipped (v0.1.28). Every job that runs this script therefore declares the environment
# itself and passes the token in its own `env:`.
#
# Inputs (environment): TAG, CNB_TOKEN, GITHUB_REPOSITORY, CNB_REPOSITORY (default absln/dbglass).
set -euo pipefail

tag="${TAG:?TAG is required}"
: "${GITHUB_REPOSITORY:?GITHUB_REPOSITORY is required}"
cnb_repository="${CNB_REPOSITORY:-absln/dbglass}"

if [ -z "${CNB_TOKEN:-}" ]; then
  echo "::warning::CNB_TOKEN is not configured; skipping the CNB mirror (see docs/update-sources.md)."
  exit 0
fi

cnb_remote="https://cnb:${CNB_TOKEN}@cnb.cool/${cnb_repository}.git"

echo "Mirroring ${GITHUB_REPOSITORY}@${tag} to ${cnb_repository}."

# Fetch into a private ref namespace first: a direct `--all` push would send nothing when the run is
# on a detached tag checkout, and fetching into refs/heads can be rejected for the checked-out
# branch. `--force` keeps the mirror identical to GitHub.
git fetch --no-tags origin '+refs/heads/*:refs/mirror/branches/*'
git push "$cnb_remote" 'refs/mirror/branches/*:refs/heads/*' --force
git push "$cnb_remote" --tags --force

# Download the release as published: the mirror must serve byte-identical assets. `gh` needs
# GH_TOKEN (callers pass `${{ github.token }}`); without it, `gh release download` exits 4.
mkdir -p dist
GH_TOKEN="${GH_TOKEN:-}" gh release download "$tag" --repo "$GITHUB_REPOSITORY" --dir dist --clobber
gh release view "$tag" --repo "$GITHUB_REPOSITORY" --json name --jq '.name // ""' > release-name.txt
gh release view "$tag" --repo "$GITHUB_REPOSITORY" --json body --jq '.body // ""' > release-body.md

# Rewrite the manifest's asset URLs from GitHub to CNB. The digests stay identical because the files
# are the very assets just downloaded.
node tools/release/make-manifest.mjs \
  --dir dist \
  --tag "$tag" \
  --version "${tag#v}" \
  --base-url "https://cnb.cool/${cnb_repository}/-/releases/download/${tag}/" \
  --out dist/latest.json

# Builds from before the raw-file reader (0.1.19 and older) look for the changelog at the release's
# download prefix when CNB is their source. Attach it to the CNB release only: the GitHub release
# stays a clean download list, and newer builds read the repository file directly.
if [ -f CHANGELOG_zh.md ]; then cp CHANGELOG_zh.md dist/; fi

node .github/scripts/sync-cnb-release.mjs \
  --tag "$tag" \
  --name "$(cat release-name.txt)" \
  --body-file release-body.md \
  --assets-dir dist

# CNB's CDN can take a while to serve a freshly uploaded asset, so retry for a couple of minutes and
# warn instead of failing: the GitHub release stays authoritative and the app falls back to it.
url="https://cnb.cool/${cnb_repository}/-/releases/download/${tag}/latest.json"
for attempt in $(seq 1 12); do
  # `-L` matters: cnb.cool answers the asset URL with a redirect to its object storage, and without
  # it curl writes the redirect body instead of the manifest.
  if curl -fsSL "$url" -o mirrored.json; then
    node -e "const m=require('./mirrored.json'); console.log('CNB manifest', m.releases[0].version, m.releases[0].assets.length + ' assets');"
    exit 0
  fi
  echo "CNB has not served the manifest yet (attempt ${attempt}/12); waiting 10s."
  sleep 10
done
echo "::warning::CNB did not serve ${url} within 2 minutes; the GitHub release stays authoritative."
