// SPDX-License-Identifier: AGPL-3.0-only
import { useMutation, useQuery, useQueryClient, useSuspenseQuery } from "@tanstack/react-query";
import { Link, useNavigate, useParams } from "@tanstack/react-router";
import { useState } from "react";
import {
  clusterQuery,
  nodesQuery,
  removalPreflightQuery,
  swarmNodesQuery,
  type Cluster,
  type Node,
} from "@/api/clusters";
import { api, errorMessage, unwrap } from "@/api/client";
import { sessionQuery } from "@/api/session";
import { useReauth } from "@/components/reauth";
import { Button } from "@/components/ui/button";
import { Card, CardDescription, CardTitle } from "@/components/ui/card";
import { Alert, Field, Input } from "@/components/ui/form";
import { Status } from "@/components/ui/status";
import { formatAge, formatBytes, formatPercent, share } from "@/lib/format";

export function ClusterPage() {
  const { clusterId } = useParams({ from: "/app/clusters/$clusterId" });
  const { data: session } = useSuspenseQuery(sessionQuery);
  const { data: cluster } = useSuspenseQuery(clusterQuery(clusterId));
  const nodes = useQuery(nodesQuery(clusterId));
  // Cluster-scoped roles are managed from the team screens; the server decides in any case.
  const canManage = session?.global_role === "owner" || session?.global_role === "admin";

  return (
    <div className="grid grid-cols-[minmax(0,1fr)] gap-6">
      <div>
        <Link to="/clusters" className="text-sm text-muted-foreground hover:text-foreground">Clusters</Link>
        <h1 className="text-xl font-semibold">{cluster.name}</h1>
      </div>
      <Banners cluster={cluster} nodes={nodes.data ?? []} canManage={canManage} />
      <SwarmOverview clusterId={clusterId} canManage={canManage} />
      <section className="grid gap-3">
        <h2 className="text-base font-semibold">Nodes</h2>
        {nodes.error ? <Alert>{errorMessage(nodes.error)}</Alert> : null}
        {nodes.data?.length === 0 ? <p className="text-sm text-muted-foreground">No nodes yet. Add a server below.</p> : null}
        <ul className="grid gap-3">
          {nodes.data?.map((n) => (
            <li key={n.id}>
              <NodeRow clusterId={clusterId} node={n} canManage={canManage} />
            </li>
          ))}
        </ul>
      </section>
      {canManage ? (
        <>
          <AddNode clusterId={clusterId} />
          <AgentUpdate cluster={cluster} />
          <DeleteCluster cluster={cluster} />
        </>
      ) : null}
    </div>
  );
}

export function nodeStatus(node: Node): { tone: "good" | "warning" | "bad" | "off"; label: string } {
  if (node.status === "revoked") return { tone: "off", label: "Revoked" };
  if (node.status === "removing") return { tone: "warning", label: "Removing" };
  if (node.status !== "online") return { tone: "bad", label: "Offline" };
  if (node.not_ready?.length) return { tone: "warning", label: "Online, not ready" };
  if (node.outdated) return { tone: "warning", label: "Online, agent outdated" };
  if (node.disk_high) return { tone: "warning", label: "Online, disk nearly full" };
  return { tone: "good", label: "Online" };
}

/** The Swarm's own node list, including drain progress, as the leader's agent reports it. */
function SwarmOverview({ clusterId, canManage }: { clusterId: string; canManage: boolean }) {
  const swarm = useQuery(swarmNodesQuery(clusterId));
  if (!swarm.data?.length) return null;
  const managers = swarm.data.filter((n) => n.role === "manager").length;
  const evenManagers = managers > 0 && managers % 2 === 0;
  return (
    <section className="grid gap-3">
      <div>
        <h2 className="text-base font-semibold">Swarm</h2>
        <p className="mt-1 text-sm text-muted-foreground">
          {managers} manager{managers === 1 ? "" : "s"}, {swarm.data.length - managers} worker
          {swarm.data.length - managers === 1 ? "" : "s"}.
        </p>
      </div>
      {evenManagers ? (
        <Alert tone="info">
          An even number of managers gives no extra fault tolerance; with two managers losing one leaves no quorum. Consider three.
        </Alert>
      ) : null}
      <ul className="grid gap-2">
        {swarm.data.map((sn) => (
          <li key={sn.swarm_node_id}>
            <Card className="py-3">
              <div className="flex flex-wrap items-center justify-between gap-2">
                <span className="font-medium">{sn.hostname || sn.address || sn.swarm_node_id.slice(0, 12)}</span>
                <span className="text-sm text-muted-foreground">
                  {sn.leader ? "leader, " : ""}
                  {sn.role}
                  {sn.availability === "drain" ? ", draining" : ""}
                  {sn.state !== "ready" ? `, ${sn.state}` : ""}
                </span>
              </div>
              {sn.tasks_running > 0 || sn.availability === "drain" ? (
                <p className="mt-1 text-sm text-muted-foreground">
                  {sn.tasks_running} task{sn.tasks_running === 1 ? "" : "s"} running
                  {sn.availability === "drain" && sn.tasks_running > 0 ? " — waiting for them to move" : ""}
                </p>
              ) : null}
            </Card>
          </li>
        ))}
      </ul>
      {canManage ? <Mtu clusterId={clusterId} /> : null}
    </section>
  );
}

function Mtu({ clusterId }: { clusterId: string }) {
  const [mtu, setMtu] = useState("1420");
  const set = useClusterAction(clusterId, async () =>
    unwrap(
      await api.POST("/api/v1/clusters/{cluster_id}/mtu", {
        params: { path: { cluster_id: clusterId } },
        body: { mtu: Number(mtu) },
      }),
    ),
  );
  return (
    <Card>
      <form
        className="grid gap-4"
        onSubmit={(e) => {
          e.preventDefault();
          set.mutate();
        }}
      >
        <div>
          <CardTitle>Overlay MTU</CardTitle>
          <CardDescription>
            Lower it when a provider's path is smaller than 1420. Every overlay network has to be recreated, so a change briefly interrupts them.
          </CardDescription>
        </div>
        <Field label="MTU" htmlFor="cluster-mtu">
          <Input id="cluster-mtu" value={mtu} onChange={(e) => setMtu(e.target.value)} inputMode="numeric" />
        </Field>
        {set.error ? <Alert>{errorMessage(set.error)}</Alert> : null}
        <div>
          <Button type="submit" variant="outline" disabled={set.isPending}>Change MTU</Button>
        </div>
      </form>
    </Card>
  );
}

function NodeRow({ clusterId, node, canManage }: { clusterId: string; node: Node; canManage: boolean }) {
  const status = nodeStatus(node);
  const [open, setOpen] = useState(false);
  return (
    <Card className="py-4">
      <div className="flex flex-wrap items-center justify-between gap-2">
        <Link to="/clusters/$clusterId/nodes/$nodeId" params={{ clusterId, nodeId: node.id }} className="font-medium hover:underline">
          {node.name}
        </Link>
        <Status tone={status.tone}>{status.label}</Status>
      </div>
      <dl className="mt-2 flex flex-wrap gap-x-5 gap-y-1 text-sm text-muted-foreground">
        <Item label="Role" value={node.is_leader ? "leader" : node.swarm_role} />
        <Item label="Mesh" value={node.wg_address ?? "no address"} />
        <Item label="Agent" value={node.agent_version || "not seen"} />
        {node.cpu_percent != null ? <Item label="CPU" value={formatPercent(node.cpu_percent)} /> : null}
        {node.memory_used_bytes != null ? <Item label="Memory" value={`${formatBytes(node.memory_used_bytes)} of ${formatBytes(node.memory_bytes)}`} /> : null}
        {node.disk_used_bytes != null && node.disk_total_bytes != null ? (
          <Item label="Disk" value={formatPercent(share(node.disk_used_bytes, node.disk_total_bytes))} />
        ) : null}
        {node.status !== "online" ? <Item label="Last seen" value={formatAge(node.last_seen_at)} /> : null}
      </dl>
      {node.not_ready?.length ? (
        <p className="mt-2 text-sm text-muted-foreground">Not ready: {node.not_ready.join("; ")}.</p>
      ) : null}
      {node.availability === "drain" ? <p className="mt-2 text-sm text-muted-foreground">Draining: new tasks are not scheduled here.</p> : null}
      {canManage && node.status !== "revoked" ? (
        <div className="mt-3">
          <Button variant="outline" size="sm" onClick={() => setOpen((v) => !v)}>
            {open ? "Hide controls" : "Manage"}
          </Button>
          {open ? <NodeControls clusterId={clusterId} node={node} /> : null}
        </div>
      ) : null}
    </Card>
  );
}

function NodeControls({ clusterId, node }: { clusterId: string; node: Node }) {
  const withReauth = useReauth();
  const queryClient = useQueryClient();
  const [typed, setTyped] = useState("");
  const refresh = () => queryClient.invalidateQueries({ queryKey: ["clusters", clusterId] });

  const role = useMutation({
    mutationFn: async (role: "manager" | "worker") =>
      unwrap(await api.POST("/api/v1/clusters/{cluster_id}/nodes/{node_id}/role", { params: { path: { cluster_id: clusterId, node_id: node.id } }, body: { role } })),
    onSettled: refresh,
  });
  const labels = useMutation({
    mutationFn: async (patch: { ingress?: boolean; build?: boolean }) =>
      unwrap(
        await api.POST("/api/v1/clusters/{cluster_id}/nodes/{node_id}/labels", {
          params: { path: { cluster_id: clusterId, node_id: node.id } },
          body: patch,
        }),
      ),
    onSettled: refresh,
  });
  const drain = useMutation({
    mutationFn: async (drain: boolean) =>
      unwrap(
        await api.POST("/api/v1/clusters/{cluster_id}/nodes/{node_id}/drain", {
          params: { path: { cluster_id: clusterId, node_id: node.id } },
          body: { drain },
        }),
      ),
    onSettled: refresh,
  });
  const remove = useMutation({
    mutationFn: async () =>
      withReauth(async () =>
        unwrap(
          await api.DELETE("/api/v1/clusters/{cluster_id}/nodes/{node_id}", {
            params: { path: { cluster_id: clusterId, node_id: node.id } },
            body: { confirmation: typed },
          }),
        ),
      ),
    onSuccess: refresh,
    onSettled: refresh,
  });
  const preflight = useQuery({ ...removalPreflightQuery(clusterId, node.id), enabled: false });
  const error = role.error ?? labels.error ?? drain.error ?? remove.error;

  return (
    <div className="mt-3 grid gap-3 border-t border-border pt-3">
      <div className="flex flex-wrap gap-2">
        <Button size="sm" variant="outline" onClick={() => role.mutate(node.swarm_role === "manager" ? "worker" : "manager")} disabled={role.isPending}>
          Make {node.swarm_role === "manager" ? "worker" : "manager"}
        </Button>
        <Button size="sm" variant="outline" onClick={() => drain.mutate(node.availability !== "drain")} disabled={drain.isPending}>
          {node.availability === "drain" ? "Resume scheduling" : "Drain"}
        </Button>
        <Button size="sm" variant="outline" onClick={() => labels.mutate({ ingress: !node.ingress })} disabled={labels.isPending}>
          {node.ingress ? "Not an ingress" : "Make ingress"}
        </Button>
        <Button size="sm" variant="outline" onClick={() => labels.mutate({ build: !node.build })} disabled={labels.isPending}>
          {node.build ? "Not a build node" : "Make build node"}
        </Button>
      </div>
      {error ? <Alert>{errorMessage(error)}</Alert> : null}
      <form
        className="grid gap-2"
        onSubmit={(e) => {
          e.preventDefault();
          remove.mutate();
        }}
      >
        <p className="text-sm text-muted-foreground">
          Removing drains the node, demotes it and takes it out of the Swarm. Type its name to confirm that data on it may be lost.
        </p>
        <div className="flex flex-wrap items-end gap-2">
          <Field label={`Type ${node.name}`} htmlFor={`remove-${node.id}`}>
            <Input id={`remove-${node.id}`} value={typed} onChange={(e) => setTyped(e.target.value)} autoComplete="off" />
          </Field>
          <Button type="submit" variant="outline" onClick={() => void preflight.refetch()} disabled={remove.isPending || typed !== node.name}>
            {node.status === "removing" ? "Restart removal" : "Remove node"}
          </Button>
        </div>
        {preflight.data?.blocked ? (
          <Alert>{preflight.data.reasons.join("; ")}. Back up or move that data before removing this node.</Alert>
        ) : null}
      </form>
    </div>
  );
}

function Item({ label, value }: { label: string; value: string }) {
  return (
    <div className="flex gap-1.5">
      <dt>{label}</dt>
      <dd className="text-foreground tabular-nums">{value}</dd>
    </div>
  );
}

function useClusterAction(clusterId: string, action: () => Promise<unknown>) {
  const queryClient = useQueryClient();
  return useMutation({
    mutationFn: action,
    onSettled: () => queryClient.invalidateQueries({ queryKey: ["clusters", clusterId] }),
  });
}

function Banners({ cluster, nodes, canManage }: { cluster: Cluster; nodes: Node[]; canManage: boolean }) {
  const confirm = useClusterAction(cluster.id, async () =>
    unwrap(await api.POST("/api/v1/clusters/{cluster_id}/confirm-epoch", { params: { path: { cluster_id: cluster.id } } })),
  );
  const moved = nodes.filter((n) => n.pending_public_ip && n.status !== "revoked");
  const ahead = nodes.filter((n) => n.ahead && n.status !== "revoked");
  if (!cluster.pending_adoption && moved.length === 0 && ahead.length === 0) return null;
  return (
    <div className="grid gap-3">
      {cluster.pending_adoption ? (
        <Card className="border-warning">
          <CardTitle>The control plane was restored from a backup</CardTitle>
          <CardDescription>
            Agents are holding: they apply changes but remove nothing, because this database may be older than your servers. Check the nodes and
            services listed here, then confirm.
          </CardDescription>
          {canManage ? (
            <Button className="mt-4" onClick={() => confirm.mutate()} disabled={confirm.isPending}>Confirm restored state</Button>
          ) : null}
          {confirm.error ? <div className="mt-3"><Alert>{errorMessage(confirm.error)}</Alert></div> : null}
        </Card>
      ) : null}
      {ahead.length > 0 ? (
        <Alert>
          {ahead.map((n) => n.name).join(", ")} applied a newer state than this database knows. If you restored a backup, run{" "}
          <code>controlplane admin new-epoch</code> on the control plane host and restart it.
        </Alert>
      ) : null}
      {moved.map((n) => (
        <AddressChange key={n.id} clusterId={cluster.id} node={n} canManage={canManage} />
      ))}
    </div>
  );
}

function AddressChange({ clusterId, node, canManage }: { clusterId: string; node: Node; canManage: boolean }) {
  const confirm = useClusterAction(clusterId, async () =>
    unwrap(
      await api.POST("/api/v1/clusters/{cluster_id}/nodes/{node_id}/confirm-ip", { params: { path: { cluster_id: clusterId, node_id: node.id } } }),
    ),
  );
  return (
    <Card className="border-warning">
      <CardTitle>{node.name} connects from a new address</CardTitle>
      <CardDescription>
        It was {node.public_ip ?? "unknown"} and is now {node.pending_public_ip}. Nothing is repointed until you confirm. If you did not move this
        server, revoke it instead.
      </CardDescription>
      {canManage ? <Button className="mt-4" onClick={() => confirm.mutate()} disabled={confirm.isPending}>Accept new address</Button> : null}
      {confirm.error ? <div className="mt-3"><Alert>{errorMessage(confirm.error)}</Alert></div> : null}
    </Card>
  );
}

function AddNode({ clusterId }: { clusterId: string }) {
  const [copied, setCopied] = useState(false);
  const create = useMutation({
    mutationFn: async () =>
      unwrap(await api.POST("/api/v1/clusters/{cluster_id}/join-tokens", { params: { path: { cluster_id: clusterId } } })),
    onMutate: () => setCopied(false),
  });
  return (
    <Card>
      <CardTitle>Add a node</CardTitle>
      <CardDescription>Creates a command that installs the agent on a new server. It works once and expires after one hour.</CardDescription>
      {create.data ? (
        <div className="mt-4 grid gap-3">
          <p className="text-sm">Run this as root on the server:</p>
          <pre className="overflow-x-auto rounded-md border border-border bg-muted p-3 text-xs whitespace-pre-wrap break-all">{create.data.command}</pre>
          <div className="flex items-center gap-3">
            <Button
              variant="outline"
              size="sm"
              onClick={() => void navigator.clipboard.writeText(create.data.command).then(() => setCopied(true))}
            >
              {copied ? "Copied" : "Copy command"}
            </Button>
            <span className="text-xs text-muted-foreground">Expires at {new Date(create.data.expires_at).toLocaleTimeString()}.</span>
          </div>
        </div>
      ) : null}
      {create.error ? <div className="mt-3"><Alert>{errorMessage(create.error)}</Alert></div> : null}
      <Button className="mt-4" onClick={() => create.mutate()} disabled={create.isPending}>
        {create.data ? "New command" : "Show install command"}
      </Button>
    </Card>
  );
}

function AgentUpdate({ cluster }: { cluster: Cluster }) {
  const [version, setVersion] = useState("");
  const start = useClusterAction(cluster.id, async () =>
    unwrap(
      await api.POST("/api/v1/clusters/{cluster_id}/agent-update", {
        params: { path: { cluster_id: cluster.id } },
        body: { version: version.trim() || null },
      }),
    ),
  );
  const running = cluster.agent_rollout_state === "running";
  return (
    <Card>
      <form
        className="grid gap-4"
        onSubmit={(e) => {
          e.preventDefault();
          start.mutate();
        }}
      >
        <div>
          <CardTitle>Update agents</CardTitle>
          <CardDescription>One node at a time, the leader last. The first failure stops the update.</CardDescription>
        </div>
        {running ? <Alert tone="info">Updating to {cluster.agent_target_version}.</Alert> : null}
        {cluster.agent_rollout_state === "failed" ? (
          <Alert>The update to {cluster.agent_target_version} stopped: {cluster.agent_rollout_error}</Alert>
        ) : null}
        <Field label="Version" htmlFor="agent-version" hint="Leave empty for the release that matches this control plane.">
          <Input id="agent-version" value={version} onChange={(e) => setVersion(e.target.value)} placeholder="1.2.3" />
        </Field>
        {start.error ? <Alert>{errorMessage(start.error)}</Alert> : null}
        <div>
          <Button type="submit" variant="outline" disabled={running || start.isPending}>Start update</Button>
        </div>
      </form>
    </Card>
  );
}

function DeleteCluster({ cluster }: { cluster: Cluster }) {
  const withReauth = useReauth();
  const navigate = useNavigate();
  const queryClient = useQueryClient();
  const [typed, setTyped] = useState("");
  const remove = useMutation({
    mutationFn: () =>
      withReauth(async () => unwrap(await api.DELETE("/api/v1/clusters/{cluster_id}", { params: { path: { cluster_id: cluster.id } } }))),
    onSuccess: async () => {
      await navigate({ to: "/clusters" });
      queryClient.removeQueries({ queryKey: ["clusters", cluster.id] });
      await queryClient.invalidateQueries({ queryKey: ["clusters"] });
    },
  });
  return (
    <Card>
      <form
        className="grid gap-4"
        onSubmit={(e) => {
          e.preventDefault();
          remove.mutate();
        }}
      >
        <div>
          <CardTitle>Delete cluster</CardTitle>
          <CardDescription>Its nodes can no longer connect. What runs on the servers is left as it is.</CardDescription>
        </div>
        <Field label={`Type ${cluster.name} to confirm`} htmlFor="delete-cluster">
          <Input id="delete-cluster" value={typed} onChange={(e) => setTyped(e.target.value)} autoComplete="off" />
        </Field>
        {remove.error ? <Alert>{errorMessage(remove.error)}</Alert> : null}
        <div>
          <Button type="submit" variant="destructive" disabled={typed !== cluster.name || remove.isPending}>Delete cluster</Button>
        </div>
      </form>
    </Card>
  );
}
