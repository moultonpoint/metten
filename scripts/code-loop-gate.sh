#!/usr/bin/env bash
# Runs the code-loop gate (docs/agents/code-loop.md) and prints one line per check.
# Usage: scripts/code-loop-gate.sh [--no-docker]
set -uo pipefail
cd "$(dirname "$0")/.."

docker=1
case "${1:-}" in
  "") ;;
  --no-docker) docker=0 ;;
  *) echo "usage: $0 [--no-docker]" >&2; exit 2 ;;
esac

logs=$(mktemp -d "${TMPDIR:-/tmp}/metten-gate.XXXXXX")
failed=0
names=()
pids=()

check() { # name, command...: starts one check in the background
  local name=$1
  shift
  ( SECONDS=0; "$@" >"$logs/$name.log" 2>&1; code=$?; echo "$SECONDS" >"$logs/$name.time"; exit "$code" ) &
  names+=("$name")
  pids+=("$!")
}

finish() { # waits for every started check and reports it
  local i name
  for i in "${!pids[@]}"; do
    name=${names[$i]}
    if wait "${pids[$i]}"; then
      echo "PASS  $name ($(cat "$logs/$name.time")s)"
    else
      failed=1
      echo "FAIL  $name: $logs/$name.log"
      tail -n 20 "$logs/$name.log" | sed 's/^/      /'
    fi
  done
  names=()
  pids=()
}

container() {
  docker build -t metten:gate . && docker run --rm --network none metten:gate check
}

# Clippy has its own target folder so it does not wait for the test build's lock; each build gets
# half the cores.
cores=$(getconf _NPROCESSORS_ONLN)
export CARGO_BUILD_JOBS=${CARGO_BUILD_JOBS:-$(((cores + 1) / 2))}
check fmt cargo fmt --all --check
check clippy env CARGO_TARGET_DIR=target/gate-clippy \
  cargo clippy --workspace --all-targets --locked -- -D warnings
check test-build sh -c 'cargo test -p metten-engine --locked --no-run &&
  cargo test --workspace --exclude metten-engine --locked --no-run'
check node node --test tests/examples.test.mjs tests/dashboard.test.mjs
check scripts sh -c 'python3 tests/check-staged.test.py && python3 tests/paper-runner.test.py'
finish

# Together these run every `cargo test --workspace` test. These two assert wall-clock timing and fail
# on a loaded machine, so they run alone, before the halves that share it.
timed=(a_burst_of_changed_decisions_is_read_as_fast_as_it_arrives
  arena_runs_multiple_strategies_in_parallel)
if [ "$failed" = 0 ]; then
  check test-timed cargo test -p metten-runtime --lib --locked -- --test-threads=1 "${timed[@]}"
  finish
  check test-engine cargo test -p metten-engine --locked
  check test-runtime cargo test --workspace --exclude metten-engine --locked -- \
    --skip "${timed[0]}" --skip "${timed[1]}"
  finish
else
  echo "SKIP  tests: fix the failures above first"
fi

# After the Rust builds: the image compiles the workspace again.
if [ "$docker" = 1 ]; then
  check container container
  finish
else
  echo "SKIP  container (--no-docker): CI must pass it before merge"
fi

if [ "$failed" = 0 ]; then
  rm -rf "$logs"
  echo "GATE PASS"
else
  echo "GATE FAIL"
fi
exit "$failed"
