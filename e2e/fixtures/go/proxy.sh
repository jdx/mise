#!/usr/bin/env bash
# A Go module proxy in a directory, for tests that run the real Go. Source this
# after installing Go in the project.

mise x -- env GO111MODULE=off go build -o "$HOME/mkproxy" "$ROOT/e2e/fixtures/go/mkproxy.go"
PROXY="$HOME/proxy"
export GOPROXY="file://$PROXY" GOSUMDB=off GOFLAGS=-modcacherw GOTOOLCHAIN=local

# release PATH VERSION TIME [REQUIRES [SUBDIR...]]
# GO_LINE is the Go release the module asks for.
release() {
  local path=$1 version=$2 date=$3 requires=${4:-}
  shift 3
  [ $# -eq 0 ] || shift
  printf 'go %s\n%s\n' "${GO_LINE:-1.21}" "$requires" | "$HOME/mkproxy" "$PROXY" "$path" "$version" "$date" "$@"
}

# go_mod MODULE VERSION...
go_mod() {
  printf 'module example.com/app\n\ngo 1.21\n\nrequire (\n'
  while [ $# -gt 0 ]; do
    printf '\t%s %s\n' "$1" "$2"
    shift 2
  done
  echo ')'
}
