-- Cluster networking: WireGuard mesh, Swarm roles, node readiness and the safe-removal state.

alter table clusters
    -- One /24 out of 10.77.0.0/16. Allocated when the cluster is created.
    add column wg_subnet cidr,
    add column wg_mtu int  not null default 1420 check (wg_mtu between 576 and 1420),
    add column wg_port int not null default 51820 check (wg_port between 1 and 65535),
    add column swarm_id text,
    add column swarm_manager_addr text,
    -- Join tokens are read from the Swarm by the leader's agent and stored encrypted.
    add column swarm_token_key_id text,
    add column swarm_worker_token bytea,
    add column swarm_manager_token bytea;

create unique index clusters_wg_subnet_idx on clusters (wg_subnet) where wg_subnet is not null;

alter table nodes
    -- Address in the cluster's WireGuard subnet, allocated by the control plane.
    add column wg_address inet,
    add column wg_public_key bytea,
    -- Set to override the endpoint published to peers; otherwise public_ip and the cluster port.
    add column wg_endpoint text,
    -- Set by the agent once WireGuard and the firewall are in place; gates `bn.ready`.
    add column ready boolean not null default false,
    add column ingress boolean not null default false,
    add column build boolean   not null default false,
    add column availability text not null default 'active' check (availability in ('active', 'drain')),
    -- Swarm as the node last reported it.
    add column swarm_active boolean not null default false,
    add column drained boolean not null default false,
    add column wg_public_key_ready boolean not null default false,
    -- Set when the node has left the Swarm; the row stays for its history.
    add column removed_at timestamptz,
    -- Why the node is not ready, one line per unmet condition.
    add column not_ready text[] not null default '{}';

create unique index nodes_wg_address_idx on nodes (cluster_id, wg_address) where wg_address is not null;

alter table nodes drop constraint nodes_status_check;
alter table nodes add constraint nodes_status_check check (status in ('online', 'offline', 'removing', 'revoked'));

-- Removals in progress. Each step is advanced by the monitor; the row disappears when done.
create table node_removals (
    node_id        uuid primary key references nodes (id) on delete cascade,
    cluster_id     uuid        not null references clusters (id) on delete cascade,
    step           text        not null check (step in ('drain', 'demote', 'leave', 'forget')),
    drain_deadline timestamptz,
    started_by     uuid references users (id) on delete set null,
    started_at     timestamptz not null default now(),
    error          text
);
create index node_removals_cluster_idx on node_removals (cluster_id);
