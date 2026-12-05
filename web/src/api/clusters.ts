// SPDX-License-Identifier: AGPL-3.0-only
import { queryOptions } from "@tanstack/react-query";
import { api, unwrap } from "./client";
import type { components } from "./schema";

export type Cluster = components["schemas"]["Cluster"];
export type Node = components["schemas"]["Node"];
export type MetricPoint = components["schemas"]["MetricPoint"];
export type SwarmNodeView = components["schemas"]["SwarmNodeView"];
export type RemovalPreflight = components["schemas"]["RemovalPreflight"];

/** Agents report every 15 seconds, so a few seconds of polling keeps status current. */
const LIVE = 5_000;

export const clustersQuery = queryOptions({
  queryKey: ["clusters"],
  refetchInterval: LIVE,
  queryFn: async () => unwrap(await api.GET("/api/v1/clusters")),
});

export const clusterQuery = (clusterId: string) =>
  queryOptions({
    queryKey: ["clusters", clusterId],
    refetchInterval: LIVE,
    queryFn: async () => unwrap(await api.GET("/api/v1/clusters/{cluster_id}", { params: { path: { cluster_id: clusterId } } })),
  });

export const nodesQuery = (clusterId: string) =>
  queryOptions({
    queryKey: ["clusters", clusterId, "nodes"],
    refetchInterval: LIVE,
    queryFn: async () => unwrap(await api.GET("/api/v1/clusters/{cluster_id}/nodes", { params: { path: { cluster_id: clusterId } } })),
  });

export const nodeQuery = (clusterId: string, nodeId: string) =>
  queryOptions({
    queryKey: ["clusters", clusterId, "nodes", nodeId],
    refetchInterval: LIVE,
    queryFn: async () =>
      unwrap(await api.GET("/api/v1/clusters/{cluster_id}/nodes/{node_id}", { params: { path: { cluster_id: clusterId, node_id: nodeId } } })),
  });

export const nodeMetricsQuery = (clusterId: string, nodeId: string) =>
  queryOptions({
    queryKey: ["clusters", clusterId, "nodes", nodeId, "metrics"],
    refetchInterval: 60_000,
    queryFn: async () =>
      unwrap(
        await api.GET("/api/v1/clusters/{cluster_id}/nodes/{node_id}/metrics", { params: { path: { cluster_id: clusterId, node_id: nodeId } } }),
      ),
  });

/** The Swarm's own view of the cluster, as the leader's agent reports it. */
export const swarmNodesQuery = (clusterId: string) =>
  queryOptions({
    queryKey: ["clusters", clusterId, "swarm-nodes"],
    refetchInterval: LIVE,
    queryFn: async () =>
      unwrap(await api.GET("/api/v1/clusters/{cluster_id}/swarm-nodes", { params: { path: { cluster_id: clusterId } } })),
  });

export const removalPreflightQuery = (clusterId: string, nodeId: string) =>
  queryOptions({
    queryKey: ["clusters", clusterId, "nodes", nodeId, "removal-preflight"],
    queryFn: async () =>
      unwrap(
        await api.GET("/api/v1/clusters/{cluster_id}/nodes/{node_id}/removal-preflight", {
          params: { path: { cluster_id: clusterId, node_id: nodeId } },
        }),
      ),
  });
