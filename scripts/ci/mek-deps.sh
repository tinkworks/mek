#!/usr/bin/env bash
# Fetches the compiled dependencies that an earlier deploy kept, for scripts/ci/build-mek.sh.
#
#   scripts/ci/mek-deps.sh fetch NAME DIR   writes DIR/deps.tar.zst from the artifact NAME. Exits 1 when there is none
#
# What this fetches is linked into the mek that is deployed, so only a deploy may have written it. Anybody can give an
# artifact this name: a pull request's run, a fork's too, uploads what it likes. So the run that it belongs to has to be one of
# deploy.yml's, started by `workflow_run`: GitHub takes the workflow for that event from the default branch only, and no
# other run can add to that run's artifacts. Not GitHub's cache, which every push to main and every run by hand can write
# (docs/hosting.md, "The dependencies a deploy keeps").
#
# Needs GITHUB_REPOSITORY and, for gh, GH_TOKEN with `actions: read`.
set -euo pipefail
[[ "${1:-}" == fetch && -n "${2:-}" && -n "${3:-}" ]] || { echo "usage: mek-deps.sh fetch NAME DIR" >&2; exit 2; }
name=$2
dir=$3
repo=${GITHUB_REPOSITORY:?}

# The newest first. What a stranger uploaded can fill this page, and then the deploy builds from nothing.
runs=$(gh api "repos/$repo/actions/artifacts?per_page=100&name=$name" --jq \
  '[.artifacts[] | select(.expired | not) | select(.workflow_run.head_repository_id == .workflow_run.repository_id and .workflow_run.head_branch == "main")]
   | sort_by(.created_at) | reverse | .[:5][].workflow_run.id')
for run in $runs; do
  from=$(gh api "repos/$repo/actions/runs/$run" --jq '[.path, .event, .head_branch, .head_repository.full_name] | join(" ")')
  if [[ "$from" == ".github/workflows/deploy.yml workflow_run main $repo" ]]; then
    # Beside DIR first: a download that is cut off leaves nothing that build-mek.sh would take.
    rm -rf "$dir" "$dir.part"
    mkdir -p "$dir" "$dir.part"
    gh run download "$run" --repo "$repo" --name "$name" --dir "$dir.part"
    [[ -f "$dir.part/new.tar.zst" && ! -L "$dir.part/new.tar.zst" ]] ||
      { echo "mek-deps.sh: run $run's artifact has no dependencies" >&2; exit 1; }
    mv "$dir.part/new.tar.zst" "$dir/deps.tar.zst"
    rm -rf "$dir.part"
    echo "mek-deps.sh: $name from the deploy $run" >&2
    exit 0
  fi
  echo "mek-deps.sh: not from run $run, which isn't a deploy: $from" >&2
done
echo "mek-deps.sh: no deploy kept $name" >&2
exit 1
