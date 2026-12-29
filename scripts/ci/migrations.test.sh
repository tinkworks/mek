#!/usr/bin/env bash
# migrations.sh against a fake `curl` and a fake pgmig, whose SQL is one word to a line: `+x` makes the
# table x, `-x` drops it, `oops` fails, and a line of JSON is a change that its plan has. Which migrations a change checks, and what fails. No network.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
fail() { echo "FAIL: $*" >&2; exit 1; }

m=crates/mek-db/migrations
mkdir -p "$tmp/repo/scripts/ci" "$tmp/repo/ci" "$tmp/repo/$m" "$tmp/bin"
cp "$here/migrations.sh" "$here/pinned-binary.sh" "$here/tools.sh" "$tmp/repo/scripts/ci/"
# pgmig's archive has its folder in it, and its name the version before the target.
case "$(uname -s) $(uname -m)" in
  "Linux x86_64") target=x86_64-unknown-linux-musl ;;
  "Linux aarch64") target=aarch64-unknown-linux-musl ;;
  *) target=aarch64-apple-darwin ;;
esac
folder="pgmig-v1.2.3-$target"
mkdir "$tmp/$folder"
cat >"$tmp/$folder/pgmig" <<'EOS'
#!/usr/bin/env bash
# schema diff --exit-code --from DIR --to DIR [--format json]
schema() {
  local file line have=""
  for file in "$1"/*.sql; do
    while read -r line; do
      case "$line" in
        +*) have="$have ${line#+}" ;;
        -[a-z]*) have=" $have "; have="${have/ ${line#-} / }" ;;
        oops) echo "error: $file: oops" >&2; return 1 ;;
      esac
    done <"$file"
  done
  tr ' ' '\n' <<<"$have" | sed '/^$/d' | sort -u
}
from=$(schema "$5") || exit 1
to=$(schema "$7") || exit 1
gone=$(comm -23 <(echo "$from") <(echo "$to") | sed '/^$/d')
new=$(comm -13 <(echo "$from") <(echo "$to") | sed '/^$/d')
if [[ "${9:-}" == json ]]; then
  # The changes that only the files to come to have.
  planned=$(cat "$7"/*.sql | grep '^{' || true)
  if [[ -n "$planned" ]]; then
    jq -s '{changes: .}' <<<"$planned"
    exit 3
  fi
  { sed 's/^/drop_table /' <<<"$gone"; sed 's/^/create_table /' <<<"$new"; } |
    jq -Rn '{changes: [inputs | split(" ") | select(.[1] != "") | {kind: .[0], data: {table: {name: {name: .[1]}}}}]}'
else
  echo $gone $new
fi
[[ -z "$gone$new" ]] || exit 3
EOS
chmod +x "$tmp/$folder/pgmig"
tar -czf "$tmp/archive.tar.gz" -C "$tmp" "$folder"
cat >"$tmp/bin/curl" <<'EOS'
#!/usr/bin/env bash
[[ -z "${FAKE_CURL_FAILS:-}" ]] || exit 22
while [[ $# -gt 0 ]]; do [[ "$1" != -o ]] || { cp "$ARCHIVE" "$2"; exit 0; }; shift; done
EOS
chmod +x "$tmp/bin/curl"
export PATH="$tmp/bin:$PATH" ARCHIVE="$tmp/archive.tar.gz"

cd "$tmp/repo"
echo "pgmig 1.2.3" >ci/tools.txt
hash=$(if command -v sha256sum >/dev/null; then sha256sum "$tmp/archive.tar.gz"; else shasum -a 256 "$tmp/archive.tar.gz"; fi)
echo "${hash%% *}  $folder.tar.gz" >ci/tools.sha256
echo target >.gitignore

# migration NAME UP DOWN, each a list of words.
migration() {
  tr ' ' '\n' <<<"$2" >"$m/$1.up.sql"
  tr ' ' '\n' <<<"$3" >"$m/$1.down.sql"
}
check() { scripts/ci/migrations.sh "$@" 2>&1; }
# What must fail, and the words it must say; then the merged migrations again.
refused() {
  local out
  ! out=$(check HEAD) || fail "$1 passed: $out"
  grep -qF -- "$2" <<<"$out" || fail "$1: no '$2' in: $out"
  git checkout -q "$m"
  git clean -fdq "$m"
}
migration 000001_a "+a" "-a"
migration 000002_b "+b" "-b"
git init -q .
git add .
git -c user.name=t -c user.email=t@example.invalid -c commit.gpgsign=false commit -q -m merged

! out=$(FAKE_CURL_FAILS=1 check HEAD) || fail "a failed download must fail the job: $out"
grep -q '^::error title=pgmig' <<<"$out" || fail "a failed download gave no error: $out"

[[ "$(check HEAD)" == "migrations: 1 checked, 0 merged ones edited: ok" ]] || fail "with none changed, the newest: $(check HEAD)"
[[ "$(check --all HEAD)" == "migrations: 2 checked, 0 merged ones edited: ok" ]] || fail "--all: $(check --all HEAD)"
migration 000003_c "+c" "-c"
migration 000004_d "+d" "-d"
[[ "$(check HEAD)" == "migrations: 2 checked, 0 merged ones edited: ok" ]] || fail "the new ones: $(check HEAD)"
git clean -fdq "$m"

migration 000003_c "oops" "-c"
refused "an up that doesn't apply" "the up doesn't apply"
migration 000003_c "+c" "oops"
refused "a down that doesn't apply" "the down doesn't apply"
migration 000003_c "+c +d" "-c"
refused "a down that leaves something" "the down doesn't give back the schema"
migration 000003_c "+c" "-c"
rm "$m/000003_c.down.sql"
refused "an up without a down" "it has no down"

migration 000003_c "-a" "+a"
refused "a dropped table" "drop_table on a"
migration 000003_c "-a" "+a"
echo "-- breaks the version before: nothing reads it" >>"$m/000003_c.up.sql"
out=$(check HEAD) || fail "a drop that says why: $out"
git clean -fdq "$m"

# What pgmig 0.2.1 prints for a change, less what the check doesn't read; and how it is named, if refused.
table='"table":{"schema":"public","name":"t"}'
column() { echo '{"kind":"add_column","data":{'"$table"',"column":{"name":"c","not_null":'"$1"',"default":'"$2"',"identity":'"$3"'}}}'; }
while IFS='|' read -r change named; do
  migration 000003_c "$change" "-c"
  if [[ -n "$named" ]]; then
    refused "$change" "$named"
  else
    out=$(check HEAD) || fail "$change was refused: $out"
    git clean -fdq "$m"
  fi
done <<EOS
{"kind":"drop_column","data":{$table,"column":"c"}}|drop_column on t c
{"kind":"alter_column_type","data":{$table,"column":"c"}}|alter_column_type on t c
{"kind":"set_not_null","data":{$table,"column":"c"}}|set_not_null on t c
{"kind":"drop_not_null","data":{$table,"column":"c"}}|
{"kind":"drop_default","data":{$table,"column":"c"}}|drop_default on t c
{"kind":"set_default","data":{$table,"column":"c"}}|
{"kind":"drop_identity","data":{$table,"column":"c"}}|drop_identity on t c
{"kind":"rename_table","data":{"from":{"name":"t"},"to":"u"}}|rename_table on t to u
{"kind":"rename_column","data":{$table,"from":"c","to":"d"}}|rename_column on t c to d
{"kind":"rename_sequence","data":{"from":{"name":"s"},"to":"r"}}|rename_sequence on s to r
{"kind":"rename_index","data":{$table,"from":"i","to":"j"}}|
{"kind":"drop_index","data":{$table,"index":{"name":"i","unique":true}}}|drop_index on t i
{"kind":"drop_index","data":{$table,"index":{"name":"i","unique":false}}}|
{"kind":"drop_constraint","data":{$table,"constraint":{"name":"k","kind":"unique"}}}|drop_constraint on t k
{"kind":"drop_constraint","data":{$table,"constraint":{"name":"k","kind":"primary_key"}}}|drop_constraint on t k
{"kind":"drop_constraint","data":{$table,"constraint":{"name":"k","kind":"check"}}}|
$(column true null null)|add a required column c without a default on t
$(column true '"0"' null)|
$(column true null '{"always":true}')|
$(column false null null)|
EOS

migration 000000_c "+c" "-c"
refused "a number below the merged ones" "its number isn't above the newest merged one, 2"
migration 000002_c "+c" "-c"
refused "a merged one's number" "its number isn't above the newest merged one, 2"

echo "+z" >>"$m/000001_a.up.sql"
echo "-z" >>"$m/000001_a.down.sql"
refused "a merged migration with another schema" "makes another schema now (000001_a.up.sql)"
rm "$m"/000002_b.*
refused "a merged migration that is gone" "makes another schema now (000002_b.up.sql)"
echo "-- Reworded." >>"$m/000001_a.up.sql"
[[ "$(check HEAD)" == "migrations: 1 checked, 1 merged ones edited: ok" ]] || fail "a reworded comment: $(check HEAD)"

echo "migrations.test.sh: ok"
