---
title: "Phase 3: cluster networking implemented, lab verification open"
date: 2026-12-05
summary: "WireGuard mesh, fail-closed firewall, Swarm membership and safe node removal built and green locally; the three-VM lab and a two-provider cluster are still needed to close the phase."
---

# Phase 3: cluster networking implemented, lab verification open

## What happened

Implemented phase 3 of `plans/261126-0445-self-hosted-paas-v1` on `feat/phase-3-cluster-networking`, in ten commits from the protocol and schema up to the web controls. A node now gets a `/24` address when it enrols, receives a peer list and firewall rules in signed desired state, brings up `bn-wg0`, and joins or initialises a Swarm; the leader recreates `ingress` at the cluster MTU, creates `bn-system`, labels Swarm nodes and reports the join tokens. Removal is a resumable drain → demote → leave → forget state machine.

## What went wrong and how it showed up

- `sqlx` needs the `ipnetwork` feature for `inet`/`cidr`, and my first migration used both. Switching the overlay columns to `text` avoided a dependency the rest of the code does not need.
- The first "who initialises" rule used the smallest random UUID, which is unstable across environments. Ordering by allocated address fixed it and is also the real join order.
- Manager endpoints were built on the WireGuard port instead of Swarm's 2377: both are "the port on the node", and only a test that read the actual desired state caught it.
- The agent treated any networking error as "the release did not prove itself", so the self-update test timed out on a developer machine where there is no kernel WireGuard. Only file application counts for that confirmation now.
- `curve25519-dalek` came in through `x25519-dalek` with an AVX-512 advisory that no published version fixes; it is ignored with the reasoning written in `deny.toml`. `wireguard-control` is LGPL-2.1-or-later and needed a licence entry.

## Decisions

- Overlay addresses live in `text` columns, validated by the control plane, rather than `inet`.
- Join tokens travel as an acknowledged `swarm.join_tokens` event; the typed message stays in the protocol but is ignored so only one storage path exists.
- Membership is decided in `swarmctl` and carried out by the agent; the control plane still never touches a Docker socket.
- Removal preflight blocks on running tasks, an ingress node or the build node, and the API requires the node name to be typed before anything destructive starts.

## Follow-up after the merge

Merged to `main` as PR #6 (`40e79bd`). CI found five defects the macOS checkout cannot see,
because the whole mesh, firewall and Swarm path is `#[cfg(target_os = "linux")]`: three compile
errors and two unit tests that created a real `bn-wg0` and installed real iptables rules, which an
unprivileged runner cannot do. Fixed in `ba39988` and `b18abaa`; the tests now assert
cache-before-apply and the no-token refusal through the fake engine, so they run everywhere.
`docs/development.md` gained a section on checking Linux-only code in a non-root container before
pushing, so the next person does not repeat this.

## Next steps

- Run the three-VM Incus lab and a cluster across two providers: mesh reachability, reboot with the control plane down, the 50 MB MTU check through `bn-system` and a stack overlay, and the readiness gate.
- Then phase 4: Traefik from the agent-generated file provider, the certificate manager, domain ownership and Cloudflare DNS.

> Historical work record — not durable authority. Prefer docs/specs/ADRs for current decisions.
