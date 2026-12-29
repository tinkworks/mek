#!/usr/bin/env bash
# Checks the migrations a change adds or edits (crates/mek-db/migrations) with the pinned pgmig
# (scripts/ci/pinned-binary.sh), on its embedded Postgres model. No server, compiles nothing.
#
#   scripts/ci/migrations.sh [--all] [base]     base: the commit to compare with (default: HEAD^1)
#
# The default suits CI (fetch-depth: 2). Locally, pass `origin/main`: it compares with the merge-base.
# With no migration changed it checks the newest; with --all, every one.
#
# - The up and the down apply, and the down gives back the schema from before the up.
# - The up leaves the version before it working (AGENTS.md): it drops or renames no table, column,
#   view, function or sequence, drops no default, identity, primary key or unique index (`ON CONFLICT`
#   needs it), changes no column's type and makes no column required. Where that is safe, the up says
#   why, on a line of its own: `-- breaks the version before: <why it is safe>`.
# - A new migration's number is above every merged one's: databases past it would skip it.
# - A merged up still makes the same schema: a database already past it never runs it again. Its
#   comments may change; so may its rows and triggers, which pgmig doesn't see.
#
# pgmig 0.2.1 doesn't see triggers, policies, grants or rows, so a down that leaves one passes
# (docs/ci.md, "Migrations"). Nothing else checks this, so a failed download fails the job. Rerun it.
set -euo pipefail
cd "$(dirname "$0")/../.."
dir=crates/mek-db/migrations

all=false
if [[ "${1:-}" == --all ]]; then
  all=true
  shift
fi
base=$(git merge-base "${1:-HEAD^1}" HEAD)

bin=$(scripts/ci/pinned-binary.sh tinkworks/pgmig) || {
  rc=$?
  [[ $rc == 3 ]] || exit "$rc"
  echo "::error title=pgmig didn't run::could not download it, so the migrations weren't checked: rerun this job"
  exit 1
}
[[ "$bin" == /* ]] || bin="$PWD/$bin"

tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
# pgmig loads a directory's files in the order of their names, and refuses one without files.
mkdir "$tmp/before" "$tmp/after" "$tmp/merged" "$tmp/now"
for state in before after merged now; do echo "-- An empty schema." >"$tmp/$state/000000.sql"; done
git archive "$base" "$dir" | tar -xf - -C "$tmp"
old="$tmp/$dir"

failed=0
fail() {
  echo "::error file=$1,title=Migration::$2"
  failed=1
}

# What turns the schema of directory $1 into that of $2, in $tmp/out: 0 for nothing, 3 for something,
# 1 when a file doesn't apply. It runs in $tmp, so that messages name the files shortly.
diff_schemas() {
  local rc=0
  (cd "$tmp" && "$bin" schema diff --exit-code --from "$1" --to "$2" "${@:3}") >"$tmp/out" 2>"$tmp/err" || rc=$?
  return "$rc"
}

breaking='.changes[] | .data as $d
  | (($d.table.name? | objects) // $d.table? // $d.name? // $d.function? // $d.from?) as $on
  | select((.kind | IN("drop_table", "drop_column", "drop_view", "drop_materialized_view", "drop_function",
      "drop_procedure", "drop_sequence", "drop_schema", "alter_column_type", "set_not_null",
      "drop_default", "drop_identity", "rename_table", "rename_column", "rename_sequence"))
    or (.kind == "drop_index" and $d.index.unique)
    or (.kind == "drop_constraint" and ($d.constraint.kind | IN("unique", "primary_key")))
    or (.kind == "add_column" and $d.column.not_null and $d.column.default == null and $d.column.identity == null
      and $d.column.generated == null))
  | if .kind == "add_column" then "add a required column \($d.column.name) without a default" else .kind end
    + (($on | objects | " on \(.name)") // "") + (($d.column | strings | " \(.)") // "")
    + ((($d.index.name? // $d.constraint.name?) | strings | " \(.)") // "")
    + (if .kind | startswith("rename_") then (($d.from | strings | " \(.)") // "") + " to \($d.to)" else "" end)'

check() {
  local name=$1 up="$dir/$1.up.sql" down="$dir/$1.down.sql" rc=0 found
  cp "$up" "$tmp/after/"
  diff_schemas before after --format json || rc=$?
  if [[ $rc != 0 && $rc != 3 ]]; then
    fail "$up" "the up doesn't apply: $(jq -r '.message // .' "$tmp/out" | tr '\n' ' ')"
    return 0
  fi
  found=$(jq -r "$breaking" "$tmp/out")
  if [[ -n "$found" ]] && ! grep -Eq '^-- breaks the version before: .+' "$up"; then
    fail "$up" "the version before may stop working (AGENTS.md); if it won't, say why on a line '-- breaks the version before: <why it is safe>'"
    echo "$found"
  fi

  if [[ ! -f "$down" ]]; then
    fail "$up" "it has no down"
    return 0
  fi
  # After its up: "then" sorts behind "sql".
  cp "$down" "$tmp/after/$name.up.then.down.sql"
  rc=0
  diff_schemas after before || rc=$?
  rm "$tmp/after/$name.up.then.down.sql"
  case $rc in
    0) ;;
    3)
      fail "$down" "the down doesn't give back the schema from before the up; still missing:"
      cat "$tmp/out"
      ;;
    *) fail "$down" "the down doesn't apply after its up: $(tr '\n' ' ' <"$tmp/err")" ;;
  esac
}

ups=("$dir"/*.up.sql)
newest=$(basename "${ups[${#ups[@]} - 1]}")
# The newest merged number, in base 10 whatever its zeros.
last=0
for was in "$old"/*.up.sql; do
  number=$(basename "$was")
  number=$((10#${number%%_*}))
  ((number <= last)) || last=$number
done
changed=()
for up in "${ups[@]}"; do
  file=$(basename "$up")
  name=${file%.up.sql}
  if ! cmp -s "$up" "$old/$file" || ! cmp -s "$dir/$name.down.sql" "$old/$name.down.sql"; then changed+=("$name"); fi
  if [[ ! -f "$old/$file" ]] && ((10#${name%%_*} <= last)); then
    fail "$up" "its number isn't above the newest merged one, $last: databases past it would skip it"
  fi
done
[[ ${#changed[@]} -gt 0 ]] || changed=("${newest%.up.sql}")

checked=0
for up in "${ups[@]}"; do
  file=$(basename "$up")
  name=${file%.up.sql}
  if $all || [[ " ${changed[*]} " == *" $name "* ]]; then
    check "$name"
    checked=$((checked + 1))
  fi
  cp "$up" "$tmp/before/"
  cp "$up" "$tmp/after/"
done

# The merged ups, as they were and as they are.
edited=()
for was in "$old"/*.up.sql; do
  file=$(basename "$was")
  cp "$was" "$tmp/merged/"
  [[ ! -f "$dir/$file" ]] || cp "$dir/$file" "$tmp/now/"
  cmp -s "$was" "$dir/$file" || edited+=("$file")
done
if [[ ${#edited[@]} -gt 0 ]]; then
  rc=0
  diff_schemas merged now || rc=$?
  if [[ $rc != 0 ]]; then
    fail "$dir/${edited[0]}" "a merged migration makes another schema now (${edited[*]}): databases past it never run it again, so add a new migration"
    cat "$tmp/out" "$tmp/err"
  fi
fi

[[ $failed == 0 ]] || exit 1
echo "migrations: $checked checked, ${#edited[@]} merged ones edited: ok"
