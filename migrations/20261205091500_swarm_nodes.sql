-- The Swarm node list as the leader's agent reports it. A snapshot, replaced on every report.
create table swarm_nodes (
    cluster_id     uuid        not null references clusters (id) on delete cascade,
    swarm_node_id  text        not null,
    hostname       text        not null default '',
    address        text        not null default '',
    role           text        not null default 'worker' check (role in ('manager', 'worker')),
    availability   text        not null default 'active',
    state          text        not null default 'unknown',
    tasks_running  int         not null default 0,
    leader         boolean     not null default false,
    updated_at     timestamptz not null default now(),
    primary key (cluster_id, swarm_node_id)
);
