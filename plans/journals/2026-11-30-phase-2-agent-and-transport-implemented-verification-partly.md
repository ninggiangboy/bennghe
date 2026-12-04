---
title: "Phase 2: agent and transport implemented, verification partly open"
date: 2026-11-30
summary: "Rust node agent, mutual-auth WebSocket transport and signed self-update built; idle RSS about 2-3 MB on aarch64; x86_64 and 512 MB VM unmeasured."
---

# Phase 2: agent and transport implemented, verification partly open

## What happened
Implemented phase 2 of `plans/261126-0445-self-hosted-paas-v1` on `feat/phase-2-agent-transport` (not committed): agent protocol, control plane gateway, enrolment, signed desired state, two-level reconciler, capped outbox, metrics, minisign self-update, install script, release workflow and cluster/node pages. Evidence: `plans/reports/verification-261130-1719-phase-2-agent-transport.md`.

## What went wrong and how it showed up
- Every local build was green while the container image could not compile: queries were checked against the live database and `.sqlx/` had never been regenerated. Only the image build showed it. Run `make gen` after adding queries, and verify with `SQLX_OFFLINE=true`.
- `docker build ... | tail` reported exit 0 for a failed build. Keep the real exit status.
- The control plane marked an update succeeded on reconnect, before the new binary had confirmed itself. A lab job with an empty message gave it away.
- A rollout job left `queued` for a vanished node never timed out.
- The update test started failing because the host disk passed 95% and the agent correctly refused the job. Environment thresholds need to be options in tests.

## Decisions
- Added `controlplane admin new-epoch`; nothing else changed the epoch after a restore.
- Source address changes wait for confirmation on every node until the ingress label exists (phase 3).
- The control plane accepts at most 1 MB frames from agents, since they are buffered before authentication.

## Next steps
- Measure agent RSS on `x86_64` and a 512 MB VM; decide a peak RSS limit.
- Create the minisign release key and repository settings, then run the release workflow and the new CI jobs.
- Independent code review before merge.

> Historical work record — not durable authority. Prefer docs/specs/ADRs for current decisions.
