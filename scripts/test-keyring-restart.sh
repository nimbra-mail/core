#!/usr/bin/env bash
# Tests saving and reading sign-ins across restarts of a real GNOME Keyring (Linux).
#
# The keyring is a throwaway: its own D-Bus, home and runtime folder, all gone after. The
# one of whoever runs this is never reached. Needs gnome-keyring-daemon, dbus-run-session
# and gdbus.
set -euo pipefail

if [[ "${1:-}" != "--inside" ]]; then
  cd "$(dirname "$0")/.."
  # Built before the home changes, for cargo and rustup to find theirs.
  test_binary="$(cargo test -p nimbra-core --lib --no-run --message-format=json |
    sed -n 's/.*"executable":"\([^"]*nimbra_core-[^"]*\)".*/\1/p' | tail -1)"
  [[ -x "$test_binary" ]] || { echo "no test binary was built" >&2; exit 1; }
  dir="$(mktemp -d)"
  trap 'rm -rf "$dir"' EXIT
  mkdir -m 700 "$dir/home" "$dir/run"
  env -i PATH="$PATH" HOME="$dir/home" XDG_RUNTIME_DIR="$dir/run" TEST_DIR="$dir" \
    dbus-run-session -- "$PWD/scripts/test-keyring-restart.sh" --inside "$test_binary"
  exit
fi

# What the test runs to restart the keyring: end the one there is, start another, and wait
# until it answers.
cat > "$TEST_DIR/restart" <<'RESTART'
#!/usr/bin/env bash
set -euo pipefail
owned() {
  [[ "$(gdbus call --session -d org.freedesktop.DBus -o /org/freedesktop/DBus \
    -m org.freedesktop.DBus.NameHasOwner org.freedesktop.secrets)" == *true* ]]
}
if [[ -s "$TEST_DIR/pid" ]]; then
  kill "$(cat "$TEST_DIR/pid")"
  for _ in $(seq 100); do owned || break; sleep 0.05; done
fi
printf 'test' | gnome-keyring-daemon --foreground --unlock --components=secrets \
  >> "$TEST_DIR/daemon.log" 2>&1 &
echo $! > "$TEST_DIR/pid"
for _ in $(seq 100); do owned && exit 0; sleep 0.05; done
echo "the keyring did not start" >&2
cat "$TEST_DIR/daemon.log" >&2
exit 1
RESTART
chmod +x "$TEST_DIR/restart"
trap 'kill "$(cat "$TEST_DIR/pid")" 2>/dev/null || true' EXIT
"$TEST_DIR/restart"
NIMBRA_TEST_KEYRING_RESTART="$TEST_DIR/restart" "$2" --ignored --exact \
  secret_store::tests::a_restarted_keyring_saves_and_reads
