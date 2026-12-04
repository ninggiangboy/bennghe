#!/bin/sh
# SPDX-License-Identifier: AGPL-3.0-only
#
# Runs before every start of the agent (systemd ExecStartPre). After a self-update the new binary
# gets exactly one start to prove itself; if the service is started again before it confirmed, the
# previous binary is put back. Deliberately does not depend on the agent binary, which may be the
# broken part.
#
#   preflight.sh [data directory]
set -eu

data="${1:-/var/lib/bennghe-agent}"
current="$data/bin/bennghe-agent"
previous="$data/bin/bennghe-agent.previous"

if [ -f "$data/update.pending" ]; then
  if [ -f "$data/update.started" ]; then
    if [ -f "$previous" ]; then
      echo "the new agent did not confirm itself; restoring the previous release" >&2
      mv -f "$previous" "$current"
      mv -f "$data/update.pending" "$data/update.failed"
    fi
    rm -f "$data/update.started"
  else
    : >"$data/update.started"
  fi
fi

if [ ! -f "$current" ] && [ -f "$previous" ]; then
  mv -f "$previous" "$current"
fi
