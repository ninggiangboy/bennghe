// SPDX-License-Identifier: AGPL-3.0-only
import { useMutation, useQuery, useQueryClient, useSuspenseQuery } from "@tanstack/react-query";
import { Link, useParams } from "@tanstack/react-router";
import { useState } from "react";
import { nodeMetricsQuery, nodeQuery, type MetricPoint, type Node } from "@/api/clusters";
import { api, errorMessage, unwrap } from "@/api/client";
import { sessionQuery } from "@/api/session";
import { MetricChart } from "@/components/metric-chart";
import { Button } from "@/components/ui/button";
import { Card, CardDescription, CardTitle } from "@/components/ui/card";
import { Alert, Field, Input } from "@/components/ui/form";
import { Status } from "@/components/ui/status";
import { formatAge, formatBytes, formatPercent, formatTime } from "@/lib/format";
import { nodeStatus } from "./cluster";

export function NodePage() {
  const { clusterId, nodeId } = useParams({ from: "/app/clusters/$clusterId/nodes/$nodeId" });
  const { data: session } = useSuspenseQuery(sessionQuery);
  const { data: node } = useSuspenseQuery(nodeQuery(clusterId, nodeId));
  const metrics = useQuery(nodeMetricsQuery(clusterId, nodeId));
  const status = nodeStatus(node);
  const canManage = session?.global_role === "owner" || session?.global_role === "admin";

  return (
    <div className="grid grid-cols-[minmax(0,1fr)] gap-6">
      <div>
        <Link to="/clusters/$clusterId" params={{ clusterId }} className="text-sm text-muted-foreground hover:text-foreground">
          Back to cluster
        </Link>
        <div className="flex flex-wrap items-center gap-3">
          <h1 className="text-xl font-semibold">{node.name}</h1>
          <Status tone={status.tone}>{status.label}</Status>
        </div>
        {node.holding ? <p className="mt-1 text-sm text-muted-foreground">Holding: nothing is removed until the restored state is confirmed.</p> : null}
      </div>
      <Card>
        <dl className="grid gap-x-6 gap-y-2 text-sm sm:grid-cols-2">
          <Fact label="Role" value={node.is_leader ? "manager (leader)" : node.swarm_role} />
          <Fact label="Agent" value={node.agent_version || "not seen"} />
          <Fact label="Address" value={node.public_ip ?? "unknown"} />
          <Fact label="System" value={[node.os, node.arch, node.kernel].filter(Boolean).join(", ") || "unknown"} />
          <Fact label="Docker" value={node.docker_version || "unknown"} />
          <Fact label="Hardware" value={node.cpus ? `${node.cpus} CPU, ${formatBytes(node.memory_bytes)}` : "unknown"} />
          <Fact label="Last seen" value={formatAge(node.last_seen_at)} />
          <Fact label="Agent memory" value={node.agent_rss_bytes != null ? formatBytes(node.agent_rss_bytes) : "unknown"} />
        </dl>
      </Card>
      {metrics.error ? <Alert>{errorMessage(metrics.error)}</Alert> : null}
      {metrics.data ? <Charts node={node} points={metrics.data} /> : null}
      {canManage && node.status !== "revoked" ? <Revoke clusterId={clusterId} node={node} /> : null}
    </div>
  );
}

function Fact({ label, value }: { label: string; value: string }) {
  return (
    <div className="flex justify-between gap-4">
      <dt className="text-muted-foreground">{label}</dt>
      <dd className="text-right break-all">{value}</dd>
    </div>
  );
}

function Charts({ node, points }: { node: Node; points: MetricPoint[] }) {
  const series = (value: (p: MetricPoint) => number) => points.map((p) => ({ at: new Date(p.at).getTime(), value: value(p) }));
  const largest = (value: (p: MetricPoint) => number) => points.reduce((max, p) => Math.max(max, value(p)), 0);
  // Round the agent memory axis up to the next 8 MB so its ticks stay readable.
  const rssStep = 8 * 1024 * 1024;
  const rssMax = Math.max(1, Math.ceil(largest((p) => p.agent_rss_bytes) / rssStep)) * rssStep;
  return (
    <Card>
      <CardTitle>Last 24 hours</CardTitle>
      <CardDescription>Five-minute averages.</CardDescription>
      <div className="mt-4 grid grid-cols-[minmax(0,1fr)] gap-6">
        <MetricChart title="CPU" points={series((p) => p.cpu_percent)} max={100} format={formatPercent} />
        <MetricChart title="Memory used" points={series((p) => p.memory_used_bytes)} max={largest((p) => p.memory_total_bytes) || node.memory_bytes} format={formatBytes} />
        <MetricChart title="Disk used" points={series((p) => p.disk_used_bytes)} max={largest((p) => p.disk_total_bytes)} format={formatBytes} />
        <MetricChart title="Agent memory" points={series((p) => p.agent_rss_bytes)} max={rssMax} format={formatBytes} />
      </div>
      <details className="mt-4">
        <summary className="cursor-pointer text-sm text-muted-foreground">Show as a table</summary>
        <div className="mt-2 max-h-72 overflow-auto">
          <table className="w-full text-right text-sm tabular-nums">
            <thead className="text-muted-foreground">
              <tr>
                <th className="text-left font-normal">Time</th>
                <th className="font-normal">CPU</th>
                <th className="font-normal">Memory</th>
                <th className="font-normal">Disk</th>
                <th className="font-normal">Agent</th>
              </tr>
            </thead>
            <tbody>
              {[...points].reverse().map((p) => (
                <tr key={p.at} className="border-t border-border">
                  <td className="text-left">{formatTime(new Date(p.at).getTime())}</td>
                  <td>{formatPercent(p.cpu_percent)}</td>
                  <td>{formatBytes(p.memory_used_bytes)}</td>
                  <td>{formatBytes(p.disk_used_bytes)}</td>
                  <td>{formatBytes(p.agent_rss_bytes)}</td>
                </tr>
              ))}
            </tbody>
          </table>
        </div>
      </details>
    </Card>
  );
}

function Revoke({ clusterId, node }: { clusterId: string; node: Node }) {
  const queryClient = useQueryClient();
  const [typed, setTyped] = useState("");
  const revoke = useMutation({
    mutationFn: async () =>
      unwrap(await api.POST("/api/v1/clusters/{cluster_id}/nodes/{node_id}/revoke", { params: { path: { cluster_id: clusterId, node_id: node.id } } })),
    onSuccess: () => queryClient.invalidateQueries({ queryKey: ["clusters", clusterId] }),
  });
  return (
    <Card>
      <form
        className="grid gap-4"
        onSubmit={(e) => {
          e.preventDefault();
          revoke.mutate();
        }}
      >
        <div>
          <CardTitle>Revoke node</CardTitle>
          <CardDescription>Its key stops working at once. Use this for a lost or compromised server; it cannot be undone.</CardDescription>
        </div>
        <Field label={`Type ${node.name} to confirm`} htmlFor="revoke-node">
          <Input id="revoke-node" value={typed} onChange={(e) => setTyped(e.target.value)} autoComplete="off" />
        </Field>
        {revoke.error ? <Alert>{errorMessage(revoke.error)}</Alert> : null}
        <div>
          <Button type="submit" variant="destructive" disabled={typed !== node.name || revoke.isPending}>Revoke node</Button>
        </div>
      </form>
    </Card>
  );
}
