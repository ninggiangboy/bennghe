# Development

How to build, test and run Bennghe from a checkout.

## What you need

- Rust (stable; `rust-toolchain.toml` pins the channel and components)
- Node 26 and pnpm 12 for the web UI
- Docker, for a Postgres to test against
- `sqlx-cli`, `cargo-nextest` and `cargo-deny` (`brew install sqlx-cli cargo-nextest cargo-deny`,
  or `cargo install`)

## Database for development and tests

Every integration test creates its own database, so Postgres needs a high connection limit.
Use a fixed port so a stale container is easy to spot:

```sh
docker run -d --name bn-dev-pg -p 127.0.0.1:54329:5432 \
  -e POSTGRES_USER=bennghe -e POSTGRES_PASSWORD=bennghe -e POSTGRES_DB=bennghe \
  postgres:18 -c max_connections=600
```

The Makefile defaults `DATABASE_URL` to `postgres://bennghe:bennghe@127.0.0.1:54329/bennghe`.
Stop the container when you are done (`docker rm -f bn-dev-pg`).

## Everyday commands

| Command | What it does |
|---|---|
| `make test` | Applies migrations, then runs every Rust test (`cargo nextest`) and the web tests |
| `make lint` | `rustfmt`, `clippy -D warnings`, `cargo deny`, and the web lint and typecheck |
| `make gen` | Regenerates `api/openapi.yaml`, the web API types and the offline `sqlx` data |
| `make web` | Builds the web UI into `web/dist`, which the control plane embeds |
| `make build` | Release build of every binary, after the web UI |

The SQL queries are checked against the real schema at compile time. CI and anyone without a
database build with `SQLX_OFFLINE=true`, which reads the committed `.sqlx/` directory. After
changing a query or a migration, run `make gen` and commit the result.

## Code that only exists on Linux

The WireGuard, firewall, systemd and netlink paths are behind `#[cfg(target_os = "linux")]`, so a
macOS checkout does not compile them. `make lint` and `make test` on a Mac therefore say nothing
about that code — it can be broken in ways only CI sees. Two rules follow:

- Nothing under `cfg(target_os = "linux")` may need root to compile or test. Tests run as an
  unprivileged user in CI, where `bn-wg0` cannot be created and `iptables` is refused. Keep the
  decision logic testable through the engine boundary and leave privileged side effects to a lab
  run.
- Before pushing a change to one of those paths, check it the way CI does. The cheapest local
  approximation is a non-root Linux container sharing the checkout:

  ```sh
  docker run --rm -u "$(id -u):$(id -g)" -v "$PWD":/work -w /work \
    -e SQLX_OFFLINE=true -e CARGO_TARGET_DIR=/target -v bn-linux-target:/target \
    rust:1-bookworm bash -c "cargo clippy --workspace --all-targets -- -D warnings && cargo test -p bn-agent --lib"
  ```

## The access-control gate

Every API operation carries `x-permission` (`action`, `scope`, and `reauth` when it needs a recent
password check). `crates/cp/src/rbac/policy.rs` holds the matrix of actions, scopes and minimum
roles. The test `cargo nextest run -p bn-cp rbac::all_routes` fails when:

- a route has no `x-permission`, or names an action missing from the matrix;
- the declared scope differs from the matrix, or a `project`-scoped route lacks `{project_id}`;
- a matrix row has no route, or two routes share an action;
- the `reauth` flag and `REAUTH_ACTIONS` disagree;
- `api/openapi.yaml` no longer matches what the code generates.

When you add a route: write the handler with `#[utoipa::path(... extensions(("x-permission" = json!({...}))))]`,
register it in `crates/cp/src/api/mod.rs`, add its row to the matrix, and run `make gen`.
A project-scoped route must name its path parameter `project_id`; sensitive operations
(see `REAUTH_ACTIONS`) must set `"reauth": true`.

## Running the control plane locally

```sh
make web                                   # once, so the UI is embedded
export BN_DATABASE_URL=postgres://bennghe:bennghe@127.0.0.1:54329/bennghe
export BN_DATA_DIR=$(mktemp -d) BN_TLS_MODE=off BN_HTTP_ADDR=127.0.0.1:8080 BN_INSECURE_COOKIES=true
cargo run -p bn-cp -- init                 # creates master.key and signing.key in BN_DATA_DIR
cargo run -p bn-cp -- setup-token          # prints the one-time token for /setup
cargo run -p bn-cp -- serve
```

`BN_INSECURE_COOKIES` drops the `__Host-` cookie prefix and the `Secure` flag so cookies work over
plain HTTP; never set it in production. For UI work run `pnpm dev` in `web/`; it proxies `/api` to
`http://127.0.0.1:8080`.

A `master.key` belongs to the database it first touched. The control plane refuses to start with a
different key, so use a fresh database whenever you create a new data directory.

### Configuration

Settings come from environment variables, optionally from a TOML file named by `BN_CONFIG`;
environment wins. `BN_DATABASE_URL` is required. The others: `BN_DATA_DIR` (default
`/var/lib/bennghe`), `BN_TLS_MODE` (`acme` or `off`), `BN_PUBLIC_DOMAIN` (required for `acme`),
`BN_ACME_EMAIL`, `BN_ACME_DIRECTORY`, `BN_ACME_ROOT_CA` (for a private or test ACME server),
`BN_HTTP_ADDR`, `BN_HTTPS_ADDR`, `BN_TRUSTED_PROXIES` (CIDR list whose `X-Forwarded-For` is
believed), `BN_INSECURE_COOKIES`, `BN_AGENT_VERSION` (agent release matching this control
plane), `BN_AGENT_RELEASE_BASE` (directory of releases, for a mirror).

Agents need `BN_PUBLIC_DOMAIN` in every TLS mode: it is the host they dial and sign. Behind a
reverse proxy, set `BN_TRUSTED_PROXIES` too, or every node appears to connect from the
proxy's address (which also defeats address-change detection and shares one rate limit).

### Recovery commands

Run on the host that has the key files:

- `controlplane admin reset-2fa --user <email>` removes two-factor authentication from an account
  whose owner lost every device and recovery code. It is audited.
- `controlplane setup-token` prints a new one-time setup token while no owner exists.
- `controlplane admin new-epoch` must be run after restoring the database from a backup, before
  starting the control plane. Then confirm each cluster in the web interface.

## The agent

`crates/agent` builds `bennghe-agent`. `cargo nextest run --workspace` covers it, including
end-to-end tests in `crates/cp/tests/agents.rs` that run real agents against a real control
plane on a local port, with an in-memory Docker Engine.

The reconciler also has a test against a real Swarm. It creates and removes Swarm resources,
so run it only on a throwaway engine (CI does this):

```sh
docker swarm init
cargo nextest run -p bn-agent --test swarm --run-ignored only
```

To run an agent by hand against a local control plane, the control plane needs
`BN_PUBLIC_DOMAIN=127.0.0.1:8080` (the address agents dial). Plain `http://` is accepted only
for this machine; anything else must be `https://`, with `--ca-file` for a private CA.

```sh
cargo run -p bn-agent -- --data-dir /tmp/bn-agent enroll --cp http://127.0.0.1:8080 \
  --cp-key sha256:<fingerprint> --token <join token>
cargo run -p bn-agent -- --data-dir /tmp/bn-agent run
```

The web interface (Clusters, then "Show install command") prints the fingerprint and a token.

### Protocol changes

The messages live in `proto/bn/agent/v1/agent.proto`. Code is generated at build time without
`protoc`; CI runs `buf lint` and rejects breaking changes. The handshake and update messages
are frozen for good, because agents of any age must still be able to update.

### Releasing the agent

`.github/workflows/release-agent-dev.yml` builds `x86_64` and `aarch64` musl binaries, signs
them and publishes a pre-release, on a `v*-*` tag or by hand. It needs, once:

```sh
minisign -G -p bennghe.pub -s bennghe.key   # keep bennghe.key offline as well
```

Then set the repository variable `BN_MINISIGN_PUBKEY` (the base64 line of `bennghe.pub`) and
the secrets `BN_MINISIGN_SECRET_KEY` (the whole key file) and `BN_MINISIGN_PASSWORD`. The
public key is compiled into the agent: losing the secret key means no node can update itself
again without reinstalling.

## Testing TLS against a local ACME server

Pebble, the Let's Encrypt test server, accepts any name and validates nothing, which is enough to
exercise issuance, serving and reuse after a restart:

```sh
docker run -d --name bn-pebble -p 127.0.0.1:14000:14000 -p 127.0.0.1:15000:15000 \
  -e PEBBLE_VA_ALWAYS_VALID=1 ghcr.io/letsencrypt/pebble:latest
docker cp bn-pebble:/test/certs/pebble.minica.pem /tmp/pebble-minica.pem
BN_TLS_MODE=acme BN_PUBLIC_DOMAIN=cp.test BN_ACME_DIRECTORY=https://localhost:14000/dir \
  BN_ACME_ROOT_CA=/tmp/pebble-minica.pem BN_HTTP_ADDR=127.0.0.1:8080 BN_HTTPS_ADDR=127.0.0.1:8443 \
  cargo run -p bn-cp -- serve
```

## Installing on a server

`deploy/install-controlplane.sh --domain <name> --email <address>` builds the image, creates the
keys, prints the setup token and waits for HTTPS. See the script header. **Back up `master.key`
immediately**; without it every stored secret is unrecoverable.

## The lab

`test/lab/incus-up.sh` creates Ubuntu virtual machines with Docker and WireGuard on a Linux host
with Incus, for the phases that need real kernels. `test/lab/incus-down.sh` removes them.
`test/spike/` holds the throwaway agent memory measurement from phase 1; its result is in
`plans/reports/spike-agent-memory-261126.md`.

A cluster needs at least two of those machines to test the mesh. The measured checks are:

- a three-node cluster across two providers: `wg show` on each node lists the others, and
  `docker node ls` shows three managers;
- `bennghe-agent wg-up` after `systemctl disable --now docker` and a reboot, with the control plane
  stopped: the interface comes back from `/var/lib/bennghe-agent/wg/` and Docker starts after it;
- 50 MB through `bn-system` and through a network created by `docker stack deploy`, which is what
  shows that `default-network-opts` applies to overlays (the plan's one unverified point here);
- a new node receives no task until its `bn.ready` label appears.

## Notes

- TypeScript is pinned to 5.9: `openapi-typescript` uses the TypeScript JavaScript API, which
  TypeScript 7 does not provide. Move to 7 when the generator supports it.
- `cargo deny` ignores two advisories, each with its reason in `deny.toml`: RUSTSEC-2026-0543
  (`chrono` is unmaintained, and `sqlx`/`graphile_worker` need it) and RUSTSEC-2026-0620 (an
  AVX-512 bug in `curve25519-dalek`, reachable only from a nightly build with that backend; our
  releases are stable musl builds).
- `wireguard-control` is LGPL-2.1-or-later, so `deny.toml` allows that licence for it.
