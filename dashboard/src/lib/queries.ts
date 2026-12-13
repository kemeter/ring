// Every read the dashboard makes goes through TanStack Query: one cache shared
// by all pages, so a list seen on the overview renders at once on its own page,
// and a mutation only has to invalidate the keys it touched.

import { QueryClient, queryOptions } from '@tanstack/svelte-query';
import {
  type DeploymentDetail,
  getCurrentUser,
  getDeployment,
  getDeploymentHealthChecks,
  getDeploymentMetrics,
  getNamespaceAudit,
  getNode,
  listConfigs,
  listDeploymentEvents,
  listDeployments,
  listNamespaces,
  listSecrets,
  listTokens,
  listUsers,
  listVolumes,
  listWebhooks
} from './api';

/** How often a page on screen polls the API. Polling stops while the tab is
 *  hidden and resumes on focus. */
export const POLL_MS = 5000;

export const queryClient = new QueryClient({
  defaultOptions: {
    queries: {
      refetchInterval: POLL_MS,
      // A 4xx will not fix itself on retry; a dropped connection might.
      retry: 1
    }
  }
});

export const keys = {
  deployments: ['deployments'] as const,
  deployment: (id: string) => ['deployments', id] as const,
  namespaces: ['namespaces'] as const,
  secrets: ['secrets'] as const,
  configs: ['configs'] as const,
  volumes: ['volumes'] as const,
  webhooks: ['webhooks'] as const,
  users: ['users'] as const,
  tokens: ['tokens'] as const,
  node: ['node'] as const,
  me: ['me'] as const
};

/** The API omits empty collections in some shapes (e.g. `health_checks` is
 *  missing entirely when none are configured). Normalize so templates can read
 *  `.length` and `Object.keys` without guarding. */
function normalizeDeployment(d: DeploymentDetail): DeploymentDetail {
  return {
    ...d,
    command: d.command ?? [],
    ports: d.ports ?? [],
    volumes: d.volumes ?? [],
    instances: d.instances ?? [],
    labels: d.labels ?? {},
    environment: d.environment ?? {},
    health_checks: d.health_checks ?? []
  };
}

export const queries = {
  /** Deployments in one `status`, or every status but `deleted` without it. */
  deployments: (status?: string) =>
    queryOptions({
      queryKey: [...keys.deployments, { status: status ?? '' }] as const,
      queryFn: () => listDeployments(status)
    }),
  deployment: (id: string) =>
    queryOptions({
      queryKey: keys.deployment(id),
      queryFn: () => getDeployment(id).then(normalizeDeployment)
    }),
  deploymentEvents: (id: string) =>
    queryOptions({
      queryKey: [...keys.deployment(id), 'events'] as const,
      queryFn: () => listDeploymentEvents(id)
    }),
  deploymentMetrics: (id: string) =>
    queryOptions({
      queryKey: [...keys.deployment(id), 'metrics'] as const,
      queryFn: () => getDeploymentMetrics(id),
      // No live instance is an expected answer, not a blip to retry.
      retry: false
    }),
  deploymentHealthChecks: (id: string) =>
    queryOptions({
      queryKey: [...keys.deployment(id), 'health-checks'] as const,
      queryFn: () => getDeploymentHealthChecks(id)
    }),
  namespaces: () => queryOptions({ queryKey: keys.namespaces, queryFn: listNamespaces }),
  namespaceAudit: (name: string) =>
    queryOptions({
      queryKey: [...keys.namespaces, name, 'audit'] as const,
      queryFn: () => getNamespaceAudit(name)
    }),
  secrets: () => queryOptions({ queryKey: keys.secrets, queryFn: listSecrets }),
  configs: () => queryOptions({ queryKey: keys.configs, queryFn: listConfigs }),
  volumes: () => queryOptions({ queryKey: keys.volumes, queryFn: () => listVolumes() }),
  webhooks: () => queryOptions({ queryKey: keys.webhooks, queryFn: listWebhooks }),
  users: () => queryOptions({ queryKey: keys.users, queryFn: listUsers }),
  tokens: () => queryOptions({ queryKey: keys.tokens, queryFn: listTokens }),
  node: () => queryOptions({ queryKey: keys.node, queryFn: getNode }),
  me: () =>
    queryOptions({
      queryKey: keys.me,
      queryFn: getCurrentUser,
      staleTime: Number.POSITIVE_INFINITY,
      refetchInterval: false
    })
};

/** Refetch every query under `key` (and its children) that is on screen. */
export function invalidate(key: readonly unknown[]): Promise<void> {
  return queryClient.invalidateQueries({ queryKey: key });
}

/** The message of a failed query, for the error banners. */
export function errorText(error: unknown): string | null {
  if (!error) {
    return null;
  }
  return error instanceof Error ? error.message : String(error);
}
