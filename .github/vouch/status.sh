#!/usr/bin/env bash
# Who someone is to this repository, by .github/VOUCHED.td (github.com/mitchellh/vouch):
# prints member (the owner, a member or a collaborator), bot, vouched, denounced or
# unvouched. Used by vouch-gate.yml (whose pull requests run CI by themselves) and
# vouch-label.yml (whose issues and pull requests are marked unverified), so both read the
# list the same way.
#
#   status.sh <login> <author_association> <user type> [list]
set -euo pipefail
login=$1 association=$2 type=$3 list=${4:-.github/VOUCHED.td}
case "$association" in
  OWNER | MEMBER | COLLABORATOR) echo member; exit ;;
esac
if [ "$type" = Bot ]; then echo bot; exit; fi
# One login per line, without @; "-login reason" denounces; "github:" may prefix a login.
status=$(awk -v who="${login,,}" '
  /^[[:space:]]*(#|$)/ { next }
  {
    handle = tolower($1); denounced = sub(/^-/, "", handle); sub(/^github:/, "", handle)
    if (handle == who) { print (denounced ? "denounced" : "vouched"); exit }
  }' "$list")
echo "${status:-unvouched}"
