#!/usr/bin/env bash
# SPDX-License-Identifier: Apache-2.0 OR MIT
set -CeEuo pipefail
IFS=$'\n\t'
trap -- 'printf >&2 "%s\n" "${0##*/}: trapped SIGINT"; exit 1' SIGINT

# USAGE:
#    ./tools/tidy.sh
#    GITHUB_TOKEN=$(gh auth token) ./tools/tidy.sh
#
# Note: This script requires the following tools:
# - docker or podman (or compatible CLI specified by TIDY_DOCKER_PATH.
#   when both available and TIDY_DOCKER_PATH is not set, docker is preferred)
#
# This script is shared by projects under github.com/taiki-e, so there may also
# be checks for files not included in this repository, but they will be skipped
# if the corresponding files do not exist.
# It is not intended for manual editing.

bail() {
  if [[ -n "${GITHUB_ACTIONS:-}" ]]; then
    printf '::error::%s\n' "$*"
  else
    printf >&2 'error: %s\n' "$*"
  fi
  exit 1
}

if [[ $# -gt 0 ]]; then
  cat <<EOF
USAGE:
    $0
EOF
  exit 1
fi

# Resolve paths relative to the caller before changing directories.
for var in GIT_DIR GIT_COMMON_DIR GIT_WORK_TREE GIT_INDEX_FILE GIT_OBJECT_DIRECTORY GIT_SHALLOW_FILE GIT_GRAFT_FILE TMPDIR; do
  if [[ -n "${!var:-}" ]] && [[ "${!var}" != /* ]]; then
    export "${var}=${PWD}/${!var}"
  fi
done
unset GIT_GLOB_PATHSPECS GIT_NOGLOB_PATHSPECS GIT_ICASE_PATHSPECS
CDPATH='' cd -P -- "$(dirname -- "$0")"/..

image='ghcr.io/taiki-e/tidy'
if [[ -n "${TIDY_DEV:-}" ]]; then
  image+=':latest'
else
  IFS= LC_ALL=C read -r tag <./tools/.tidy/Dockerfile
  if { [[ "${tag}" == "FROM ${image}:"* ]] || [[ "${tag}" == "FROM ${image}@sha256:"* ]]; } && [[ "${tag#FROM }" =~ [\ \r\t\v\f\\] ]]; then
    image="${tag#FROM }"
  else
    bail "unexpected version dockerfile"
  fi
fi
user="$(id -u):$(id -g)"
workdir="${PWD}"
tmp=$(mktemp -d)
trap -- 'rm -rf -- "${tmp:?}"' EXIT
mkdir -p -- "${tmp}"/{pwsh-cache,pwsh-local,zizmor-cache,dummy-dir,tmp}
printf '' >"${tmp}"/dummy
code=0
color=''
if [[ -t 1 ]] || [[ -n "${GITHUB_ACTIONS:-}" ]]; then
  color=1
fi
# Refs:
# - https://docs.docker.com/reference/cli/docker/container/run/
# - https://docs.podman.io/en/latest/markdown/podman-run.1.html
# - https://cheatsheetseries.owasp.org/cheatsheets/Docker_Security_Cheat_Sheet.html
common_args=(
  run --rm --init
  --cap-drop=all
  --security-opt=no-new-privileges
  --read-only
  --env GITHUB_ACTIONS
  --env CI
  --env CARGO_TERM_COLOR
  --env REMOVE_UNUSED_WORDS
  --env TIDY_COLOR_ALWAYS="${color}"
  --env TIDY_CALLER="$0"
  --env TIDY_EXPECTED_MARKDOWN_FILE_COUNT
  --env TIDY_EXPECTED_RUST_FILE_COUNT
  --env TIDY_EXPECTED_CLANG_FORMAT_FILE_COUNT
  --env TIDY_EXPECTED_PRETTIER_FILE_COUNT
  --env TIDY_EXPECTED_TOML_FILE_COUNT
  --env TIDY_EXPECTED_SHELL_FILE_COUNT
  --env TIDY_EXPECTED_DOCKER_FILE_COUNT
)
if [[ -n "${TIDY_DOCKER_PATH:-}" ]]; then
  docker="${TIDY_DOCKER_PATH}"
elif type -P docker >/dev/null; then
  docker='docker'
elif type -P podman >/dev/null; then
  docker='podman'
else
  bail 'this script requires docker or podman'
fi
rootless=''
if [[ "$("${docker}" --version)" == *'podman'* ]]; then
  if [[ "$("${docker}" info)" == *'rootless: true'* ]]; then
    rootless=1
  fi
elif [[ "$("${docker}" info -f '{{println .SecurityOptions}}')" == *'rootless'* ]]; then
  rootless=1
fi
if [[ -n "${rootless}" ]]; then
  printf 'docker path: %s\n' "${docker} (rootless)"
else
  printf 'docker path: %s\n' "${docker}"
  common_args+=(--user "${user}")
fi

bind_mount() {
  local source="$1" target="$2"
  case "${source}${target}" in
    *[,\"$'\r\n']*) printf -- '--mount=type=bind,"source=%s","target=%s"%s' "${source//\"/\"\"}" "${target//\"/\"\"}" "${3:+,${3}}" ;;
    *) printf -- '--mount=type=bind,source=%s,target=%s%s' "${source}" "${target}" "${3:+,${3}}" ;;
  esac
}

# Keep a consistent view of the caller's index. Even git diff can refresh
# stat data when a formatter rewrites a file without changing its contents.
index=$(git rev-parse --git-path index)
if [[ -f "${index}" ]]; then
  cp -p -- "${index}" "${tmp}/index-copy"
  export GIT_INDEX_FILE="${tmp}/index-copy"
fi

# A submodule's Git directory can be anywhere in the outer checkout.
# Keep only the outermost mount when a Git directory is already hidden.
masks=()
git_dirs=()
collect_files() {
  local root="$1" entry path parent var last_submodule=''
  local submodules=()
  (
    if [[ "${root}" != "${workdir}" ]]; then
      while IFS= read -r var; do
        unset "${var}"
      done < <(git rev-parse --local-env-vars)
    fi
    CDPATH='' cd -P -- "${root}"
    if [[ "$(git rev-parse --show-toplevel)" != "${root}" ]]; then
      bail "expected a Git worktree rooted at ${root}" >&2
    fi
    git rev-parse --absolute-git-dir >|"${tmp}/git-dir"
    git rev-parse --path-format=absolute --git-common-dir >|"${tmp}/common"
    git --no-optional-locks status --porcelain=v1 --ignored --ignore-submodules=all --untracked-files=normal --no-renames -z >|"${tmp}/status"
    git ls-files --stage -z >|"${tmp}/index"
  )
  if [[ -e "${root}/.git" ]] && [[ ! -L "${root}/.git" ]]; then
    masks+=("${root}/.git")
  fi
  git_dirs+=("$(<"${tmp}/git-dir")" "$(<"${tmp}/common")")
  while IFS= LC_ALL=C read -r -d '' entry; do
    [[ "${entry}" == '!! '* ]] || continue
    path=${entry#'!! '}
    masks+=("${root}/${path%/}")
  done <"${tmp}/status"
  while IFS= LC_ALL=C read -r -d '' entry; do
    [[ "${root}" == "${workdir}" ]] || [[ "${entry}" == '160000 '* ]] || continue
    path=${entry#*$'\t'}
    # A directory replaced by a symlink must not redirect a formatter.
    parent="${path}"
    while [[ "${parent}" == */* ]]; do
      parent=${parent%/*}
      [[ ! -L "${root}/${parent}" ]] || continue 2
    done
    if [[ "${entry}" == '160000 '* ]]; then
      # Unmerged submodules can have multiple index entries.
      [[ "${path}" != "${last_submodule}" ]] || continue
      last_submodule="${path}"
      if [[ ! -L "${root}/${path}" ]] && [[ -e "${root}/${path}/.git" ]]; then
        submodules+=("${root}/${path}")
      fi
      continue
    fi
    [[ -f "${path}" ]] || [[ -L "${path}" ]] || continue
    if [[ "${path}" == *$'\n'* ]]; then
      bail 'tidy does not support newlines in file names' >&2
    fi
    printf '%s\0' "${path}"
  done <"${tmp}/index"
  # Reuse the scratch files only after we have read all entries.
  for path in ${submodules[@]+"${submodules[@]}"}; do
    collect_files "${path}"
  done
}
collect_files "${workdir}" >"${tmp}/files"
for path in "${git_dirs[@]}" "${tmp}"; do
  [[ "${path}" == "${workdir}/"* ]] || continue
  for i in "${!masks[@]}"; do
    [[ "${path}/" != "${masks[i]}/"* ]] || continue 2
    if [[ "${masks[i]}" == "${path}/"* ]]; then
      unset 'masks[i]'
    fi
  done
  masks+=("${path}")
done
# Hide Git metadata and ignored files (e.g., .env) with empty mounts.
for path in ${masks[@]+"${masks[@]}"}; do
  source="${tmp}/dummy"
  if [[ -d "${path}" ]]; then
    source="${tmp}/dummy-dir"
  fi
  common_args+=("$(bind_mount "${source}" "${path}" ro)")
done
common_args+=("$(bind_mount "${tmp}/files" /.tidy-files ro)")

# Compare only the paths requested by the formatters, using the host index.
check_diff() {
  local args=(--exit-code)
  if [[ -n "${GITHUB_ACTIONS:-}" ]]; then
    args+=(--color=always)
  elif [[ -z "${CI:-}" ]]; then
    args+=(--name-only)
  fi
  if ! xargs -0 git --no-optional-locks --no-pager --literal-pathspecs -c core.fsmonitor=false -c diff.autoRefreshIndex=true \
    diff --no-ext-diff --no-textconv "${args[@]}" -- <"${tmp}/diff"; then
    if [[ -z "${GITHUB_ACTIONS:-}" ]] && [[ -z "${CI:-}" ]]; then
      printf >&2 'warning: please commit changes made by the formatter/generator to the files above\n'
    fi
    return 1
  fi
}

docker_run() {
  local script="$1" code2=0
  shift
  printf '' >|"${tmp}/diff"
  "${docker}" "${common_args[@]}" "$@" "${image}" /checks/"${script}" || code2="$?"
  # Even when no shell files match, offline.sh always calls check_diff.
  if [[ "${script}" == offline.sh ]] && [[ ${code2} -eq 0 ]] && [[ ! -s "${tmp}/diff" ]]; then
    bail 'the tidy image did not request a diff check; update the image in tools/.tidy/Dockerfile'
  fi
  if [[ -s "${tmp}/diff" ]] && ! check_diff && [[ ${code2} -eq 0 ]]; then
    code2=1
  fi
  if [[ ${code} -eq 0 ]] && [[ ${code2} -ne 0 ]]; then
    code="${code2}"
  fi
}

docker_run offline.sh \
  "$(bind_mount "${workdir}" "${workdir}")" --workdir "${workdir}" \
  "$(bind_mount "${tmp}/diff" /.tidy-diff)" \
  "$(bind_mount "${tmp}/tmp" /tmp/tidy)" \
  "$(bind_mount "${tmp}/pwsh-cache" /.cache/powershell)" \
  "$(bind_mount "${tmp}/pwsh-local" /.local/share/powershell)" \
  --network=none
# Some good audits requires access to GitHub API.
docker_run zizmor.sh \
  "$(bind_mount "${workdir}" "${workdir}" ro)" --workdir "${workdir}" \
  "$(bind_mount "${tmp}/zizmor-cache" /.cache/zizmor)" \
  --env GH_TOKEN --env GITHUB_TOKEN --env ZIZMOR_GITHUB_TOKEN
# We use remote dictionary.
docker_run cspell.sh \
  "$(bind_mount "${workdir}" "${workdir}" ro)" --workdir "${workdir}" \
  "$(bind_mount "${workdir}/.github/.cspell/project-dictionary.txt" "${workdir}/.github/.cspell/project-dictionary.txt")" \
  "$(bind_mount "${workdir}/.github/.cspell/rust-dependencies.txt" "${workdir}/.github/.cspell/rust-dependencies.txt")" \
  "$(bind_mount "${tmp}/diff" /.tidy-diff)" \
  "$(bind_mount "${tmp}/tmp" /tmp/tidy)"

exit "${code}"
