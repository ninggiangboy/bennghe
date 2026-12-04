-- Clusters, their nodes and everything the agent transport needs to remember.

create table clusters (
    id                   uuid primary key default gen_random_uuid(),
    name                 text        not null unique,
    -- The node the control plane regards as Swarm leader. Set from heartbeats of manager nodes.
    leader_node_id       uuid,
    agent_target_version text,
    agent_rollout_state  text        not null default 'idle'
        check (agent_rollout_state in ('idle', 'running', 'failed')),
    agent_rollout_error  text,
    created_by           uuid references users (id) on delete set null,
    created_at           timestamptz not null default now()
);

create table nodes (
    id                 uuid primary key default gen_random_uuid(),
    cluster_id         uuid        not null references clusters (id) on delete cascade,
    name               text        not null,
    public_key         bytea       not null unique,
    status             text        not null default 'offline'
        check (status in ('online', 'offline', 'revoked')),
    -- Assigned by the control plane (phase 3 promotes and demotes). Managers receive cluster state.
    swarm_role         text        not null default 'worker' check (swarm_role in ('manager', 'worker')),
    agent_version      text        not null default '',
    protocol_major     int         not null default 0,
    hostname           text        not null default '',
    os                 text        not null default '',
    arch               text        not null default '',
    kernel             text        not null default '',
    docker_version     text        not null default '',
    docker_api_version text        not null default '',
    cpus               int         not null default 0,
    memory_bytes       bigint      not null default 0,
    -- Address the node connects from. A change is held until an admin confirms it.
    public_ip          text,
    pending_public_ip  text,
    -- Control plane epoch an admin has accepted for this node.
    adopted_epoch      uuid        not null,
    reported_epoch     uuid,
    reported_revision  bigint      not null default 0,
    holding            boolean     not null default false,
    -- The node reported a newer revision than this database knows, which means it was rewound.
    ahead              boolean     not null default false,
    desired_revision   bigint      not null default 0,
    desired_hash       bytea,
    disk_high          boolean     not null default false,
    last_seen_at       timestamptz,
    enrolled_at        timestamptz not null default now(),
    revoked_at         timestamptz
);
create index nodes_cluster_idx on nodes (cluster_id);

alter table clusters
    add constraint clusters_leader_fk foreign key (leader_node_id) references nodes (id) on delete set null;

-- One-time tokens that let a new node join one cluster. Only the hash is stored.
create table join_tokens (
    id         uuid primary key default gen_random_uuid(),
    cluster_id uuid        not null references clusters (id) on delete cascade,
    token_hash bytea       not null unique,
    created_by uuid references users (id) on delete set null,
    created_at timestamptz not null default now(),
    expires_at timestamptz not null,
    used_at    timestamptz,
    node_id    uuid references nodes (id) on delete set null
);

-- Raw samples for the 24-hour charts. Older rows are deleted; there are no rollups.
create table node_metrics (
    node_id                uuid             not null references nodes (id) on delete cascade,
    at                     timestamptz      not null,
    cpu_percent            double precision not null,
    memory_used_bytes      bigint           not null,
    memory_total_bytes     bigint           not null,
    disk_used_bytes        bigint           not null,
    disk_total_bytes       bigint           not null,
    load1                  double precision not null,
    agent_rss_bytes        bigint           not null,
    containers_running     int              not null,
    containers_cpu_percent double precision not null,
    containers_memory_bytes bigint          not null,
    primary key (node_id, at)
);
create index node_metrics_at_idx on node_metrics (at);

-- Items the agents delivered from their outbox. The id makes redelivery harmless.
create table agent_events (
    item_id     uuid primary key,
    node_id     uuid        not null references nodes (id) on delete cascade,
    kind        text        not null,
    occurred_at timestamptz not null,
    data        jsonb       not null default '{}'::jsonb,
    received_at timestamptz not null default now()
);
create index agent_events_received_idx on agent_events (received_at);

-- Work the control plane asks one node to do and whose result the node reports.
create table node_jobs (
    id            uuid primary key default gen_random_uuid(),
    cluster_id    uuid        not null references clusters (id) on delete cascade,
    node_id       uuid        not null references nodes (id) on delete cascade,
    kind          text        not null,
    status        text        not null default 'queued'
        check (status in ('queued', 'sent', 'succeeded', 'failed')),
    args          jsonb       not null default '{}'::jsonb,
    exit_code     int,
    message       text,
    created_at    timestamptz not null default now(),
    sent_at       timestamptz,
    finished_at   timestamptz
);
create index node_jobs_node_idx on node_jobs (node_id, status);
create index node_jobs_cluster_idx on node_jobs (cluster_id, kind, status);

create table node_job_logs (
    item_id     uuid primary key,
    job_id      uuid        not null references node_jobs (id) on delete cascade,
    data        bytea       not null,
    truncated   boolean     not null default false,
    received_at timestamptz not null default now()
);
create index node_job_logs_job_idx on node_job_logs (job_id, received_at);
