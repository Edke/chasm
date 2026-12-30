# shellcheck shell=bash
# selects_gpui [CARGO_ARG]...: succeeds when CARGO_ARG selects any package in
# scripts/lib/gpui-packages (before `--`).
selects_gpui() {
  local gpui arg package next=''
  gpui=$(<"$(dirname "${BASH_SOURCE[0]}")/gpui-packages")
  for arg in "$@"; do
    package=
    if [[ -n $next ]]; then
      package=$arg next=
    else
      case $arg in
        --) break ;;
        -p | --package) next=1 ;;
        --package=*) package=${arg#*=} ;;
        -p*) package=${arg#-p} ;;
      esac
    fi
    [[ -n $package ]] || continue
    if grep -qxF -- "$package" <<<"$gpui"; then
      return 0
    fi
  done
  return 1
}

# shared_features [CARGO_ARG]...: sets `shared` to the arguments that select
# chasm-check-features for default-member selections, or
# chasm-app-check-features for GPUI selections that also compile tests
# (`--all-targets`, `--tests`, `--test`). Plain binary checks such as
# `check-app-plain` (`-p chasm-app --bins`) never select it so the shipped
# app is checked without test-support features.
shared_features() {
  local gpui arg package next='' selects='' has_gpui='' has_app_shared='' has_shared='' has_tests=''
  gpui=$(<"$(dirname "${BASH_SOURCE[0]}")/gpui-packages")
  shared=()
  for arg in "$@"; do
    package=
    if [[ -n $next ]]; then
      package=$arg next=
    else
      case $arg in
        --) break ;;
        -p | --package) next=1 ;;
        --package=*) package=${arg#*=} ;;
        -p*) package=${arg#-p} ;;
        --all-targets | --tests | --test | --test=*) has_tests=1 ;;
      esac
    fi
    [[ -n $package ]] || continue
    selects=1
    [[ $package != chasm-check-features ]] || has_shared=1
    [[ $package != chasm-app-check-features ]] || has_app_shared=1
    ! grep -qxF -- "$package" <<<"$gpui" || has_gpui=1
  done
  [[ -n $selects ]] || return 0
  if [[ -n $has_gpui ]]; then
    # shellcheck disable=SC2034 # for the caller
    [[ -z $has_tests || -n $has_app_shared ]] || shared=(-p chasm-app-check-features)
  elif [[ -z $has_shared ]]; then
    # shellcheck disable=SC2034 # for the caller
    shared=(-p chasm-check-features)
  fi
}
