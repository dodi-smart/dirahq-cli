#!/bin/bash
#
# Move this machine from dira 0.15 to 1.0 (DIRASH-0101).
#
#   switch-to-v1.sh                 show what would happen; changes nothing
#   switch-to-v1.sh --apply         do it
#   switch-to-v1.sh --apply --unsynced-ok
#                                   also when some history never reached the cloud.
#                                   It then exists only in the backup.
#
# dira 1.0 starts with an empty store and never reads the old one. This checks
# that everything 0.15 recorded is in the cloud, stops the 0.15 daemon, makes a
# backup and verifies it. Only then does it remove what belongs to 0.x: its
# hooks, its login service, its keychain entries and its data directory. It
# stops at the first check that fails.
#
# It leaves alone: the backup, anything of a 1.0 install, hooks of other tools,
# the dira binaries, and hooks inside your repos.
#
# Run it from a terminal, not from a coding agent, and close your agents first.
# Running it again is harmless. macOS and Linux, bash 3.2 or newer, sqlite3.

# `a && b || stop` is meant: stop when either fails. Backticks in messages are
# quotes for people.
# shellcheck disable=SC2015,SC2016

set -u -o pipefail
umask 077
export LC_ALL=C

apply=0
unsynced_ok=0
for arg in "$@"; do
  case "$arg" in
  --apply) apply=1 ;;
  --unsynced-ok) unsynced_ok=1 ;;
  -h | --help)
    sed -n '3,23p' "$0" | sed 's/^# \{0,1\}//'
    exit 0
    ;;
  *)
    echo "unknown option: $arg (try --help)" >&2
    exit 2
    ;;
  esac
done

say() { printf '%s\n' "$*"; }

daemon_stopped=0
removing=0
backup=""

# Every way out that is not the end comes through here.
stop() {
  printf '\nstopped: %s\n' "$*" >&2
  if [ "$removing" = 1 ]; then
    printf 'Some of 0.x is already removed. The backup is in %s\n' "$backup" >&2
    printf 'Run this again to finish.\n' >&2
  else
    [ "$daemon_stopped" = 1 ] && start_service
    printf 'Nothing was removed.\n' >&2
  fi
  exit 1
}
trap 'stop "interrupted"' INT TERM HUP

# --- where 0.x keeps its things ----------------------------------------------

os=$(uname -s)
[ -n "${HOME:-}" ] || stop "HOME is not set"
home=$(cd "$HOME" 2>/dev/null && pwd -P) || stop "HOME is not a directory: $HOME"
[ "$home" != / ] || stop "HOME is /, which cannot be right"

case "$os" in
Darwin)
  data="$home/Library/Application Support/sh.dirahq.dira"
  config="$data/config.toml"
  data_v1="$home/Library/Application Support/sh.dirahq.dira-v1"
  service="$home/Library/LaunchAgents/sh.dirahq.dirad.plist"
  runtime="$data"
  ;;
Linux)
  data="${XDG_DATA_HOME:-$home/.local/share}/dira"
  config="${XDG_CONFIG_HOME:-$home/.config}/dira/config.toml"
  data_v1="${XDG_DATA_HOME:-$home/.local/share}/dira-v1"
  service="$home/.config/systemd/user/dirad.service"
  runtime="${XDG_RUNTIME_DIR:-$data}"
  ;;
*) stop "this runs on macOS and Linux, not on $os" ;;
esac
db="$data/dira.db"
leftover="$data.removing"
backups="$home/dira-0.x-backup"

command -v sqlite3 >/dev/null 2>&1 || stop "sqlite3 is not installed. It reads the old store and makes the backup"

# Prints the real path of an existing directory, or fails.
real() { (cd "$1" 2>/dev/null && pwd -P); }

# The data directory must be a real directory inside this HOME, under its own
# name. Anything else is not what 0.15 made, and is never removed.
check_place() {
  local dir="$1" got
  [ -e "$dir" ] || [ -L "$dir" ] || return 0
  [ ! -L "$dir" ] || stop "$dir is a link. This only handles a data directory in its usual place"
  got=$(real "$dir") || stop "cannot read $dir"
  case "$got" in
  "$home"/*) ;;
  *) stop "$dir is outside your home directory ($home)" ;;
  esac
}
for var in DIRA_DB_PATH DIRA_CONFIG_DIR DIRA_SOCKET_PATH; do
  eval "value=\${$var:-}"
  [ -z "$value" ] || stop "$var is set, so dira keeps its files somewhere else. This only handles the usual places. Unset it if it is not for 0.15"
done
if [ -f "$config" ] && grep -Eq '^[[:space:]]*(db_path|socket_path)[[:space:]]*=' "$config"; then
  stop "$config moves the store or the socket. This only handles the usual places"
fi
check_place "$data"
check_place "$leftover"

# Every answer is one plain value a line. Newer versions of sqlite3 quote and
# escape in other output modes.
sqlite() { sqlite3 -batch -noheader -list "$@"; }

# --- reading the old store ----------------------------------------------------

scratch=$(mktemp -d "${TMPDIR:-/tmp}/dira-switch.XXXXXX") || stop "cannot make a temporary directory"
trap 'rm -rf "${scratch:?}"' EXIT

# Ask the old store. It must not change before the backup, so it is opened with
# the files that are there: read-only beside a WAL that is in use, and as an
# unchanging file when there is none.
sql() {
  if [ -e "$db-wal" ] && [ -e "$db-shm" ]; then
    sqlite -readonly "$db" "$1"
  elif [ -s "$db-wal" ]; then
    # A WAL without its index: reading would create one. Read a copy.
    if [ ! -e "$scratch/dira.db" ]; then
      cp "$db" "$scratch/dira.db" && cp "$db-wal" "$scratch/dira.db-wal" || return 1
    fi
    sqlite "$scratch/dira.db" "$1"
  else
    # `?`, `#` and `%` mean something in a URI.
    sqlite "file:$(printf '%s' "$db" | sed -e 's/%/%25/g' -e 's/?/%3f/g' -e 's/#/%23/g')?immutable=1" "$1"
  fi
}
meta() { sql "SELECT value FROM meta WHERE key = '$1'"; }

# A checksum over every row and table. Two stores with the same one hold the
# same. Fails when the store cannot be read to its end.
census() { "$1" .dump | awk '{ last = $0; print } END { if (last != "COMMIT;") exit 1 }' | checksum -; }

check_store() {
  local id
  id=$(sql "PRAGMA application_id") || stop "cannot read $db"
  # "dira" in ASCII, which only 1.0 writes.
  [ "$id" != 1684632161 ] || stop "$db was written by dira 1.0, not by 0.x"
  id=$(sql "SELECT count(*) FROM sqlite_master WHERE name IN ('events', 'token_usage', 'meta', 'artifacts')")
  [ "$id" = 4 ] || stop "$db is not a store of dira 0.15"
}

# Is everything in the cloud?
check_sync() {
  local cursor events tokens commits spooled recent device problem=""
  device=$(meta device_id)
  cursor=$(meta sync_cursor_event_id)
  events=$(sql "SELECT count(*) FROM events WHERE id > '$cursor'")
  cursor=$(meta sync_cursor_token_rowid)
  tokens=$(sql "SELECT count(*) FROM token_usage WHERE rowid > ${cursor:-0}")
  cursor=$(meta sync_cursor_artifact_rowid)
  commits=$(sql "SELECT count(*) FROM artifacts WHERE rowid > ${cursor:-0}")
  spooled=$(find "$data/spool" -maxdepth 1 -type f -name '*.json' 2>/dev/null | wc -l | tr -d ' ')
  case "$events$tokens$commits$spooled" in
  *[!0-9]* | '') stop "cannot tell from $db whether sync is finished" ;;
  esac
  # A session still open would go on in a store that is about to go.
  recent=$(sql "SELECT count(*) FROM events WHERE at > strftime('%Y-%m-%dT%H:%M:%S', 'now', '-2 minutes')")
  [ "$recent" = 0 ] || stop "dira recorded something in the last two minutes. Close your coding agents, wait, and run this again"

  if [ -z "$device" ]; then
    problem="this device is not linked, so its history is not in the cloud"
  elif [ "$events" != 0 ] || [ "$tokens" != 0 ] || [ "$commits" != 0 ] || [ "$spooled" != 0 ]; then
    problem="sync is not finished: $events event(s), $tokens token row(s), $commits commit(s) and $spooled spooled hook(s) are not in the cloud"
  fi
  if [ -z "$problem" ]; then
    say "  ok    everything 0.15 recorded is in the cloud"
  elif [ "$unsynced_ok" = 1 ]; then
    say "  note  $problem. It will exist only in the backup"
  else
    stop "$problem. See \`dira device status\`. --unsynced-ok goes on without it"
  fi
}

# --- the hooks ------------------------------------------------------------------

harness_files() {
  printf '%s\n' \
    "${CLAUDE_CONFIG_DIR:-$home/.claude}/settings.json" \
    "$home/.gemini/settings.json" \
    "$home/.cursor/hooks.json" \
    "$home/.grok/hooks/dira.json"
}
codex_file="${CODEX_HOME:-$home/.codex}/config.toml"
opencode_file="$home/.config/opencode/plugin/dira.js"

# What `dira init` writes: the path of dira, quoted if it has a space, then
# `hook <harness>` and nothing else.
is_plain_hook() {
  [[ $1 =~ ^(\"/[^\"]*/dira\"|/[^\"\'\$\`\;\&\|]*/dira|dira)\ hook\ (claude|gemini|cursor|grok|codex)$ ]]
}
# Any other command that runs `dira hook`.
mentions_hook() {
  [[ $1 =~ (^|[^A-Za-z0-9_-])dira[\"\']?\ +hook\ +(claude|gemini|cursor|grok|codex) ]]
}

# `0`, `1` or `unknown`: the major version of the dira a hook runs. Each is
# asked once.
asked=""
hook_major() {
  local exe="${1% hook *}" line major
  exe="${exe#\"}"
  exe="${exe%\"}"
  major=$(printf '%s' "$asked" | awk -F '\t' -v exe="$exe" '$2 == exe { print $1; exit }')
  if [ -z "$major" ]; then
    # Its own HOME, so that asking changes nothing.
    line=$(HOME="$scratch" DIRA_NO_UPDATE_CHECK=1 "$exe" --version </dev/null 2>/dev/null | head -n 1)
    case "$line" in
    "dira 0."*) major=0 ;;
    "dira "[1-9]*) major=1 ;;
    *) major=unknown ;;
    esac
  fi
  answer="$major"
}
remember() {
  asked="$asked$1	$2
"
}

literal() { sed "s/'/''/g" "$1"; }

# `<path in the document> <> <command>` for each command in a file. In JSON the
# last comes first, so that removing one does not move the others.
json_commands() {
  printf "SELECT path || ' <> ' || replace(replace(atom, char(10), ' '), char(9), ' ') FROM json_tree('%s') WHERE key = 'command' AND type = 'text' ORDER BY id DESC;\n" "$(literal "$1")" | sqlite
}

toml_commands() {
  sed -n "s/^[[:space:]]*command[[:space:]]*=[[:space:]]*\(.*[^[:space:]]\)[[:space:]]*\$/\1/p" "$1" | while IFS= read -r v; do
    case "$v" in
    \"*\") printf 'x <> %s\n' "$(printf '%s' "$v" | sed -e 's/^"//' -e 's/"$//' -e 's/\\"/"/g')" ;;
    \'*\') printf 'x <> %s\n' "$(printf '%s' "$v" | sed -e "s/^'//" -e "s/'\$//")" ;;
    *) printf 'x <> %s\n' "$v" ;;
    esac
  done
}

# Look at one file. Sets `count` to its 0.x hooks, or stops on one it cannot
# judge. A hook that runs a 1.0 dira, and one of another tool, is not counted.
count=0
judge_file() {
  local file="$1" list="$scratch/list" line where command answer seen=0
  count=0
  "$2" "$file" >"$list" 2>/dev/null || stop "$file cannot be read"
  while IFS= read -r line; do
    where="${line%% <> *}"
    command="${line#* <> }"
    [ -n "$command" ] || continue
    if is_plain_hook "$command"; then
      hook_major "$command"
      where="${command% hook *}"
      where="${where#\"}"
      remember "$answer" "${where%\"}"
      seen=$((seen + 1))
      case "$answer" in
      0) count=$((count + 1)) ;;
      1) ;;
      *) stop "$file runs \`$command\`, and that dira does not say which version it is. Remove the hook yourself if it is from 0.15" ;;
      esac
    elif mentions_hook "$command"; then
      stop "$file runs \`$command\`, which is not how \`dira init\` wrote it. Remove or restore that hook yourself"
    fi
  done <"$list"
  # Each one the text shows must have been judged. If the file was read wrongly,
  # a hook of 0.x would stay without a word.
  where=$(grep -Eo "(^|[^A-Za-z0-9_-])dira[\\\"']* +hook +(claude|gemini|cursor|grok|codex)" "$file" | wc -l | tr -d ' ')
  [ "$where" -le "$seen" ] || stop "$file has $where dira hook(s) and only $seen could be read. Remove those from 0.15 yourself"
}

# --- the plan -------------------------------------------------------------------

targets=()
kinds=()
counts=()
find_hooks() {
  local file
  targets=()
  kinds=()
  counts=()
  while IFS= read -r file; do
    [ -s "$file" ] || continue
    [ "$(printf "SELECT json_valid('%s');\n" "$(literal "$file")" | sqlite 2>/dev/null)" = 1 ] ||
      {
        grep -q 'dira' "$file" && stop "$file is not valid JSON, so its hooks cannot be judged"; continue
      }
    judge_file "$file" json_commands
    [ "$count" -gt 0 ] || continue
    targets+=("$file")
    kinds+=(json)
    counts+=("$count")
  done < <(harness_files)
  if [ -s "$codex_file" ]; then
    judge_file "$codex_file" toml_commands
    if [ "$count" -gt 0 ]; then
      targets+=("$codex_file")
      kinds+=(toml)
      counts+=("$count")
    fi
  fi
  # The plugin names its daemon's port. 1.0 has another one.
  if [ -f "$opencode_file" ]; then
    local port
    port=$(sed -n 's/^[[:space:]]*http_port[[:space:]]*=[[:space:]]*\([0-9]*\).*/\1/p' "$config" 2>/dev/null | head -n 1)
    if grep -q "127.0.0.1:${port:-8722}/hooks/opencode" "$opencode_file"; then
      grep -q 'auto-generated by `dira init opencode`' <<<"$(head -n 1 "$opencode_file")" ||
        stop "$opencode_file talks to dira 0.x but is not the file \`dira init\` wrote. Remove it yourself"
      targets+=("$opencode_file")
      kinds+=(plugin)
      counts+=(1)
    fi
  fi
}

has_keychain_entry() {
  if [ "$os" = Darwin ]; then
    security find-generic-password -s sh.dirahq.dira -a "$1" >/dev/null 2>&1
  else
    command -v secret-tool >/dev/null 2>&1 &&
      secret-tool lookup service sh.dirahq.dira username "$1" >/dev/null 2>&1
  fi
}
delete_keychain_entry() {
  if [ "$os" = Darwin ]; then
    security delete-generic-password -s sh.dirahq.dira -a "$1" >/dev/null 2>&1
  else
    secret-tool clear service sh.dirahq.dira username "$1" >/dev/null 2>&1
  fi
}

is_our_service() {
  if [ "$os" = Darwin ]; then
    grep -q '<string>sh.dirahq.dirad</string>' "$service" && grep -q '/dirad</string>' "$service"
  else
    grep -q '^ExecStart=.*/dirad"\{0,1\}$' "$service"
  fi
}

find_all() {
  find_hooks
  has_service=0
  if [ -f "$service" ]; then
    is_our_service || stop "$service is not the service dira 0.15 wrote. Remove it yourself"
    has_service=1
  fi
  accounts=""
  local a
  for a in device-secret device-pending-secret; do
    if has_keychain_entry "$a"; then accounts="$accounts $a"; fi
  done
}

# --- the daemon -------------------------------------------------------------------

start_service() {
  [ "$has_service" = 1 ] || {
    say 'The 0.15 daemon is stopped. Start it with `dira daemon start`.'
    return
  }
  if [ "$os" = Darwin ]; then
    launchctl load "$service" >/dev/null 2>&1
  else
    systemctl --user start dirad.service >/dev/null 2>&1
  fi
  say "The 0.15 daemon was started again."
}

# Who has the old store open. A 1.0 daemon has another one.
holders() {
  if command -v lsof >/dev/null 2>&1; then
    lsof -t -- "$db" 2>/dev/null
  else
    local fd
    for fd in /proc/[0-9]*/fd/*; do
      [ "$(readlink "$fd" 2>/dev/null)" = "$db" ] || continue
      fd="${fd#/proc/}"
      printf '%s\n' "${fd%%/*}"
    done | sort -u
  fi
}

stop_daemon() {
  local pid i
  daemon_stopped=1
  if [ "$has_service" = 1 ]; then
    if [ "$os" = Darwin ]; then
      launchctl unload "$service" >/dev/null 2>&1
    else
      systemctl --user stop dirad.service >/dev/null 2>&1
    fi
  fi
  # One started by hand. The pidfile can be old, so the process must also have
  # the old store open and be a dirad.
  pid=$(cat "$runtime/dirad.pid" 2>/dev/null)
  case "$pid" in
  '' | *[!0-9]*) ;;
  *)
    if grep -qx "$pid" <<<"$(holders)" && grep -q 'dirad$' <<<"$(ps -p "$pid" -o comm= 2>/dev/null)"; then
      kill "$pid" 2>/dev/null
    fi
    ;;
  esac
  for i in 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 19 20; do
    [ -n "$(holders)" ] || return 0
    sleep 0.5
  done
  stop "process $(holders | tr '\n' ' ')still has $db open. Stop it and run this again"
}

# --- the backup -------------------------------------------------------------------

checksum() {
  if command -v shasum >/dev/null 2>&1; then shasum -a 256 "$@"; else sha256sum "$@"; fi
}

sql_backup() { sqlite -readonly "$backup/dira.db" "$1"; }

# A backup counts once it says so itself: COMPLETE is written last, and lists
# what every file in it was.
verify_backup() {
  local dir="$1"
  [ -s "$dir/COMPLETE" ] && (cd "$dir" && checksum -c COMPLETE) >/dev/null 2>&1
}

make_backup() {
  local i file
  backup="$backups/$(date -u +%Y%m%dT%H%M%SZ)"
  mkdir -p "$backups" && mkdir "$backup" || stop "cannot create $backup"
  # `.backup` is SQLite's own online copy. It takes what is still in the WAL.
  sqlite "$db" ".backup '$(printf '%s' "$backup/dira.db" | sed "s/'/''/g")'" || stop "the backup of $db failed"
  [ "$(sqlite "$backup/dira.db" 'PRAGMA integrity_check; PRAGMA journal_mode = DELETE;' | tr '\n' ' ')" = "ok delete " ] ||
    stop "the backup in $backup is damaged"
  census sql >"$scratch/old" && census sql_backup >"$scratch/new" || stop "cannot compare the backup with $db"
  [ -s "$scratch/old" ] && cmp -s "$scratch/old" "$scratch/new" || stop "the backup in $backup does not hold everything in $db"

  if [ -f "$config" ]; then cp "$config" "$backup/config.toml" || stop "cannot back up $config"; fi
  if [ -f "$service" ]; then cp "$service" "$backup/" || stop "cannot back up $service"; fi
  if [ -d "$data/spool" ]; then cp -R "$data/spool" "$backup/spool" || stop "cannot back up $data/spool"; fi
  i=0
  while [ "$i" -lt "${#targets[@]}" ]; do
    file="${targets[$i]}"
    cp "$file" "$backup/hooks-$i-$(basename "$file")" || stop "cannot back up $file"
    printf 'hooks-%s-%s was %s\n' "$i" "$(basename "$file")" "$file" >>"$backup/README"
    i=$((i + 1))
  done
  {
    printf 'dira 0.x on this machine, %s UTC. dira.db is an ordinary SQLite file.\n' "$(date -u '+%Y-%m-%d %H:%M')"
    printf 'It came from %s\n' "$data"
  } >>"$backup/README"
  # Listed before it exists, so that it is not in its own list.
  (cd "$backup" && find . -type f -exec "$BASH" -c "$(declare -f checksum); checksum \"\$@\"" sh {} +) >"$scratch/sums" && cp "$scratch/sums" "$backup/COMPLETE" ||
    stop "cannot finish the backup in $backup"
  verify_backup "$backup" || stop "the backup in $backup does not verify"
  say "  ok    backup verified: $backup"
}

# --- removing ---------------------------------------------------------------------

# SQLite writes JSON on one line. Put it back into two-space indentation.
pretty_json() {
  awk '
    function nl(  i) { printf "\n"; for (i = 0; i < depth; i++) printf "  " }
    {
      n = length($0)
      for (i = 1; i <= n; i++) {
        c = substr($0, i, 1)
        if (str) {
          printf "%s", c
          if (esc) esc = 0
          else if (c == "\\") esc = 1
          else if (c == "\"") str = 0
          continue
        }
        if (c == "\"") { str = 1; printf "%s", c }
        else if (c == "{" || c == "[") {
          d = substr($0, i + 1, 1)
          if (d == "}" || d == "]") { printf "%s%s", c, d; i++ }
          else { depth++; printf "%s", c; nl() }
        }
        else if (c == "}" || c == "]") { depth--; nl(); printf "%s", c }
        else if (c == ",") { printf ","; nl() }
        else if (c == ":") printf ": "
        else if (c != " " && c != "\t") printf "%s", c
      }
    }
    END { printf "\n" }'
}

# Remove the 0.x hooks from a JSON file into $scratch/out, and with them the
# groups and events they leave empty.
strip_json() {
  local file="$1" line where command answer at group
  printf "SELECT json('%s');\n" "$(literal "$file")" | sqlite >"$scratch/doc" || return 1
  json_commands "$file" >"$scratch/list" || return 1
  json() { printf "SELECT %s;\n" "$(printf '%s' "$1" | sed "s/@DOC@/'__DOC__'/g")" >"$scratch/q" && with_doc | sqlite; }
  with_doc() {
    awk -v doc="$scratch/doc" -v q="'" '
      BEGIN { while ((getline line < doc) > 0) d = d line; gsub(q, q q, d) }
      { while ((i = index($0, "__DOC__")) > 0) { printf "%s%s", substr($0, 1, i - 1), d; $0 = substr($0, i + 7) } print }' "$scratch/q"
  }
  drop() { json "json_remove(@DOC@, '$(printf '%s' "$1" | sed "s/'/''/g")')" >"$scratch/doc.new" && [ -s "$scratch/doc.new" ] && mv "$scratch/doc.new" "$scratch/doc"; }
  is_empty() { [ "$(json "json_extract(@DOC@, '$(printf '%s' "$1" | sed "s/'/''/g")')")" = "$2" ]; }
  while IFS= read -r line; do
    where="${line%% <> *}"
    command="${line#* <> }"
    is_plain_hook "$command" || continue
    hook_major "$command"
    [ "$answer" = 0 ] || continue
    drop "$where" || return 1
    at="${where%\[*\]}"
    while is_empty "$at" '[]'; do
      # `...[3].hooks` belongs to a group, which goes with its last hook.
      group="${at%.hooks}"
      case "$group" in
      "$at" | '$')
        drop "$at" || return 1; break
        ;;
      *\])
        drop "$group" || return 1
        at="${group%\[*\]}"
        ;;
      *)
        drop "$at" || return 1; break
        ;;
      esac
    done
  done <"$scratch/list"
  if is_empty '$.hooks' '{}'; then drop '$.hooks' || return 1; fi
  pretty_json <"$scratch/doc" >"$scratch/out"
}

# Remove the 0.x hooks from Codex's TOML into $scratch/out. `dira init` writes a
# `[[hooks.<Event>]]` table with one `[[hooks.<Event>.hooks]]` in it.
strip_toml() {
  local line where command answer
  toml_commands "$1" | while IFS= read -r line; do
    where="${line%% <> *}"
    command="${line#* <> }"
    is_plain_hook "$command" || continue
    hook_major "$command"
    if [ "$answer" = 0 ]; then printf '%s\n' "$command"; fi
  done >"$scratch/ours"
  awk -v ours="$scratch/ours" '
    BEGIN { n = 0; while ((getline line < ours) > 0) drop[line] = 1 }
    function value(s) {
      sub(/^[[:space:]]*command[[:space:]]*=[[:space:]]*/, "", s); sub(/[[:space:]]*$/, "", s)
      if (s ~ /^".*"$/) { s = substr(s, 2, length(s) - 2); gsub(/\\"/, "\"", s) }
      else if (s ~ /^\047.*\047$/) s = substr(s, 2, length(s) - 2)
      return s
    }
    # A new section starts at each table header.
    /^[[:space:]]*\[/ { n++; head[n] = $0 }
    { lines[n] = lines[n] $0 "\n" }
    /^[[:space:]]*command[[:space:]]*=/ { if (value($0) in drop) gone[n] = 1 }
    /^[[:space:]]*#/ { note[n] = note[n] $0 "\n" }
    END {
      for (i = 1; i <= n; i++) {
        if (head[i] !~ /^\[\[hooks\.[A-Za-z]+\.hooks\]\]/) gone[i] = 0
        if (head[i] ~ /^\[\[hooks\.[A-Za-z]+\]\]/) {
          # The group goes when every hook in it went.
          kids = 0; left = 0
          for (j = i + 1; j <= n && head[j] ~ /^\[\[hooks\.[A-Za-z]+\.hooks\]\]/; j++) { kids++; if (!gone[j]) left++ }
          if (kids > 0 && left == 0) gone[i] = 1
        }
      }
      for (i = 0; i <= n; i++) printf "%s", gone[i] ? note[i] : lines[i]
    }' "$1" >"$scratch/out"
}

# Make every edit in the scratch directory and check it there. Nothing is
# written to a harness file before all of them are good.
prepare_hooks() {
  local i=0 file list foreign
  while [ "$i" -lt "${#targets[@]}" ]; do
    file="${targets[$i]}"
    case "${kinds[$i]}" in
    json)
      strip_json "$file" || stop "could not edit a copy of $file"
      list=json_commands
      ;;
    toml)
      strip_toml "$file" || stop "could not edit a copy of $file"
      # Only lines that `dira init` writes may be missing, and none is new.
      # Read as text: with pipefail, diff's own exit code would hide a match.
      foreign=$(diff "$file" "$scratch/out" | grep '^[<>]' |
        grep -Ev '^<[[:space:]]*(\[\[hooks\.[A-Za-z.]+\]\]|(type|matcher|command)[[:space:]]*=.*)?$')
      if [ -n "$foreign" ]; then
        stop "could not take the 0.x hooks out of $file without touching other lines. Remove them yourself"
      fi
      list=toml_commands
      ;;
    plugin)
      i=$((i + 1))
      continue
      ;;
    esac
    # Every command that is not a 0.x hook is still there, in the same order.
    "$list" "$file" | sed 's/^.* <> //' | not_ours >"$scratch/want"
    "$list" "$scratch/out" | sed 's/^.* <> //' >"$scratch/got"
    cmp -s "$scratch/want" "$scratch/got" || stop "could not take the 0.x hooks out of $file without touching others. Remove them yourself"
    if [ "$file" = "$home/.grok/hooks/dira.json" ] && [ "$(tr -d ' \n' <"$scratch/out")" = '{}' ]; then
      rm -f "$scratch/out"
    else
      mv "$scratch/out" "$scratch/edit-$i"
    fi
    i=$((i + 1))
  done
}

not_ours() {
  local command answer
  while IFS= read -r command; do
    if is_plain_hook "$command"; then
      hook_major "$command"
      [ "$answer" != 0 ] || continue
    fi
    printf '%s\n' "$command"
  done
}

remove_hooks() {
  local i=0 file
  while [ "$i" -lt "${#targets[@]}" ]; do
    file="${targets[$i]}"
    say "  remove ${counts[$i]} dira 0.x hook(s) from $file"
    if [ ! -f "$scratch/edit-$i" ]; then
      rm -f "$file" || stop "could not remove $file"
    else
      # Into the file and not over it, so that a link and its mode stay.
      cat "$scratch/edit-$i" >"$file" || stop "could not write $file. Its old content is in $backup"
    fi
    i=$((i + 1))
  done
}

remove_data() {
  local got
  if [ -d "$data" ]; then
    # Nothing may have been written since the backup.
    [ -z "$(holders)" ] || stop "something opened $db again"
    if [ -f "$db" ]; then
      census sql >"$scratch/now" || stop "cannot read $db"
      cmp -s "$scratch/now" "$scratch/old" || stop "$db changed after the backup"
    fi
    say "  remove $data"
    # Renamed first, so that an interruption never leaves half a store that
    # looks whole.
    mv "$data" "$leftover" || stop "could not move $data"
  else
    say "  remove $leftover"
  fi
  got=$(real "$leftover") || stop "cannot read $leftover"
  case "$got" in
  "$home"/*.removing) rm -rf "${got:?}" || stop "could not remove $got" ;;
  *) stop "$leftover is not where it should be" ;;
  esac
}

# --- go ---------------------------------------------------------------------------

has_service=0
accounts=""
if [ "$apply" = 1 ]; then say "Moving this machine from dira 0.x to 1.0"; else say "What --apply would do. Nothing changes now."; fi
say ""
say "checks"
if [ -d "$data" ] && [ -d "$leftover" ]; then
  stop "both $data and $leftover exist. The second is from an interrupted run; move it away yourself"
fi
if [ -d "$data" ] && [ ! -f "$db" ]; then
  if [ -e "$db-wal" ] || [ -e "$db-shm" ]; then stop "$db is missing but its -wal or -shm is there"; fi
fi
if [ -f "$db" ]; then
  check_store
  check_sync
fi
find_all
if [ ! -f "$db" ] && { [ -d "$data" ] || [ -d "$leftover" ] || [ "${#targets[@]}" -gt 0 ] || [ "$has_service" = 1 ] || [ -n "$accounts" ]; }; then
  # The store is gone already, so an earlier run must have backed it up.
  for dir in "$backups"/*; do
    if [ -f "$dir/dira.db" ] && verify_backup "$dir"; then backup="$dir"; fi
  done
  [ -n "$backup" ] || stop "$db is missing and there is no complete backup in $backups. Remove the rest yourself if you do not need it"
  say "  ok    an earlier run made the backup $backup"
elif [ ! -f "$db" ]; then
  say "  ok    nothing of dira 0.x is here"
  say ""
  say "Nothing to do."
  exit 0
fi
prepare_hooks
if [ -d "$data_v1" ]; then say "  note  dira 1.0 is already set up here. It is left alone"; fi

if [ "$apply" = 0 ]; then
  say ""
  say "steps"
  [ ! -f "$db" ] || say "  stop the 0.x daemon, back up $db into $backups and verify the copy"
  i=0
  while [ "$i" -lt "${#targets[@]}" ]; do
    say "  remove ${counts[$i]} dira 0.x hook(s) from ${targets[$i]}"
    i=$((i + 1))
  done
  [ "$has_service" = 0 ] || say "  remove the login service $service"
  for a in $accounts; do say "  remove the keychain entry sh.dirahq.dira / $a"; done
  for d in "$data" "$leftover"; do [ ! -d "$d" ] || say "  remove $d"; done
  say ""
  say "Run it with --apply to do this."
  exit 0
fi

if [ -f "$db" ]; then
  stop_daemon
  # It may have written something on its way out.
  check_sync
  say "  ok    the 0.x daemon is stopped"
  make_backup
fi

say ""
say "removing"
verify_backup "$backup" || stop "the backup is missing or damaged"
removing=1
remove_hooks
if [ "$has_service" = 1 ]; then
  say "  remove the login service $service"
  if [ "$os" = Linux ]; then systemctl --user disable dirad.service >/dev/null 2>&1; fi
  rm -f "$service" || stop "could not remove $service"
  if [ "$os" = Linux ]; then systemctl --user daemon-reload >/dev/null 2>&1; fi
fi
for a in $accounts; do
  say "  remove the keychain entry sh.dirahq.dira / $a"
  delete_keychain_entry "$a" || stop "could not remove the keychain entry $a"
done
if [ -d "$data" ] || [ -d "$leftover" ]; then
  verify_backup "$backup" || stop "the backup is missing or damaged"
  remove_data
fi

say ""
say "Done. The backup stays in $backup"
say ""
say 'Next: install dira 1.0 and run `dira onboard`.'
say 'Repos where you ran `dira init` without --global have their own hooks. They work with 1.0'
say "once it is installed where 0.15 was."
