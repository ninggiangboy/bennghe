// SPDX-License-Identifier: AGPL-3.0-only
import { useMutation, useQueryClient, useSuspenseQuery } from "@tanstack/react-query";
import { Link } from "@tanstack/react-router";
import { useState } from "react";
import { clustersQuery } from "@/api/clusters";
import { api, errorMessage, unwrap } from "@/api/client";
import { sessionQuery } from "@/api/session";
import { Button } from "@/components/ui/button";
import { Card, CardDescription, CardTitle } from "@/components/ui/card";
import { Alert, Field, Input } from "@/components/ui/form";
import { Status } from "@/components/ui/status";

export function ClustersPage() {
  const { data: session } = useSuspenseQuery(sessionQuery);
  const { data: clusters } = useSuspenseQuery(clustersQuery);
  const canCreate = session?.global_role === "owner" || session?.global_role === "admin";

  return (
    <div className="grid gap-6">
      <div>
        <h1 className="text-xl font-semibold">Clusters</h1>
        <p className="mt-1 text-sm text-muted-foreground">A cluster is a group of your servers, each running the Bennghe agent.</p>
      </div>
      {clusters.length === 0 ? (
        <Card>
          <CardTitle>No clusters yet</CardTitle>
          <CardDescription>{canCreate ? "Create one below, then add a server to it." : "Ask an administrator for access to a cluster."}</CardDescription>
        </Card>
      ) : (
        <ul className="grid gap-3">
          {clusters.map((c) => (
            <li key={c.id}>
              <Link to="/clusters/$clusterId" params={{ clusterId: c.id }} className="block rounded-lg focus-visible:outline-2 focus-visible:outline-ring">
                <Card className="py-4 hover:bg-muted">
                  <div className="flex flex-wrap items-center justify-between gap-2">
                    <CardTitle>{c.name}</CardTitle>
                    <Status tone={c.node_count === 0 ? "off" : c.online_count === c.node_count ? "good" : "warning"}>
                      {c.node_count === 0 ? "No nodes" : `${c.online_count} of ${c.node_count} online`}
                    </Status>
                  </div>
                  {c.pending_adoption ? <CardDescription>Waiting for you to confirm a restored state.</CardDescription> : null}
                </Card>
              </Link>
            </li>
          ))}
        </ul>
      )}
      {canCreate ? <CreateCluster /> : null}
    </div>
  );
}

function CreateCluster() {
  const queryClient = useQueryClient();
  const [name, setName] = useState("");
  const create = useMutation({
    mutationFn: async () => unwrap(await api.POST("/api/v1/clusters", { body: { name } })),
    onSuccess: async () => {
      setName("");
      await queryClient.invalidateQueries({ queryKey: ["clusters"] });
    },
  });
  return (
    <Card>
      <form
        className="grid gap-4"
        onSubmit={(e) => {
          e.preventDefault();
          create.mutate();
        }}
      >
        <CardTitle>New cluster</CardTitle>
        <Field label="Name" htmlFor="cluster-name">
          <Input id="cluster-name" value={name} onChange={(e) => setName(e.target.value)} maxLength={100} required />
        </Field>
        {create.error ? <Alert>{errorMessage(create.error)}</Alert> : null}
        <div>
          <Button type="submit" disabled={create.isPending}>Create cluster</Button>
        </div>
      </form>
    </Card>
  );
}
