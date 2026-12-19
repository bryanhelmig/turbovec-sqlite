#!/usr/bin/env bash
set -euo pipefail

repo_root=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)

find_sqlite() {
  local candidate
  for candidate in \
    "${SQLITE3:-}" \
    /opt/homebrew/opt/sqlite/bin/sqlite3 \
    /usr/local/opt/sqlite/bin/sqlite3 \
    "$(command -v sqlite3 2>/dev/null || true)"
  do
    if [[ -n "$candidate" && -x "$candidate" ]] && \
       "$candidate" :memory: '.help .load' 2>/dev/null | grep -q '^\.load '; then
      printf '%s\n' "$candidate"
      return 0
    fi
  done
  return 1
}

sqlite_bin=$(find_sqlite) || {
  echo "No sqlite3 CLI with loadable-extension support was found." >&2
  echo "On macOS: brew install sqlite" >&2
  exit 1
}

case "$(uname -s)" in
  Darwin) extension="$repo_root/target/release/libturbovec_sqlite.dylib" ;;
  Linux) extension="$repo_root/target/release/libturbovec_sqlite.so" ;;
  MINGW*|MSYS*|CYGWIN*)
    extension=$(cygpath -m "$repo_root/target/release/turbovec_sqlite.dll")
    ;;
  *) echo "Unsupported platform: $(uname -s)" >&2; exit 1 ;;
esac

cd "$repo_root"
# Keep the single exception in .cargo/audit.toml specific to host SQLite.
# Check the resolved feature set, including features added by dependencies.
features=$(cargo tree --locked --target all -p libsqlite3-sys -e normal --depth 0 -f '{f}')
if [[ ",$features," != *,loadable_extension,* || ",$features," == *,bundled* ]]; then
  echo "Reassess RUSTSEC-2026-0459 before shipping these SQLite features: $features" >&2
  exit 1
fi
cargo build --release --locked

test_dir=$(mktemp -d "${TMPDIR:-/tmp}/turbovec-sqlite-test.XXXXXX")
trap 'rm -rf "$test_dir"' EXIT
database="$test_dir/smoke.db"

"$sqlite_bin" "$database" \
  -cmd ".load $extension" \
  < tests/smoke.sql

persisted=$(
  "$sqlite_bin" "$database" \
    -cmd ".load $extension" \
    "select turbovec_len(payload) from vector_indexes where name='documents'"
)
[[ "$persisted" == "3" ]]

chunked_rows=$(
  "$sqlite_bin" "$database" \
    -cmd ".load $extension" \
    "select count(*) from renamed_vectors"
)
[[ "$chunked_rows" == "3" ]]

if python3 - <<'PY'
import sqlite3
supported = (
    sqlite3.sqlite_version_info >= (3, 44, 0)
    and hasattr(sqlite3.Connection, "enable_load_extension")
)
raise SystemExit(not supported)
PY
then
  python3 -X faulthandler tests/unload.py "$extension"
  python3 -X faulthandler tests/multiconnection.py \
    "$test_dir/multiconnection.db" \
    "$extension"
  transaction_repetitions=${TRANSACTION_TEST_REPETITIONS:-1}
  if ! [[ "$transaction_repetitions" =~ ^[1-9][0-9]*$ ]]; then
    echo "TRANSACTION_TEST_REPETITIONS must be a positive integer" >&2
    exit 1
  fi
  for ((run = 1; run <= transaction_repetitions; run++)); do
    python3 -X faulthandler tests/transactions.py "$extension"
  done
  python3 -X faulthandler tests/allowlist.py "$extension"
  python3 -X faulthandler tests/savepoints.py "$extension"
  # Keep the required arguments in the array. Bash 3.2 on macOS treats an
  # empty array as an unset variable under set -u.
  upstream_baseline_args=("$extension")
  if [[ "${UPSTREAM_BASELINE_RELEASE:-0}" == "1" ]]; then
    upstream_baseline_args+=(--baseline-release)
  fi
  python3 -X faulthandler tests/upstream_upgrade.py "${upstream_baseline_args[@]}"
  python3 -X faulthandler tests/storage.py "$extension"
  # LEGACY_EXTENSION may name a 0.2.0 build; without it the upgrade test
  # simulates 0.2.0 storage and cannot check that 0.2.0 refuses the result.
  python3 -X faulthandler tests/lazy_index.py "$extension" \
    ${LEGACY_EXTENSION:+--legacy-extension "$LEGACY_EXTENSION"}
  # 20 seeds of 20 steps missed a lost-replacement rollback that 300 of 30
  # reproduce in about a second.
  python3 -X faulthandler tests/model_check.py "$extension" --seeds 300 --steps 30
  python3 -X faulthandler tests/model_check.py "$extension" \
    --seeds 60 --steps 30 --dimensions 512 --initial-rows 5000
  python3 -X faulthandler tests/recall_fixture.py "$extension"
  python3 -X faulthandler tests/savepoint_cost.py "$extension"
else
  python_sqlite_version=$(python3 -c 'import sqlite3; print(sqlite3.sqlite_version)')
  python_extension_loading=$(python3 - <<'PY'
import sqlite3
print("yes" if hasattr(sqlite3.Connection, "enable_load_extension") else "no")
PY
)
  if [[ "${REQUIRE_PYTHON_TESTS:-0}" == "1" ]]; then
    echo "Python tests require SQLite 3.44+ with extension loading; found SQLite $python_sqlite_version, extension loading: $python_extension_loading" >&2
    exit 1
  fi
  echo "Skipping Python-bound tests: SQLite $python_sqlite_version, extension loading: $python_extension_loading"
fi

if "$sqlite_bin" :memory: \
  -cmd ".load $extension" \
  "select turbovec_new(7, 4)" >/dev/null 2>&1
then
  echo "Expected invalid dimensions to fail" >&2
  exit 1
fi

if "$sqlite_bin" "$database" \
  -cmd ".load $extension" \
  "select * from turbovec_knn((select payload from vector_indexes), '[1, 2]', 2)" \
  >/dev/null 2>&1
then
  echo "Expected a query dimension mismatch to fail" >&2
  exit 1
fi

if "$sqlite_bin" "$database" \
  -cmd ".load $extension" \
  "update renamed_vectors set embedding='[0,0,0,1,0,0,0,0]' where rowid=1" \
  >/dev/null 2>&1
then
  echo "Expected contentless virtual-table UPDATE to fail" >&2
  exit 1
fi

if "$sqlite_bin" "$database" \
  -cmd ".load $extension" \
  "create view forbidden_turbovec_use as select count(*) from renamed_vectors; \
   select * from forbidden_turbovec_use" >/dev/null 2>&1
then
  echo "Expected DIRECTONLY virtual-table use from a view to fail" >&2
  exit 1
fi

if "$sqlite_bin" "$database" \
  -cmd ".load $extension" \
  "select turbovec_info('documents')" >/dev/null 2>&1
then
  echo "Expected turbovec_info() to reject a non-turbovec0 table" >&2
  exit 1
fi

format_database="$test_dir/newer-format.db"
cp "$database" "$format_database"
"$sqlite_bin" "$format_database" \
  "update renamed_vectors_chunks
     set data=cast(substr(data, 1, 4) || x'02' || substr(data, 6) as blob)
   where chunk_id=0;
   update renamed_vectors_info set generation=generation+1;"
format_error=$(
  "$sqlite_bin" "$format_database" \
    -cmd ".load $extension" \
    "select rowid from renamed_vectors
     where embedding match '[1,0,0,0,0,0,0,0]' and k=1" 2>&1 || true
)
if [[ "$format_error" != *"unsupported TurboVec format v8 revision 2"* ]] || \
   [[ "$format_error" != *"requires revision 1"* ]]
then
  echo "Expected a clear newer-format refusal, got: $format_error" >&2
  exit 1
fi

echo "turbovec-sqlite smoke tests passed with $($sqlite_bin --version | awk '{print $1}')"
