// SPDX-License-Identifier: AGPL-3.0-only
import { useMutation, useQuery, useQueryClient, useSuspenseQuery } from "@tanstack/react-query";
import { Link, useNavigate, useParams } from "@tanstack/react-router";
import { useState } from "react";
import { clusterQuery, nodesQuery, type Cluster, type Node } from "@/api/clusters";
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
      <section className="grid gap-3">
        <h2 className="text-base font-semibold">Nodes</h2>
        {nodes.error ? <Alert>{errorMessage(nodes.error)}</Alert> : null}
        {nodes.data?.length === 0 ? <p className="text-sm text-muted-foreground">No nodes yet. Add a server below.</p> : null}
        <ul className="grid gap-3">
          {nodes.data?.map((n) => (
            <li key={n.id}>
              <NodeRow clusterId={clusterId} node={n} />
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
  if (node.status !== "online") return { tone: "bad", label: "Offline" };
  if (node.outdated) return { tone: "warning", label: "Online, agent outdated" };
  if (node.disk_high) return { tone: "warning", label: "Online, disk nearly full" };
  return { tone: "good", label: "Online" };
}

function NodeRow({ clusterId, node }: { clusterId: string; node: Node }) {
  const status = nodeStatus(node);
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
        <Item label="Agent" value={node.agent_version || "not seen"} />
        {node.cpu_percent != null ? <Item label="CPU" value={formatPercent(node.cpu_percent)} /> : null}
        {node.memory_used_bytes != null ? <Item label="Memory" value={`${formatBytes(node.memory_used_bytes)} of ${formatBytes(node.memory_bytes)}`} /> : null}
        {node.disk_used_bytes != null && node.disk_total_bytes != null ? (
          <Item label="Disk" value={formatPercent(share(node.disk_used_bytes, node.disk_total_bytes))} />
        ) : null}
        {node.status !== "online" ? <Item label="Last seen" value={formatAge(node.last_seen_at)} /> : null}
      </dl>
    </Card>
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
